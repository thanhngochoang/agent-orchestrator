mod common;

use common::TestEnv;
use herd_cli::review::{CompareRow, diff_stat, format_duration, render_compare};
use herd_core::ids::{RunId, TaskId};
use herd_core::state::TaskState;
use predicates::prelude::*;
use predicates::str::contains;

#[test]
fn diff_stat_ignores_headers() {
    let patch =
        b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,3 @@\n keep\n-old\n+new\n+newer\n";
    assert_eq!(diff_stat(patch), (2, 1));
    assert_eq!(diff_stat(b""), (0, 0));
    // Invalid UTF-8 must not matter.
    assert_eq!(diff_stat(b"+a\xffb\n-c\n"), (1, 1));
}

#[test]
fn durations() {
    assert_eq!(format_duration(430_000), "7m10s");
    assert_eq!(format_duration(45_000), "45s");
    assert_eq!(format_duration(3_720_000), "1h02m");
    assert_eq!(format_duration(-5), "0s");
}

fn row(agent: &str, state: &str, verify: &[&str], diff: &str, time: &str) -> CompareRow {
    CompareRow {
        agent: agent.into(),
        state: state.into(),
        verify: verify.iter().map(|s| (*s).into()).collect(),
        diff: diff.into(),
        time: time.into(),
    }
}

#[test]
fn render_matches_golden() {
    let commands = vec![
        "cargo build".to_string(),
        "cargo test".to_string(),
        "cargo clippy".to_string(),
    ];
    let rows = vec![
        row("claude", "done", &["ok", "ok", "fail"], "+120 -4", "7m10s"),
        row(
            "codex-plus",
            "failed:auth-expired",
            &["—", "—", "—"],
            "—",
            "45s",
        ),
    ];
    let golden = "\
AGENT       STATE                #1  #2  #3    DIFF     TIME
claude      done                 ok  ok  fail  +120 -4  7m10s
codex-plus  failed:auth-expired  —   —   —     —        45s

#1  cargo build
#2  cargo test
#3  cargo clippy
";
    assert_eq!(render_compare(&commands, &rows), golden);
}

#[test]
fn render_without_verify_has_no_hash_columns() {
    let rows = vec![row("claude", "running", &[], "—", "3s")];
    let golden = "\
AGENT   STATE    DIFF  TIME
claude  running  —     3s
";
    let out = render_compare(&[], &rows);
    assert_eq!(out, golden);
    assert!(!out.contains('#'));
}

const VERIFY_TRUE: &str = "[verify]\ncommands = [\"true\"]\n";
const VERIFY_FALSE: &str = "[verify]\ncommands = [\"false\"]\n";

async fn ready_env(verify: &str, profiles: &[(&str, &str)]) -> TestEnv {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(verify, profiles));
    let agents: Vec<&str> = profiles.iter().map(|p| p.0).collect();
    env.herd(["task", "add", "T", "--agents", &agents.join(",")])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;
    env
}

fn run_dir(env: &TestEnv, agent: &str) -> std::path::PathBuf {
    env.run_dir(&RunId::parse(&format!("task-1-{agent}")).unwrap())
}

