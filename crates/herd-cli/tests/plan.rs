mod common;

use std::time::{Duration, Instant};

use common::{TestEnv, pid, tid};
use herd_adapters::claude;
use herd_cli::planner::planner_prompt;
use herd_core::ids::PlanId;
use herd_core::state::{PlanState, RunState, TaskKind};
use herd_store::RunRecord;
use predicates::prelude::*;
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

#[tokio::test]
async fn planner_may_be_a_codex_profile() {
    // Every kind can plan since M3; the fake codex exits at once.
    let env = TestEnv::with_fake_cli("x", "codex", "exit 0\n", "");
    env.herd(["plan", "Add CSV", "--agent", "x"])
        .assert()
        .success();
    let store = env.store().await;
    let task = store.get_task(&tid(1)).await.unwrap().unwrap();
    assert_eq!(task.agents, [pid("x")]);
    env.kill_runs().await;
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

// ---- show / edit / approve / reject ----

/// Creates a `Draft` plan `plan-1` with `text` as its plan file.
async fn draft_plan(env: &TestEnv, text: &str) {
    let store = env.store().await;
    let plan = store
        .create_plan("Add CSV", common::now_ms())
        .await
        .unwrap();
    herd_cli::planner::write_plan_file(&env.paths, &plan, text).unwrap();
    store
        .set_plan_state(
            &plan,
            &[PlanState::Drafting],
            PlanState::Draft,
            common::now_ms(),
        )
        .await
        .unwrap();
}

fn two_task_plan() -> String {
    "[[task]]\nid=\"a\"\ntitle=\"A\"\nagents=[\"p\"]\n\
     [[task]]\nid=\"b\"\ntitle=\"B\"\nagents=[\"p\"]\ndepends_on=[\"a\"]\n"
        .to_string()
}

fn exec_env() -> TestEnv {
    TestEnv::with_exec_profiles(&[("p", "exit 0")])
}

fn out_of(a: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&a.get_output().stdout).into_owned()
}

#[tokio::test]
async fn show_draft_valid_and_invalid() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    let out = out_of(&env.herd(["plan", "show", "plan-1"]).assert().success());
    let file = env.paths.herd_dir.join("plans").join("plan-1.toml");
    assert_eq!(
        out,
        format!(
            "plan-1  draft  Add CSV\nfile: {}\nvalid: 2 task(s)\n  a  [p]  depends on: -  A\n  b  [p]  depends on: a  B\n",
            file.display()
        )
    );
    std::fs::write(
        &file,
        "[[task]]\nid=\"a\"\ntitle=\"A\"\nagents=[\"ghost\"]\n",
    )
    .unwrap();
    env.herd(["plan", "show", "plan-1"])
        .assert()
        .success()
        .stdout(contains(
            "invalid:\n  task \"a\": unknown profile \"ghost\"\n",
        ));
}

#[tokio::test]
async fn show_drafting_and_unknown() {
    let env = exec_planner("sleep 30");
    env.herd(["plan", "Add CSV"]).assert().success();
    env.herd(["plan", "show", "plan-1"])
        .assert()
        .success()
        .stdout(contains("plan-1  drafting  Add CSV\n"))
        .stdout(contains("drafting: planner task-1\n"));
    env.herd(["plan", "show", "plan-9"])
        .assert()
        .failure()
        .stderr(contains("unknown plan plan-9"));
    env.herd(["plan", "edit", "plan-9"])
        .assert()
        .failure()
        .stderr(contains("unknown plan plan-9"));
    env.herd(["plan", "reject", "plan-9"])
        .assert()
        .failure()
        .stderr(contains("unknown plan plan-9"));
    env.kill_runs().await;
}

#[test]
fn show_on_empty_repo_creates_no_state() {
    let env = exec_env();
    env.herd(["plan", "show", "plan-1"])
        .assert()
        .failure()
        .stderr(contains("unknown plan plan-1"));
    assert!(!env.paths.herd_dir.exists());
}

