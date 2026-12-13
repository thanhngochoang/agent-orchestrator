mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{TestEnv, pid, tid};
use herd_core::state::{PlanState, RunState, TaskKind, TaskState};
use herd_store::{NewTask, PlannedTask, RunRecord};
use predicates::prelude::*;
use predicates::str::contains;

/// Shell command of a gated exec agent: it waits until `<gates>/<run id>` exists.
fn gate_cmd(env: &TestEnv) -> String {
    format!(
        "while [ ! -e '{}'/\"$HERD_RUN_ID\" ]; do sleep 0.05; done",
        gates(env).display()
    )
}

fn gates(env: &TestEnv) -> PathBuf {
    env.root().join("gates")
}

/// A repo whose `herd.toml` is `head` plus one gated exec profile per id.
fn gated_env(head: &str, profiles: &[&str]) -> TestEnv {
    let env = TestEnv::new();
    std::fs::create_dir_all(gates(&env)).unwrap();
    let cmd = gate_cmd(&env);
    let profiles: Vec<(&str, &str)> = profiles.iter().map(|p| (*p, cmd.as_str())).collect();
    std::fs::write(
        &env.paths.config,
        TestEnv::exec_profiles_toml(head, &profiles),
    )
    .unwrap();
    env
}

fn open_gate(env: &TestEnv, run: &str) {
    std::fs::write(gates(env).join(run), "").unwrap();
}

fn new_task(title: &str, agents: &[&str]) -> NewTask {
    NewTask {
        title: title.into(),
        prompt: title.into(),
        scope: Vec::new(),
        agents: agents.iter().map(|a| pid(a)).collect(),
        verify: None,
        allow_overlap: false,
        kind: TaskKind::Work,
    }
}

/// Polls until task `n` has at least one run; panics after 10 s.
async fn wait_runs(env: &TestEnv, n: u64) -> Vec<RunRecord> {
    let store = env.store().await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let runs = store.list_runs(Some(&tid(n))).await.unwrap();
        if !runs.is_empty() {
            return runs;
        }
        if Instant::now() > deadline {
            let t = store.get_task(&tid(n)).await.unwrap();
            panic!("timed out waiting for task-{n} to get a run; task {t:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn task_state(env: &TestEnv, n: u64) -> TaskState {
    env.store()
        .await
        .get_task(&tid(n))
        .await
        .unwrap()
        .unwrap()
        .state
}

#[tokio::test]
async fn add_queues_when_full() {
    let env = gated_env("[project]\nmax_parallel = 1\n", &["e"]);
    env.herd(["task", "add", "One", "--agents", "e"])
        .assert()
        .success()
        .stdout(contains("task-1\n").and(contains("  task-1-e (e)")));
    env.herd(["task", "add", "Two", "--agents", "e"])
        .assert()
        .success()
        .stdout(contains("task-2 queued: max_parallel reached"));
    assert_eq!(task_state(&env, 2).await, TaskState::Pending);
    let store = env.store().await;
    assert!(store.list_runs(Some(&tid(2))).await.unwrap().is_empty());

    // task-1's supervisor dispatches task-2 once task-1 ends.
    open_gate(&env, "task-1-e");
    let runs = wait_runs(&env, 2).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].profile, pid("e"));
    open_gate(&env, "task-2-e");
    env.wait_task_ready("task-2").await;
}

#[tokio::test]
async fn task_add_refuses_more_agents_than_max_parallel() {
    let env = gated_env("[project]\nmax_parallel = 1\n", &["e", "f"]);
    env.herd(["task", "add", "Wide", "--agents", "e,f"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("task needs 2 agents but max_parallel is 1"));
    assert!(!env.paths.db.exists() || env.store().await.list_tasks().await.unwrap().is_empty());
}

#[tokio::test]
async fn scope_overlap_queues() {
    let env = gated_env("", &["e", "f"]);
    env.herd(["task", "add", "A", "--agents", "e", "--scope", "src"])
        .assert()
        .success()
        .stdout(contains("task-1-e"));
    env.herd(["task", "add", "B", "--agents", "f", "--scope", "src"])
        .assert()
        .success()
        .stdout(contains("task-2 queued: scope overlaps task-1"));
    env.herd([
        "task",
        "add",
        "C",
        "--agents",
        "f",
        "--scope",
        "src",
        "--allow-overlap",
    ])
    .assert()
    .success()
    .stdout(contains("task-3\n").and(contains("  task-3-f (f)")));
    let store = env.store().await;
    assert!(store.list_runs(Some(&tid(2))).await.unwrap().is_empty());
    assert!(
        store
            .get_task(&tid(3))
            .await
            .unwrap()
            .unwrap()
            .allow_overlap
    );
}

#[tokio::test]
async fn dependency_starts_after_merge() {
    let env = TestEnv::with_exec_profiles(&[("p", "echo parent > parent.txt"), ("c", "true")]);
    let store = env.store().await;
    let plan = store.create_plan("goal", common::now_ms()).await.unwrap();
    store
        .set_plan_state(
            &plan,
            &[PlanState::Drafting],
            PlanState::Draft,
            common::now_ms(),
        )
        .await
        .unwrap();
    let planned = |local: &str, agent: &str, deps: &[&str]| PlannedTask {
        local_id: local.into(),
        task: new_task(local, &[agent]),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
    };
    store
        .approve_plan(
            &plan,
            &[
                planned("parent", "p", &[]),
                planned("child", "c", &["parent"]),
            ],
            common::now_ms(),
        )
        .await
        .unwrap();

    env.herd(["dispatch"]).assert().success().stdout(
        contains("started task-1-p (p)").and(contains("task-2  waiting for task-1 to merge")),
    );
    env.wait_task_ready("task-1").await;
    assert_eq!(task_state(&env, 2).await, TaskState::Blocked);
    assert!(store.list_runs(Some(&tid(2))).await.unwrap().is_empty());
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("blocked: waiting for task-1 to merge"));

    env.herd(["pick", "task-1", "p"]).assert().success();
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains("merged task-1").and(contains("started task-2-c (c)")));
    let runs = wait_runs(&env, 2).await;
    let run = env.wait_terminal(&runs[0].id).await;
    let wt = run.worktree.expect("child run has a worktree");
    assert_eq!(
        std::fs::read_to_string(wt.join("parent.txt")).unwrap(),
        "parent\n"
    );
}