async fn task_record(env: &TestEnv) -> herd_store::TaskRecord {
    env.store()
        .await
        .get_task(&TaskId::parse("task-1").unwrap())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn compare_shows_done_and_ok() {
    let env = ready_env(VERIFY_TRUE, &[("e", "echo hi > a.txt")]).await;
    env.herd(["compare", "task-1"]).assert().success().stdout(
        contains("AGENT")
            .and(contains("done"))
            .and(contains("ok"))
            .and(contains("+1 -0"))
            .and(contains("#1  true")),
    );
}

#[tokio::test]
async fn compare_unknown_task_fails() {
    let env = ready_env(VERIFY_TRUE, &[("e", "true")]).await;
    env.herd(["compare", "task-9"])
        .assert()
        .failure()
        .stderr(contains("no such task task-9"));
    env.herd(["diff", "task-9"])
        .assert()
        .failure()
        .stderr(contains("no such task task-9"));
}

#[tokio::test]
async fn diff_prints_exact_bytes() {
    let env = ready_env("", &[("e", "printf 'a\\377b\\n' > f.txt")]).await;
    let on_disk = std::fs::read(run_dir(&env, "e").join("diff.patch")).unwrap();
    assert!(on_disk.contains(&0xff));
    let out = env.herd(["diff", "task-1"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, on_disk);
}

#[tokio::test]
async fn diff_needs_agent_when_several() {
    let env = ready_env("", &[("a", "echo 1 > x"), ("b", "echo 2 > y")]).await;
    env.herd(["diff", "task-1"])
        .assert()
        .failure()
        .stderr(contains("--agent").and(contains("a, b")));
    env.herd(["diff", "task-1", "--agent", "b"])
        .assert()
        .success()
        .stdout(contains("y"));
}

#[tokio::test]
async fn diff_without_patch_errors() {
    let env = ready_env("", &[("e", "true")]).await;
    let dir = run_dir(&env, "e");
    std::fs::remove_file(dir.join("diff.patch")).ok();
    std::fs::write(dir.join("diff.error"), "boom\n").unwrap();
    env.herd(["diff", "task-1"])
        .assert()
        .failure()
        .stderr(contains("no diff for task-1-e").and(contains("boom")));
}

#[tokio::test]
async fn pick_failed_run_is_refused() {
    let env = ready_env(VERIFY_TRUE, &[("e", "exit 1")]).await;
    env.herd(["pick", "task-1", "e"])
        .assert()
        .failure()
        .stderr(contains("only finished runs can be picked"));
    env.herd(["compare", "task-1"])
        .assert()
        .success()
        .stdout(contains("failed:task-failed"));
}

#[tokio::test]
async fn pick_verify_failed_needs_force() {
    let env = ready_env(VERIFY_FALSE, &[("e", "echo 1 > x")]).await;
    env.herd(["pick", "task-1", "e"])
        .assert()
        .failure()
        .stderr(contains("--force"));
    assert_eq!(task_record(&env).await.state, TaskState::Ready);
    env.herd(["pick", "task-1", "e", "--force"])
        .assert()
        .success()
        .stdout(contains("picked e for task-1; next: herd merge task-1"));
    let t = task_record(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert_eq!(t.picked_run, Some(RunId::parse("task-1-e").unwrap()));
}

#[tokio::test]
async fn pick_can_change_mind() {
    let env = ready_env(VERIFY_TRUE, &[("a", "echo 1 > x"), ("b", "echo 2 > y")]).await;
    env.herd(["pick", "task-1", "a"]).assert().success();
    env.herd(["pick", "task-1", "b"]).assert().success();
    let t = task_record(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert_eq!(t.picked_run, Some(RunId::parse("task-1-b").unwrap()));
}

#[tokio::test]
async fn pick_while_running_is_refused() {
    let env = TestEnv::with_exec_profiles(&[("e", "sleep 30")]);
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success();
    env.herd(["pick", "task-1", "e"])
        .assert()
        .failure()
        .stderr(contains("wait until all runs finish"));
    env.kill_runs().await;
}

#[tokio::test]
async fn pick_gates_on_db_state_not_verify_json() {
    let env = ready_env(VERIFY_FALSE, &[("e", "echo 1 > x")]).await;
    std::fs::remove_file(run_dir(&env, "e").join("verify.json")).unwrap();
    env.herd(["pick", "task-1", "e"])
        .assert()
        .failure()
        .stderr(contains("--force"));
}

#[tokio::test]
async fn run_dir_strings_are_sanitised() {
    let env = ready_env("", &[("e", "true")]).await;
    let dir = run_dir(&env, "e");
    std::fs::remove_file(dir.join("diff.patch")).ok();
    std::fs::write(dir.join("diff.error"), "bad\x1b[31mred\n").unwrap();
    env.herd(["diff", "task-1"])
        .assert()
        .failure()
        .stderr(contains("\x1b").not());
    let cmds = vec!["echo \x1b[2J".to_string()];
    assert!(!render_compare(&cmds, &[]).contains('\x1b'));
}

#[tokio::test]
async fn pick_refuses_run_whose_worktree_was_cleaned() {
    let env = ready_env(VERIFY_TRUE, &[("a", "echo 1 > x"), ("b", "echo 2 > y")]).await;
    env.herd(["pick", "task-1", "a"]).assert().success();
    env.herd(["clean"]).assert().success();
    assert!(!env.repo.join(".herd/worktrees/task-1-b").exists());
    env.herd(["pick", "task-1", "b"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "worktree for task-1-b was removed by clean; it cannot be picked",
        ));
    let t = task_record(&env).await;
    assert_eq!(t.picked_run, Some(RunId::parse("task-1-a").unwrap()));
}
