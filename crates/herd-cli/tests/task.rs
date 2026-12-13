mod common;

use common::TestEnv;
use predicates::prelude::*;
use predicates::str::contains;

#[tokio::test]
async fn task_add_runs_exec_agents_and_status_shows_them() {
    let env = TestEnv::with_exec_profiles(&[("e1", "echo one"), ("e2", "echo two")]);
    env.herd(["task", "add", "Demo", "--agents", "e1,e2"])
        .assert()
        .success()
        .stdout(contains("task-1"));
    env.wait_task_ready("task-1").await;
    env.herd(["status"]).assert().success().stdout(
        contains("task-1-e1")
            .and(contains("task-1-e2"))
            .and(contains("Ready"))
            .and(contains("Demo")),
    );
    env.herd(["logs", "task-1", "--agent", "e2"])
        .assert()
        .success()
        .stdout(contains("[stdout] two").and(contains("one").not()));
    // Without --agent: all runs, prefixed by profile.
    env.herd(["logs", "task-1"])
        .assert()
        .success()
        .stdout(contains("e1 [stdout] one").and(contains("e2 [stdout] two")));
}

#[tokio::test]
async fn capacity_queues_without_starting_runs() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nmax_parallel = 1\n",
        &[("e", "sleep 30")],
    ));
    env.herd(["task", "add", "One", "--agents", "e"])
        .assert()
        .success();
    env.herd(["task", "add", "Two", "--agents", "e"])
        .assert()
        .success()
        .stdout(contains("task-2 queued: max_parallel reached"));
    let store = env.store().await;
    assert_eq!(store.list_tasks().await.unwrap().len(), 2);
    assert_eq!(store.list_runs(None).await.unwrap().len(), 1);
    env.kill_runs().await;
}

#[tokio::test]
async fn per_profile_capacity_queues() {
    // max_parallel is high enough that only the per-profile limit can trip.
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nmax_parallel = 10\n",
        &[("e", "sleep 30"), ("f", "sleep 30")],
    ));
    env.herd(["task", "add", "One", "--agents", "e"])
        .assert()
        .success();
    env.herd(["task", "add", "Two", "--agents", "e,f"])
        .assert()
        .success()
        .stdout(contains("task-2 queued: profile e busy"));
    let store = env.store().await;
    assert_eq!(store.list_tasks().await.unwrap().len(), 2);
    assert_eq!(store.list_runs(None).await.unwrap().len(), 1);
    env.kill_runs().await;
}

#[tokio::test]
async fn unknown_profile_or_missing_main_branch_fails_before_creating_task() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.herd(["task", "add", "X", "--agents", "nope"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("nope"));
    assert!(!env.paths.db.exists() || env.store().await.list_tasks().await.unwrap().is_empty());

    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nmain_branch = \"develop\"\n",
        &[("e", "true")],
    ));
    env.herd(["task", "add", "X", "--agents", "e"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("develop"));
    assert!(!env.paths.db.exists() || env.store().await.list_tasks().await.unwrap().is_empty());
}

#[tokio::test]
async fn prompt_and_scope_are_stored() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.herd([
        "task", "add", "T", "--agents", "e", "--prompt", "do it", "--scope", "src/a", "--scope",
        "src/b",
    ])
    .assert()
    .success();
    let t = env.store().await.list_tasks().await.unwrap().remove(0);
    assert_eq!(t.prompt, "do it");
    assert_eq!(t.scope, vec!["src/a".to_string(), "src/b".to_string()]);
    env.wait_task_ready("task-1").await;
}

#[tokio::test]
async fn logs_errors_and_follow() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "echo a; sleep 1; echo b"]);
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success();
    env.herd(["logs", "task-9"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("task-9"));
    env.herd(["logs", "task-1", "--agent", "zzz"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("zzz"));
    // -f returns once the run has ended and everything was printed.
    env.herd(["logs", "task-1", "-f"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .success()
        .stdout(contains("[stdout] a").and(contains("[stdout] b")));
}

#[tokio::test]
async fn status_with_empty_state_succeeds() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.store().await; // state exists but holds no task
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("TASK"));
}

fn git_status_porcelain(dir: &std::path::Path) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test]
async fn status_inside_a_run_worktree_uses_the_main_repo() {
    let env = TestEnv::with_exec_profile("e", &["echo", "hi"]);
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;
    let store = env.store().await;
    let wt = store.list_runs(None).await.unwrap()[0]
        .worktree
        .clone()
        .unwrap();
    env.herd(["status"])
        .current_dir(&wt)
        .assert()
        .success()
        .stdout(contains("task-1-e").and(contains("Ready")));
    assert!(
        !wt.join(".herd").exists(),
        "stray .herd/ inside the worktree"
    );
}