#[tokio::test]
async fn approve_creates_tasks_and_starts_roots() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    let out = out_of(&env.herd(["plan", "approve", "plan-1"]).assert().success());
    assert!(out.contains("a -> task-1\nb -> task-2\n"), "{out}");
    assert!(out.contains("started task-1-"), "{out}");
    assert!(!out.contains("started task-2-"), "{out}");
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Approved);
    let store = env.store().await;
    let t1 = store.get_task(&tid(1)).await.unwrap().unwrap();
    let t2 = store.get_task(&tid(2)).await.unwrap().unwrap();
    assert_eq!(t1.kind, TaskKind::Work);
    assert_eq!(t1.plan, Some(PlanId::parse("plan-1").unwrap()));
    assert_ne!(t1.state, herd_core::state::TaskState::Blocked);
    assert_eq!(t2.state, herd_core::state::TaskState::Blocked);
    env.herd(["plan", "show", "plan-1"])
        .assert()
        .success()
        .stdout(contains("a -> task-1  "))
        .stdout(contains("b -> task-2  Blocked"));
    env.kill_runs().await;
}

#[tokio::test]
async fn approve_invalid_lists_errors() {
    let env = exec_env();
    draft_plan(
        &env,
        "[[task]]\nid=\"a\"\ntitle=\"A\"\nagents=[\"p\"]\ndepends_on=[\"b\"]\n\
         [[task]]\nid=\"b\"\ntitle=\"B\"\nagents=[\"ghost\"]\ndepends_on=[\"a\"]\n",
    )
    .await;
    env.herd(["plan", "approve", "plan-1"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("invalid:"))
        .stderr(contains("unknown profile \"ghost\""))
        .stderr(contains("dependency cycle: a -> b -> a"));
    assert!(env.store().await.list_tasks().await.unwrap().is_empty());
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
}

#[tokio::test]
async fn approve_refuses_unusable_profiles() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nmax_parallel = 1\n",
        &[("p", "exit 0"), ("c", "exit 0")],
    ));
    draft_plan(
        &env,
        "[[task]]\nid=\"a\"\ntitle=\"A\"\nagents=[\"p\", \"c\"]\n",
    )
    .await;
    env.herd(["plan", "approve", "plan-1"])
        .assert()
        .failure()
        .stderr(contains("needs 2 agents but max_parallel is 1"))
        .stderr(contains("not implemented").not());
    // needs-login profile is refused with the same list.
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    env.store()
        .await
        .set_profile_status(
            &pid("p"),
            &herd_core::request::ProfileStatus::NeedsLogin,
            "expired",
            common::now_ms(),
        )
        .await
        .unwrap();
    env.herd(["plan", "approve", "plan-1"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("invalid:"))
        .stderr(contains("profile \"p\" is needs-login"));
    assert!(env.store().await.list_tasks().await.unwrap().is_empty());
}

#[tokio::test]
async fn approve_foreign_verify_needs_yes() {
    let env = exec_env();
    draft_plan(
        &env,
        "[[task]]\nid=\"a\"\ntitle=\"A\"\nagents=[\"p\"]\nverify=[\"make lint\"]\n",
    )
    .await;
    env.herd(["plan", "approve", "plan-1"])
        .assert()
        .failure()
        .stderr(contains(
            "refusing to approve plan verify commands without confirmation; pass --yes",
        ));
    assert!(env.store().await.list_tasks().await.unwrap().is_empty());
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);

    env.herd(["plan", "approve", "plan-1", "--yes"])
        .assert()
        .success()
        .stdout(contains(
            "Verify commands from the plan that are not in herd.toml:\n  a: make lint\n",
        ));
    let t = env.store().await.get_task(&tid(1)).await.unwrap().unwrap();
    assert_eq!(t.verify, Some(vec!["make lint".to_string()]));
    env.kill_runs().await;
}

#[tokio::test]
async fn approve_refused_inside_agent() {
    let env = exec_env();
    env.herd(["plan", "approve", "plan-9", "--yes"])
        .env("HERD_RUN_ID", "x")
        .assert()
        .failure()
        .stderr(contains(
            "refusing to approve a plan from inside an agent run",
        ));
    draft_plan(&env, &two_task_plan()).await;
    env.herd(["plan", "approve", "plan-1", "--yes"])
        .env("HERD_RUN_ID", "x")
        .assert()
        .failure()
        .stderr(contains(
            "refusing to approve a plan from inside an agent run",
        ));
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Draft);
}