#[tokio::test]
async fn concurrent_dispatch_never_exceeds_limit() {
    let env = gated_env("[project]\nmax_parallel = 2\n", &["e"]);
    // Lands in [profiles.e]: only max_parallel can limit.
    let toml = std::fs::read_to_string(&env.paths.config).unwrap() + "max_concurrent = 4\n";
    std::fs::write(&env.paths.config, toml).unwrap();
    let store = env.store().await;
    for n in 1..=4 {
        // Empty scopes overlap; only capacity may hold these back.
        let mut nt = new_task(&format!("t{n}"), &["e"]);
        nt.allow_overlap = true;
        store.create_task_queued(&nt, None).await.unwrap();
    }
    let children: Vec<_> = (0..3)
        .map(|_| {
            std::process::Command::new(env!("CARGO_BIN_EXE_herd"))
                .arg("dispatch")
                .current_dir(&env.repo)
                .env("HERD_HOME", &env.herd_home)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    let runs = store.list_runs(None).await.unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
    for n in 1..=4 {
        assert!(store.list_runs(Some(&tid(n))).await.unwrap().len() <= 1);
    }
    env.herd(["dispatch"]).assert().success().stdout(
        contains("nothing to start")
            .and(contains("task-3  max_parallel reached"))
            .and(contains("task-4  max_parallel reached")),
    );
}

#[tokio::test]
async fn task_verify_adds_to_config() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[verify]\ncommands = [\"true\"]\n",
        &[("e", "true")],
    ));
    let store = env.store().await;
    let mut nt = new_task("v", &["e"]);
    nt.verify = Some(vec!["false".into()]);
    store.create_task_queued(&nt, None).await.unwrap();
    env.herd(["dispatch"])
        .assert()
        .success()
        .stdout(contains("started task-1-e (e)"));
    let runs = wait_runs(&env, 1).await;
    let run = env.wait_terminal(&runs[0].id).await;
    assert_eq!(
        run.state,
        RunState::Done {
            verify_passed: Some(false)
        }
    );
}

#[tokio::test]
async fn empty_task_verify_keeps_config_gate() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[verify]\ncommands = [\"false\"]\n",
        &[("e", "true")],
    ));
    let store = env.store().await;
    let mut nt = new_task("v", &["e"]);
    nt.verify = Some(vec![]);
    store.create_task_queued(&nt, None).await.unwrap();
    env.herd(["dispatch"])
        .assert()
        .success()
        .stdout(contains("started task-1-e (e)"));
    let runs = wait_runs(&env, 1).await;
    let run = env.wait_terminal(&runs[0].id).await;
    assert_eq!(
        run.state,
        RunState::Done {
            verify_passed: Some(false)
        }
    );
}

#[tokio::test]
async fn merge_uses_task_verify() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[verify]\ncommands = [\"true\"]\n",
        &[("e", "echo x > x.txt")],
    ));
    let store = env.store().await;
    let mut nt = new_task("v", &["e"]);
    nt.verify = Some(vec!["false".into()]);
    store.create_task_queued(&nt, None).await.unwrap();
    env.herd(["dispatch"]).assert().success();
    env.wait_task_ready("task-1").await;
    env.herd(["pick", "task-1", "e", "--force"])
        .assert()
        .success();
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("verify failed after rebase"));
    assert_eq!(task_state(&env, 1).await, TaskState::Picked);
}

#[tokio::test]
async fn status_shows_reason() {
    let env = gated_env("[project]\nmax_parallel = 1\n", &["e"]);
    env.herd(["task", "add", "One", "--agents", "e"])
        .assert()
        .success();
    env.herd(["task", "add", "Two", "--agents", "e"])
        .assert()
        .success();
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("queued: max_parallel reached"));
    let store = env.store().await;
    assert_eq!(store.list_runs(None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn status_never_starts_runs() {
    let env = gated_env("", &["e"]);
    let store = env.store().await;
    store
        .create_task_queued(&new_task("t", &["e"]), None)
        .await
        .unwrap();
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("task-1").and(contains("Pending")));
    assert!(store.list_runs(None).await.unwrap().is_empty());
    assert_eq!(task_state(&env, 1).await, TaskState::Pending);
}

#[tokio::test]
async fn dispatch_skips_never_checked_profile() {
    let env = TestEnv::with_fake_claude("c", "ok", "");
    let store = env.store().await;
    let t = store
        .create_task_queued(&new_task("one", &["c"]), None)
        .await
        .unwrap();
    {
        use sqlx::Connection;
        let mut conn =
            sqlx::SqliteConnection::connect(&format!("sqlite://{}", env.paths.db.display()))
                .await
                .unwrap();
        sqlx::query("DELETE FROM profile_status")
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
    }
    env.herd(["dispatch"]).assert().success();
    assert!(store.list_runs(Some(&t)).await.unwrap().is_empty());
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("profile c unusable"));
}