#[tokio::test]
async fn herd_state_is_git_ignored() {
    let env = TestEnv::with_exec_profile("e", &["echo", "hi"]);
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success()
        .stderr(contains("worktree_root").not());
    env.wait_task_ready("task-1").await;
    let st = git_status_porcelain(&env.repo);
    assert!(!st.contains(".herd"), "{st}");
}

#[tokio::test]
async fn worktree_root_outside_herd_dir_warns() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nworktree_root = \"wt\"\n",
        &[("e", "echo hi")],
    ));
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success()
        .stderr(contains("worktree_root").and(contains("git-ignore")));
    env.wait_task_ready("task-1").await;
}

#[tokio::test]
async fn read_only_commands_create_no_state() {
    let env = TestEnv::with_exec_profile("e", &["echo", "hi"]);
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("no herd state in this repo"));
    env.herd(["logs", "task-1"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("no herd state in this repo"));
    env.herd(["abort", "task-1"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("no herd state in this repo"));
    env.herd(["clean"])
        .assert()
        .success()
        .stdout(contains("removed 0 worktree"));
    assert!(!env.repo.join(".herd").exists());
}

#[tokio::test]
async fn task_add_queues_on_cooldown_and_refuses_needs_login() {
    use herd_core::request::ProfileStatus;
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "true"]);
    let store = env.store().await;
    let p = common::pid("e");
    let future = common::now_ms() + 3_600_000;
    store
        .set_profile_status(
            &p,
            &ProfileStatus::Cooldown { until_ms: future },
            "quota",
            0,
        )
        .await
        .unwrap();
    env.herd(["task", "add", "x", "--agents", "e"])
        .assert()
        .success()
        .stdout(contains("task-1 queued: profile e unusable"));
    assert!(store.list_runs(None).await.unwrap().is_empty());

    // Once the cooldown has expired, the next dispatch starts it.
    store
        .set_profile_status(
            &p,
            &ProfileStatus::Cooldown {
                until_ms: common::now_ms() - 1,
            },
            "quota",
            0,
        )
        .await
        .unwrap();
    env.herd(["dispatch"])
        .assert()
        .success()
        .stdout(contains("started task-1-e (e)"));
    env.wait_task_ready("task-1").await;

    store
        .set_profile_status(&p, &ProfileStatus::NeedsLogin, "expired", 0)
        .await
        .unwrap();
    env.herd(["task", "add", "y", "--agents", "e"])
        .assert()
        .failure()
        .stderr(contains("is needs-login: expired").and(contains("herd profile login e")));
    assert_eq!(store.list_tasks().await.unwrap().len(), 1);
}

const SLEEP30: &str = "sleep 30";

fn two_scoped(sleep: &str) -> TestEnv {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "",
        &[("e", sleep), ("f", sleep)],
    ));
    env.herd(["task", "add", "A", "--agents", "e", "--scope", "src"])
        .assert()
        .success();
    env.herd(["task", "add", "B", "--agents", "f", "--scope", "src"])
        .assert()
        .success()
        .stdout(contains("task-2 queued: scope overlaps task-1"));
    env
}

#[tokio::test]
async fn task_cancel_queued() {
    let env = two_scoped("sleep 2");
    env.herd(["task", "cancel", "task-2"])
        .assert()
        .success()
        .stdout(contains("cancelled task-2"));
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("Discarded"));
    env.wait_task_ready("task-1").await;
    // Give the finished supervisor's dispatch time to (not) start task 2.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let store = env.store().await;
    assert!(
        store
            .list_runs(Some(&common::tid(2)))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn task_cancel_running_suggests_abort() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", SLEEP30]);
    env.herd(["task", "add", "A", "--agents", "e"])
        .assert()
        .success();
    env.herd(["task", "cancel", "task-1"])
        .assert()
        .failure()
        .stderr(
            contains(
                "task task-1 is running; only a queued task (pending or blocked, no runs) can be cancelled; use herd abort task-1",
            ),
        );
    env.kill_runs().await;
}