#[tokio::test]
async fn approve_missing_file_and_wrong_state() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    let file = env.paths.herd_dir.join("plans").join("plan-1.toml");
    std::fs::remove_file(&file).unwrap();
    env.herd(["plan", "approve", "plan-1"])
        .assert()
        .failure()
        .stderr(contains(format!("plan file {} is missing", file.display())));
    env.herd(["plan", "reject", "plan-1"]).assert().success();
    env.herd(["plan", "approve", "plan-1"])
        .assert()
        .failure()
        .stderr(contains(
            "plan plan-1 is rejected; only draft plans can be approved",
        ));
}

const APPEND_TASK: &str =
    "#!/bin/sh\nprintf '[[task]]\\nid=\"c\"\\ntitle=\"C\"\\nagents=[\"p\"]\\n' >> \"$1\"\n";

#[tokio::test]
async fn edit_runs_editor_and_validates() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    let editor = env.herd_home.join("ed.sh");
    common::write_executable(&editor, APPEND_TASK);
    env.herd(["plan", "edit", "plan-1"])
        .env_remove("VISUAL")
        .env("EDITOR", &editor)
        .assert()
        .success()
        .stdout(contains("valid: 3 task(s)"));

    // VISUAL wins, and a word-split editor value works.
    let broken = env.herd_home.join("bad.sh");
    common::write_executable(
        &broken,
        "#!/bin/sh\nfor f; do :; done\nprintf '[[task' > \"$f\"\n",
    );
    env.herd(["plan", "edit", "plan-1"])
        .env("VISUAL", format!("{} --flag", broken.display()))
        .env("EDITOR", &editor)
        .assert()
        .failure()
        .code(1)
        .stdout(contains("invalid:"));
    // The file is kept as the editor left it.
    assert_eq!(plan_file(&env, "plan-1"), "[[task");
}

#[tokio::test]
async fn edit_editor_failure_and_state() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    env.herd(["plan", "edit", "plan-1"])
        .env_remove("VISUAL")
        .env("EDITOR", "false")
        .assert()
        .failure()
        .stderr(contains("editor exited with"));
    env.herd(["plan", "approve", "plan-1", "--yes"])
        .assert()
        .success();
    env.herd(["plan", "edit", "plan-1"])
        .assert()
        .failure()
        .stderr(contains(
            "plan plan-1 is approved; only draft plans can be edited",
        ));
    env.kill_runs().await;
}

#[tokio::test]
async fn reject_draft() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    env.herd(["plan", "reject", "plan-1"]).assert().success();
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Rejected);
    // Rejected plans drop out of status.
    let out = out_of(&env.herd(["status"]).assert().success());
    assert!(!out.contains("plan-1"), "{out}");
}

#[tokio::test]
async fn reject_drafting_refused() {
    let env = exec_planner("sleep 30");
    env.herd(["plan", "Add CSV"]).assert().success();
    env.herd(["plan", "reject", "plan-1"])
        .assert()
        .failure()
        .stderr(contains(
            "plan plan-1 is still being drafted; herd abort task-1 first",
        ));
    assert_eq!(plan_state(&env, "plan-1").await, PlanState::Drafting);
    env.kill_runs().await;
}

#[tokio::test]
async fn status_lists_plans_before_tasks() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    let out = out_of(&env.herd(["status"]).assert().success());
    assert!(out.starts_with("plan-1  draft  Add CSV\n"), "{out}");
}

#[tokio::test]
async fn approve_sanitises_foreign_verify_list() {
    let env = exec_env();
    draft_plan(
        &env,
        "[[task]]\nid=\"a\"\ntitle=\"A\"\nagents=[\"p\"]\nverify=[\"x\\n  b: safe\\u001b[2K\"]\n",
    )
    .await;
    let out = out_of(
        &env.herd(["plan", "approve", "plan-1", "--yes"])
            .assert()
            .success(),
    );
    assert!(!out.contains('\x1b'), "{out:?}");
    let line = out.lines().find(|l| l.starts_with("  a: x")).expect(&out);
    assert!(line.contains("b: safe"), "{line:?}");
    assert!(!out.lines().any(|l| l.starts_with("  b:")), "{out:?}");
    env.kill_runs().await;
}

