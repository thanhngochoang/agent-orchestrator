mod common;

use std::time::{Duration, Instant};

use common::{TestEnv, pid, tid};
use herd_adapters::claude;
use herd_cli::planner::planner_prompt;
use herd_core::ids::PlanId;
use herd_core::state::{PlanState, RunState, TaskKind};
use herd_store::RunRecord;
use predicates::str::contains;

const RESULT_OK: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1"}"#;

const PLAN_TEXT: &str = "[[task]]\nid=\"x\"\ntitle=\"X\"\nagents=[\"p\"]\n";
const WRITE_PLAN: &str = r#"printf '[[task]]\nid="x"\ntitle="X"\nagents=["p"]\n' > HERD_PLAN.toml"#;

/// A repo with one exec profile `p` running `sh -c <cmd>`, the planner by default.
fn exec_planner(cmd: &str) -> TestEnv {
    TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[routing]\nplanner = \"p\"\n",
        &[("p", cmd)],
    ))
}

/// Polls until task `n` has a terminal run; panics after 10 s.
async fn wait_planner(env: &TestEnv, n: u64) -> RunRecord {
    let store = env.store().await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let runs = store.list_runs(Some(&tid(n))).await.unwrap();
        if let Some(r) = runs.first()
            && r.state.is_terminal()
        {
            return r.clone();
        }
        if Instant::now() > deadline {
            let log = runs
                .first()
                .map(|r| env.supervisor_log(&r.id))
                .unwrap_or_default();
            panic!("timed out waiting for the planner of task-{n}; runs {runs:?}\n{log}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn plan_file(env: &TestEnv, plan: &str) -> String {
    std::fs::read_to_string(
        env.paths
            .herd_dir
            .join("plans")
            .join(format!("{plan}.toml")),
    )
    .unwrap()
}

async fn plan_state(env: &TestEnv, plan: &str) -> PlanState {
    let store = env.store().await;
    store
        .get_plan(&PlanId::parse(plan).unwrap())
        .await
        .unwrap()
        .unwrap()
        .state
}

/// Runs `herd plan <goal>` with an exec planner and waits for it to finish.
async fn plan_with(cmd: &str) -> (TestEnv, RunRecord) {
    let env = exec_planner(cmd);
    env.herd(["plan", "Add CSV"]).assert().success();
    let run = wait_planner(&env, 1).await;
    (env, run)
}

#[test]
fn planner_prompt_exact() {
    let got = planner_prompt("Add CSV", &[pid("a"), pid("b")]);
    let want = r#"You are the planner for herd. Goal: Add CSV

Read the repository; do not change any source file. Write the plan to the file HERD_PLAN.toml in the current directory, in this TOML format, one [[task]] table per task:

[[task]]
id = "short-kebab-id"
title = "one line"
prompt = "complete instructions for the coding agent"
agents = ["profile-id"]   # choose from: a, b
depends_on = []           # ids of tasks that must be merged first
scope = ["path/prefix/"]  # files or directories this task will change
verify = []               # optional: extra verify commands

Prefer small tasks with disjoint scopes. Write nothing except HERD_PLAN.toml.
"#;
    assert_eq!(got, want);
}

#[tokio::test]
async fn plan_with_exec_planner() {
    let env = exec_planner(WRITE_PLAN);
    let out = env.herd(["plan", "Add CSV"]).assert().success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    let run = wait_planner(&env, 1).await;
    assert_eq!(
        stdout,
        format!(
            "plan-1  planner {} (p)\nnext: herd watch, then herd plan show plan-1\n",
            run.id
        )
    );
    let log = env.supervisor_log(&run.id);
    assert_eq!(
        run.state,
        RunState::Done {
            verify_passed: None
        },
        "{log}"
    );
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
    assert_eq!(plan_file(&env, "plan-1"), PLAN_TEXT);

    let store = env.store().await;
    let task = store.get_task(&tid(1)).await.unwrap().unwrap();
    assert_eq!(task.kind, TaskKind::Planner);
    assert_eq!(task.title, "plan for plan-1");
    assert_eq!(task.plan, Some(PlanId::parse("plan-1").unwrap()));
    assert!(task.allow_overlap);
    assert_eq!(task.verify, Some(vec![]));
    assert_eq!(task.prompt, planner_prompt("Add CSV", &[pid("p")]));
    let plan = store
        .get_plan(&PlanId::parse("plan-1").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.planner_task, Some(tid(1)));
    assert_eq!(plan.goal, "Add CSV");

    // No commit, diff or verify; worktree and branch are gone.
    let wt = run.worktree.expect("worktree recorded");
    assert!(
        !wt.exists(),
        "planner worktree still exists: {}",
        wt.display()
    );
    assert_eq!(env.git_stdout(&["branch", "--list", "herd/task-1/p"]), "");
    assert!(!env.run_dir(&run.id).join("diff.patch").exists());
    assert!(!env.run_dir(&run.id).join("verify.json").exists());
    assert_eq!(env.git_stdout(&["rev-list", "--count", "--all"]), "1");
}

#[tokio::test]
async fn plan_with_fake_claude() {
    let scenario = format!(
        "read\nread\nsh {}\nemit {RESULT_OK}\nwait-eof\n",
        WRITE_PLAN.replace("[\"p\"]", "[\"c\"]")
    );
    let env = TestEnv::with_fake_claude("c", &scenario, "[routing]\nplanner = \"c\"\n");
    env.herd(["plan", "Add CSV"]).assert().success();
    let run = wait_planner(&env, 1).await;
    let log = env.supervisor_log(&run.id);
    assert_eq!(
        run.state,
        RunState::Done {
            verify_passed: None
        },
        "{log}"
    );
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
    assert_eq!(
        plan_file(&env, "plan-1"),
        PLAN_TEXT.replace("[\"p\"]", "[\"c\"]")
    );

    let got = env.claude_received("c");
    assert_eq!(got.len(), 2, "{got:?}");
    let content = got[1]["message"]["content"].as_str().unwrap();
    assert!(content.contains("Goal: Add CSV"), "{content:?}");
    assert!(content.ends_with(claude::PROMPT_SUFFIX), "{content:?}");
    assert!(!run.worktree.unwrap().exists());
}

#[tokio::test]
async fn plan_with_agent_flag_and_no_routing() {
    let env = TestEnv::with_exec_profiles(&[("q", WRITE_PLAN)]);
    env.herd(["plan", "Add CSV", "--agent", "q"])
        .assert()
        .success()
        .stdout(contains("plan-1  planner "))
        .stdout(contains("(q)"));
    let run = wait_planner(&env, 1).await;
    assert_eq!(run.profile, pid("q"));
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
}

#[tokio::test]
async fn plan_file_symlink_refused() {
    let (env, run) = plan_with("ln -s /etc/passwd HERD_PLAN.toml").await;
    assert_eq!(
        run.state,
        RunState::Done {
            verify_passed: None
        }
    );
    let text = plan_file(&env, "plan-1");
    assert_eq!(
        text,
        herd_core::plan::skeleton("HERD_PLAN.toml is a symlink")
    );
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
}

#[tokio::test]
async fn plan_file_too_large() {
    let (env, _) = plan_with("head -c 1048577 /dev/zero | tr '\\0' a > HERD_PLAN.toml").await;
    let text = plan_file(&env, "plan-1");
    assert!(text.contains("larger than 1 MiB"), "{text}");
    assert!(text.len() < 1024, "{}", text.len());
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
}

#[tokio::test]
async fn plan_file_of_exactly_1_mib_is_kept() {
    let (env, _) = plan_with("head -c 1048576 /dev/zero | tr '\\0' a > HERD_PLAN.toml").await;
    assert_eq!(plan_file(&env, "plan-1").len(), 1 << 20);
}

#[tokio::test]
async fn plan_missing() {
    let (env, run) = plan_with("true").await;
    assert_eq!(
        run.state,
        RunState::Done {
            verify_passed: None
        }
    );
    let text = plan_file(&env, "plan-1");
    assert!(
        text.contains("planner did not write HERD_PLAN.toml"),
        "{text}"
    );
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
}

#[tokio::test]
async fn plan_file_directory_fifo_and_non_utf8_refused() {
    for (cmd, why) in [
        ("mkdir HERD_PLAN.toml", "not a regular file"),
        ("mkfifo HERD_PLAN.toml", "not a regular file"),
        ("printf '\\377\\376' > HERD_PLAN.toml", "not UTF-8"),
    ] {
        let (env, _) = plan_with(cmd).await;
        let text = plan_file(&env, "plan-1");
        assert!(text.contains(why), "{cmd}: {text}");
        assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft, "{cmd}");
    }
}

#[tokio::test]
async fn planner_fail_still_drafts() {
    let (env, run) = plan_with(&format!("{WRITE_PLAN}; exit 1")).await;
    assert_eq!(
        run.state,
        RunState::Failed(herd_core::state::FailureKind::TaskFailed)
    );
    let text = plan_file(&env, "plan-1");
    assert!(text.contains("planner run failed"), "{text}");
    assert!(!text.contains("id=\"x\""), "{text}");
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
    assert!(!run.worktree.unwrap().exists());
    assert_eq!(env.git_stdout(&["branch", "--list", "herd/task-1/p"]), "");
}

#[tokio::test]
async fn planner_abort_still_drafts() {
    let env = exec_planner("sleep 30");
    env.herd(["plan", "Add CSV"]).assert().success();
    let store = env.store().await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let runs = store.list_runs(Some(&tid(1))).await.unwrap();
        if runs.first().is_some_and(|r| r.state == RunState::Running) {
            break;
        }
        assert!(Instant::now() < deadline, "planner never ran: {runs:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    env.herd(["abort", "task-1"]).assert().success();
    let run = wait_planner(&env, 1).await;
    assert_eq!(run.state, RunState::Aborted);
    let text = plan_file(&env, "plan-1");
    assert!(text.contains("planner run aborted"), "{text}");
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
    assert!(!run.worktree.unwrap().exists());
    env.herd(["clean"])
        .assert()
        .success()
        .stdout("removed 0 worktree(s)\n");
}

#[test]
fn no_planner_profile() {
    let env = TestEnv::with_exec_profiles(&[("p", "true")]);
    env.herd(["plan", "Add CSV"])
        .assert()
        .failure()
        .stderr(contains(
            "no planner profile: set routing.planner in herd.toml or pass --agent",
        ));
    assert!(!env.paths.db.exists());
}

#[test]
fn planner_profile_kind_checked() {
    let env = TestEnv::with_config("[profiles.x]\nkind = \"codex\"\nhome = \"/nonexistent/x\"\n");
    env.herd(["plan", "Add CSV", "--agent", "x"])
        .assert()
        .failure()
        .stderr(contains("planner profile x must be of kind claude or exec"));
}

#[test]
fn plan_without_goal_prints_help() {
    let env = TestEnv::with_exec_profiles(&[("p", "true")]);
    env.herd(["plan"])
        .assert()
        .failure()
        .stderr(contains("Usage"));
}

#[tokio::test]
async fn planner_task_not_pickable() {
    let (env, _) = plan_with(WRITE_PLAN).await;
    let msg = "task-1 is a planner task; see herd plan show plan-1";
    env.herd(["pick", "task-1", "p"])
        .assert()
        .failure()
        .stderr(contains(msg));
    env.herd(["compare", "task-1"])
        .assert()
        .failure()
        .stderr(contains(msg));
    env.herd(["diff", "task-1"])
        .assert()
        .failure()
        .stderr(contains(msg));
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains(msg));
    env.herd(["clean"])
        .assert()
        .success()
        .stdout("removed 0 worktree(s)\n");
}

/// Starts a `sleep 30` planner, waits until it runs, then SIGKILLs its
/// supervisor (not our child: `herd plan` spawned it) and waits until it is
/// gone. Returns the run as recorded while it was running.
async fn planner_with_dead_supervisor() -> (TestEnv, RunRecord) {
    let env = exec_planner("sleep 30");
    env.herd(["plan", "Add CSV"]).assert().success();
    let store = env.store().await;
    let deadline = Instant::now() + Duration::from_secs(10);
    let run = loop {
        let runs = store.list_runs(Some(&tid(1))).await.unwrap();
        if let Some(r) = runs
            .first()
            .filter(|r| r.state == RunState::Running && r.agent_pgid.is_some())
        {
            break r.clone();
        }
        assert!(Instant::now() < deadline, "planner never ran: {runs:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let sup = run.supervisor_pid.unwrap();
    // SAFETY: plain signals to the supervisor pid recorded by this test's herd.
    unsafe { libc::kill(sup, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::kill(sup, 0) } == 0 {
        assert!(Instant::now() < deadline, "supervisor {sup} did not die");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (env, run)
}

async fn assert_orphan_drafted(env: &TestEnv, run: &RunRecord, word: &str) {
    assert_eq!(plan_state(env, "plan-1").await, PlanState::Draft);
    assert_eq!(
        plan_file(env, "plan-1"),
        herd_core::plan::skeleton(&format!("planner run {word}"))
    );
    let wt = run.worktree.as_ref().unwrap();
    assert!(
        !wt.exists(),
        "planner worktree still exists: {}",
        wt.display()
    );
    assert_eq!(env.git_stdout(&["branch", "--list", "herd/task-1/p"]), "");
}

#[tokio::test]
async fn planner_supervisor_lost_still_drafts() {
    let (env, run) = planner_with_dead_supervisor().await;
    let store = env.store().await;
    store
        .heartbeat(&run.id, common::now_ms() - 31_000)
        .await
        .unwrap();
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("SupervisorLost"));
    assert_eq!(
        store.get_run(&run.id).await.unwrap().unwrap().state,
        RunState::Failed(herd_core::state::FailureKind::SupervisorLost)
    );
    assert_orphan_drafted(&env, &run, "failed").await;
    // A later reap does not touch the drafted plan again.
    std::fs::write(env.paths.herd_dir.join("plans/plan-1.toml"), "edited\n").unwrap();
    env.herd(["status"]).assert().success();
    assert_eq!(plan_file(&env, "plan-1"), "edited\n");
}

#[tokio::test]
async fn planner_abort_with_dead_supervisor_still_drafts() {
    let (env, run) = planner_with_dead_supervisor().await;
    // Nobody records the end: abort waits its TERM and KILL graces (15 s).
    env.herd(["abort", "task-1"])
        .timeout(Duration::from_secs(30))
        .assert()
        .success();
    let store = env.store().await;
    assert_eq!(
        store.get_run(&run.id).await.unwrap().unwrap().state,
        RunState::Aborted
    );
    assert_orphan_drafted(&env, &run, "aborted").await;
}

#[tokio::test]
async fn planner_from_previous_boot_abort_still_drafts() {
    let (env, run) = planner_with_dead_supervisor().await;
    // SAFETY: the agent group recorded by this test's supervisor.
    unsafe { libc::killpg(run.agent_pgid.unwrap(), libc::SIGKILL) };
    let store = env.store().await;
    store
        .set_processes(
            &run.id,
            run.supervisor_pid.unwrap(),
            None,
            Some("boot-that-is-not-this-one"),
        )
        .await
        .unwrap();
    store.heartbeat(&run.id, common::now_ms()).await.unwrap();
    env.herd(["abort", "task-1"]).assert().success();
    assert_eq!(
        store.get_run(&run.id).await.unwrap().unwrap().state,
        RunState::Aborted
    );
    assert_orphan_drafted(&env, &run, "aborted").await;
}