#[tokio::test]
async fn task_cancel_plan_task_refused() {
    use herd_core::state::PlanState;
    let env = TestEnv::with_exec_profile("e", &["true"]);
    let store = env.store().await;
    let plan = store.create_plan("goal", 1).await.unwrap();
    store
        .set_plan_state(&plan, &[PlanState::Drafting], PlanState::Draft, 2)
        .await
        .unwrap();
    store
        .approve_plan(
            &plan,
            &[herd_store::PlannedTask {
                local_id: "a".into(),
                task: herd_store::NewTask {
                    title: "a".into(),
                    prompt: "a".into(),
                    scope: vec![],
                    agents: vec![common::pid("e")],
                    verify: None,
                    allow_overlap: false,
                    kind: herd_core::state::TaskKind::Work,
                },
                depends_on: vec![],
            }],
            3,
        )
        .await
        .unwrap();
    env.herd(["task", "cancel", "task-1"])
        .assert()
        .failure()
        .stderr(contains(
            "task task-1 belongs to plan plan-1; change it with herd plan amend plan-1",
        ));
    env.herd(["task", "edit", "task-1", "--title", "x"])
        .assert()
        .failure()
        .stderr(contains("herd plan amend plan-1"));
}

#[tokio::test]
async fn task_edit_scope_unblocks() {
    let env = two_scoped(SLEEP30);
    env.herd(["task", "edit", "task-2", "--scope", "other/"])
        .assert()
        .success()
        .stdout(contains("updated task-2").and(contains("task-2-f")));
    let store = env.store().await;
    let t = store.get_task(&common::tid(2)).await.unwrap().unwrap();
    assert_eq!(t.scope, vec!["other/".to_string()]);
    assert_eq!(store.list_runs(Some(&t.id)).await.unwrap().len(), 1);
    env.kill_runs().await;
}

#[tokio::test]
async fn task_edit_other_flags_and_errors() {
    let env = two_scoped(SLEEP30);
    env.herd(["task", "edit", "task-2"])
        .assert()
        .failure()
        .stderr(contains(
            "nothing to change; pass --title, --prompt, --scope, --clear-scope, --agents or --allow-overlap",
        ));
    env.herd(["task", "edit", "task-2", "--scope", "x", "--clear-scope"])
        .assert()
        .failure();
    env.herd([
        "task",
        "edit",
        "task-2",
        "--title",
        "New",
        "--allow-overlap",
        "true",
    ])
    .assert()
    .success()
    .stdout(contains("updated task-2").and(contains("task-2-f")));
    let t = env
        .store()
        .await
        .get_task(&common::tid(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(t.title, "New");
    assert_eq!(t.prompt, "B");
    assert!(t.allow_overlap);
    env.kill_runs().await;
}

#[tokio::test]
async fn task_edit_unknown_agent_refused() {
    let env = two_scoped(SLEEP30);
    env.herd(["task", "edit", "task-2", "--agents", "nope", "--title", "X"])
        .assert()
        .failure()
        .stderr(contains("nope"));
    let t = env
        .store()
        .await
        .get_task(&common::tid(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(t.title, "B");
    assert_eq!(t.agents, vec![common::pid("f")]);
    env.kill_runs().await;
}

#[tokio::test]
async fn task_cancel_refused_inside_agent() {
    let env = two_scoped(SLEEP30);
    for args in [
        vec!["task", "cancel", "task-2"],
        vec!["task", "edit", "task-2", "--title", "x"],
    ] {
        env.herd(args)
            .env("HERD_RUN_ID", "task-1-e")
            .assert()
            .failure()
            .stderr(contains(
                "refusing to change tasks from inside an agent run",
            ));
    }
    let t = env
        .store()
        .await
        .get_task(&common::tid(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(t.state, herd_core::state::TaskState::Pending);
    env.kill_runs().await;
}

#[tokio::test]
async fn task_edit_inside_agent_refused_first() {
    let env = two_scoped(SLEEP30);
    env.herd(["task", "edit", "task-2"])
        .env("HERD_RUN_ID", "task-1-e")
        .assert()
        .failure()
        .stderr(contains(
            "refusing to change tasks from inside an agent run",
        ));
    env.kill_runs().await;
}

#[tokio::test]
async fn task_add_refuses_never_checked_profile() {
    let env = TestEnv::with_fake_claude("c", "ok", "");
    exec_sql(&env.paths.db, "DELETE FROM profile_status").await;
    env.herd(["task", "add", "X", "--agents", "c"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains(
            "profile \"c\" has never been checked (run `herd profile check c`)",
        ));
    assert!(env.store().await.list_tasks().await.unwrap().is_empty());
}

#[tokio::test]
async fn task_add_accepts_unchecked_exec_profile() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.herd(["task", "add", "X", "--agents", "e"])
        .assert()
        .success()
        .stdout(contains("task-1"));
    assert_eq!(env.store().await.list_tasks().await.unwrap().len(), 1);
    env.kill_runs().await;
}

/// Runs one statement straight on the database file (no sqlite3 CLI).
async fn exec_sql(db: &std::path::Path, sql: &str) {
    use sqlx::Connection;
    let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    sqlx::query(sql).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}