#[tokio::test]
async fn show_invalid_plan_prints_no_control_chars() {
    let env = exec_env();
    draft_plan(
        &env,
        "[[task]]\nid=\"a\\u001b[2Kb\"\ntitle=\"A\"\nagents=[\"p\"]\n",
    )
    .await;
    let out = out_of(&env.herd(["plan", "show", "plan-1"]).assert().success());
    assert!(out.contains("invalid:"), "{out:?}");
    assert!(!out.chars().any(|c| c.is_control() && c != '\n'), "{out:?}");
}

#[tokio::test]
async fn titles_and_goal_are_sanitised_in_show_and_status() {
    let env = exec_env();
    draft_plan(
        &env,
        "[[task]]\nid=\"a\"\ntitle=\"T\\u001b[2Kx\"\nagents=[\"p\"]\n",
    )
    .await;
    let show = out_of(&env.herd(["plan", "show", "plan-1"]).assert().success());
    assert!(show.contains("T\u{FFFD}[2Kx"), "{show:?}");
    assert!(
        !show.chars().any(|c| c.is_control() && c != '\n'),
        "{show:?}"
    );
    env.herd(["plan", "approve", "plan-1"]).assert().success();
    let store = env.store().await;
    store
        .create_plan("g\u{1b}[2Kg", common::now_ms())
        .await
        .unwrap();
    drop(store);
    let status = out_of(&env.herd(["status"]).assert().success());
    assert!(
        !status.chars().any(|c| c.is_control() && c != '\n'),
        "{status:?}"
    );
    assert!(status.contains("T\u{FFFD}[2Kx"), "{status:?}");
    env.kill_runs().await;
}

#[tokio::test]
async fn planner_prompt_lists_every_profile_kind() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[routing]\nplanner = \"p\"\n[profiles.cx]\nkind = \"codex\"\nhome = \"/x/cx\"\n",
        &[("p", "true")],
    ));
    env.herd(["plan", "goal"]).assert().success();
    let store = env.store().await;
    let task = store.get_task(&tid(1)).await.unwrap().unwrap();
    assert!(
        task.prompt.contains("choose from: cx, p\n"),
        "{}",
        task.prompt
    );
    env.kill_runs().await;
}

// ---- amend ----

/// Approves a one-task plan `plan-1` (task a -> task-1) with exec profile p.
async fn approved_one_task() -> TestEnv {
    let env = exec_env();
    draft_plan(&env, "[[task]]\nid=\"a\"\ntitle=\"A\"\nagents=[\"p\"]\n").await;
    env.herd(["plan", "approve", "plan-1"]).assert().success();
    env
}

fn amend_editor(env: &TestEnv, name: &str, body: &str) -> std::path::PathBuf {
    let ed = env.herd_home.join(name);
    common::write_executable(&ed, &format!("#!/bin/sh\n{body}\n"));
    ed
}

// allow_overlap: scope-less task-1 may still be running, and would hold c back.
const APPEND_C: &str =
    "printf '[[task]]\\nid=\"c\"\\ntitle=\"C\"\\nagents=[\"p\"]\\nallow_overlap=true\\n' >> \"$1\"";

#[tokio::test]
async fn plan_amend_adds_task_and_dispatches() {
    let env = approved_one_task().await;
    let ed = amend_editor(&env, "ed.sh", APPEND_C);
    let out = out_of(
        &env.herd(["plan", "amend", "plan-1"])
            .env_remove("VISUAL")
            .env("EDITOR", &ed)
            .assert()
            .success(),
    );
    assert!(out.contains("+ c -> task-2\n"), "{out}");
    // Task 1's supervisor may dispatch task 2 first, so check the run, not the output.
    let deadline = Instant::now() + Duration::from_secs(10);
    while env
        .store()
        .await
        .list_runs(Some(&tid(2)))
        .await
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "task-2 never started: {out}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let t = env.store().await.get_task(&tid(2)).await.unwrap().unwrap();
    assert_eq!(t.plan_task.as_deref(), Some("c"));
    assert!(plan_file(&env, "plan-1").contains("id=\"c\""));
    assert!(!env.paths.herd_dir.join("plans/plan-1.amend.toml").exists());
    env.kill_runs().await;
}

#[tokio::test]
async fn plan_amend_invalid_keeps_copy() {
    let env = approved_one_task().await;
    let before = plan_file(&env, "plan-1");
    let bad = amend_editor(&env, "bad.sh", "printf '[[task' >> \"$1\"");
    env.herd(["plan", "amend", "plan-1"])
        .env_remove("VISUAL")
        .env("EDITOR", &bad)
        .assert()
        .code(1)
        .stdout(contains("invalid:"))
        .stdout(contains(
            "edit again with: herd plan amend plan-1; discard with: rm ",
        ));
    let copy = env.paths.herd_dir.join("plans/plan-1.amend.toml");
    assert!(copy.exists());
    assert_eq!(plan_file(&env, "plan-1"), before);
    assert_eq!(env.store().await.list_tasks().await.unwrap().len(), 1);
    // Re-running opens the kept copy (the editor sees the broken text).
    let probe = amend_editor(
        &env,
        "probe.sh",
        "grep -q '^\\[\\[task$' \"$1\" || exit 3\nprintf '\\n' >> \"$1\"",
    );
    env.herd(["plan", "amend", "plan-1"])
        .env_remove("VISUAL")
        .env("EDITOR", &probe)
        .assert()
        .code(1)
        .stdout(contains("invalid:"));
    env.kill_runs().await;
}

#[tokio::test]
async fn plan_amend_no_changes() {
    let env = approved_one_task().await;
    let ed = amend_editor(&env, "noop.sh", "exit 0");
    env.herd(["plan", "amend", "plan-1"])
        .env_remove("VISUAL")
        .env("EDITOR", &ed)
        .assert()
        .success()
        .stdout(contains("no changes"));
    assert!(!env.paths.herd_dir.join("plans/plan-1.amend.toml").exists());
    env.kill_runs().await;
}

#[tokio::test]
async fn amend_without_tty_or_yes_names_amend() {
    let env = approved_one_task().await;
    let ed = amend_editor(
        &env,
        "v.sh",
        "printf '[[task]]\\nid=\"c\"\\ntitle=\"C\"\\nagents=[\"p\"]\\nverify=[\"make lint\"]\\n' >> \"$1\"",
    );
    env.herd(["plan", "amend", "plan-1"])
        .env_remove("VISUAL")
        .env("EDITOR", &ed)
        .assert()
        .failure()
        .stderr(contains(
            "refusing to apply plan verify commands without confirmation; pass --yes (the draft is kept)",
        ));
    assert_eq!(env.store().await.list_tasks().await.unwrap().len(), 1);
    assert!(env.paths.herd_dir.join("plans/plan-1.amend.toml").exists());
    // The kept copy already holds the change: a no-op editor with --yes applies it.
    let noop = amend_editor(&env, "noop.sh", "exit 0");
    env.herd(["plan", "amend", "plan-1", "--yes"])
        .env_remove("VISUAL")
        .env("EDITOR", &noop)
        .assert()
        .success()
        .stdout(contains("  c: make lint"))
        .stdout(contains("+ c -> task-2"));
    env.kill_runs().await;
}

#[tokio::test]
async fn plan_amend_refuses_draft_plan() {
    let env = exec_env();
    draft_plan(&env, &two_task_plan()).await;
    env.herd(["plan", "amend", "plan-1"])
        .assert()
        .failure()
        .stderr(contains(
            "plan plan-1 is draft; only approved plans can be amended (use herd plan edit for drafts)",
        ));
}

#[tokio::test]
async fn plan_amend_refused_inside_agent() {
    let env = approved_one_task().await;
    env.herd(["plan", "amend", "plan-1"])
        .env("HERD_RUN_ID", "task-9-p")
        .assert()
        .failure()
        .stderr(contains(
            "refusing to amend a plan from inside an agent run",
        ));
    env.kill_runs().await;
}
