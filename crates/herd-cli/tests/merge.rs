mod common;

use common::TestEnv;
use herd_core::ids::TaskId;
use herd_core::state::TaskState;
use predicates::prelude::*;
use predicates::str::contains;

const VERIFY_TRUE: &str = "[verify]\ncommands = [\"true\"]\n";

/// A repo whose single exec profile `p` runs `cmd`; task-1 is created and Ready.
async fn ready(head: &str, cmd: &str) -> TestEnv {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(head, &[("p", cmd)]));
    env.herd(["task", "add", "Add file", "--agents", "p"])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;
    env
}

async fn picked(head: &str, cmd: &str) -> TestEnv {
    let env = ready(head, cmd).await;
    env.herd(["pick", "task-1", "p"]).assert().success();
    env
}

async fn task(env: &TestEnv) -> herd_store::TaskRecord {
    env.store()
        .await
        .get_task(&TaskId::parse("task-1").unwrap())
        .await
        .unwrap()
        .unwrap()
}

fn worktree(env: &TestEnv) -> std::path::PathBuf {
    env.repo.join(".herd/worktrees/task-1-p")
}

/// `main`'s commit plus the main working tree's status: must not change on failure.
fn main_snapshot(env: &TestEnv) -> (String, String, String) {
    (
        env.git_stdout(&["rev-parse", "refs/heads/main"]),
        env.git_stdout(&["status", "--porcelain"]),
        env.git_stdout(&["symbolic-ref", "HEAD"]),
    )
}

fn commit_on_main(env: &TestEnv, file: &str, body: &str) {
    std::fs::write(env.repo.join(file), body).unwrap();
    env.git_stdout(&["add", file]);
    env.git_stdout(&["commit", "-q", "-m", &format!("main: {file}")]);
}

fn branch_exists(env: &TestEnv, branch: &str) -> bool {
    !env.git_stdout(&["branch", "--list", branch]).is_empty()
}

#[tokio::test]
async fn merge_happy_path() {
    let env = picked(VERIFY_TRUE, "echo hi > a.txt").await;
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains("merged task-1"));
    assert_eq!(env.git_stdout(&["show", "main:a.txt"]), "hi");
    assert!(env.repo.join("a.txt").exists(), "main tree checked out");
    let t = task(&env).await;
    assert_eq!(t.state, TaskState::Merged);
    assert!(!t.conflict);
    assert!(!branch_exists(&env, "herd/task-1/p"));
    assert!(!worktree(&env).exists());
    assert!(
        env.run_dir(&herd_core::ids::RunId::parse("task-1-p").unwrap())
            .join("verify-merge.json")
            .exists()
    );
    assert_eq!(env.git_stdout(&["status", "--porcelain", "-uno"]), "");
}

#[tokio::test]
async fn merge_keeps_branch_when_configured() {
    let head = format!("{VERIFY_TRUE}[merge]\ndelete_branch_after_merge = false\n");
    let env = picked(&head, "echo hi > a.txt").await;
    env.herd(["merge", "task-1", "--yes"]).assert().success();
    assert_eq!(env.git_stdout(&["show", "main:a.txt"]), "hi");
    assert!(branch_exists(&env, "herd/task-1/p"));
    assert!(worktree(&env).exists());
}

#[tokio::test]
async fn merge_commits_manual_changes() {
    let env = ready(VERIFY_TRUE, "echo hi > a.txt").await;
    std::fs::write(worktree(&env).join("manual.txt"), "by hand\n").unwrap();
    env.herd(["pick", "task-1", "p"]).assert().success();
    env.herd(["merge", "task-1", "--yes"]).assert().success();
    assert_eq!(env.git_stdout(&["show", "main:manual.txt"]), "by hand");
    let subjects = env.git_stdout(&["log", "--format=%s", "main"]);
    assert!(
        subjects
            .lines()
            .any(|l| l == "herd: Add file (task-1, p) — manual changes"),
        "{subjects}"
    );
}

#[tokio::test]
async fn merge_after_main_moved() {
    let env = picked(VERIFY_TRUE, "echo hi > a.txt").await;
    commit_on_main(&env, "other.txt", "other\n");
    env.herd(["merge", "task-1", "--yes"]).assert().success();
    assert_eq!(env.git_stdout(&["show", "main:a.txt"]), "hi");
    assert_eq!(env.git_stdout(&["show", "main:other.txt"]), "other");
    assert_eq!(env.git_stdout(&["rev-list", "--merges", "main"]), "");
    assert_eq!(task(&env).await.state, TaskState::Merged);
}

#[tokio::test]
async fn merge_conflict_keeps_picked() {
    let env = picked(VERIFY_TRUE, "echo agent > README.md").await;
    commit_on_main(&env, "README.md", "main\n");
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains(
            "rebase onto main conflicts in: README.md; task stays Picked",
        ));
    assert_eq!(main_snapshot(&env), before);
    let t = task(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert!(t.conflict);
    assert!(branch_exists(&env, "herd/task-1/p"));
    assert!(worktree(&env).exists());
}

#[tokio::test]
async fn merge_verify_fail_keeps_picked() {
    let env = ready(
        "[verify]\ncommands = [\"test ! -f bad.txt\"]\n",
        "touch bad.txt",
    )
    .await;
    env.herd(["pick", "task-1", "p", "--force"])
        .assert()
        .success();
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("verify failed after rebase; task stays Picked"));
    assert_eq!(main_snapshot(&env), before);
    assert_eq!(task(&env).await.state, TaskState::Picked);
    let report = herd_verify::read_report(
        &env.run_dir(&herd_core::ids::RunId::parse("task-1-p").unwrap())
            .join("verify-merge.json"),
    )
    .expect("verify-merge.json");
    assert_eq!(report.passed, Some(false));
}

#[tokio::test]
async fn merge_needs_confirmation() {
    let env = picked(VERIFY_TRUE, "echo hi > a.txt").await;
    let before = main_snapshot(&env);
    // A piped "y" is not a terminal: it must not count as confirmation.
    env.herd(["merge", "task-1"])
        .write_stdin("y\n")
        .assert()
        .failure()
        .stderr(contains(
            "refusing to merge without confirmation; pass --yes",
        ));
    assert_eq!(main_snapshot(&env), before);
    assert_eq!(task(&env).await.state, TaskState::Picked);
}

#[tokio::test]
async fn merge_refused_inside_an_agent() {
    let env = picked(VERIFY_TRUE, "echo hi > a.txt").await;
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .env("HERD_RUN_ID", "task-1-p")
        .assert()
        .failure()
        .stderr(contains("HERD_RUN_ID"));
    assert_eq!(main_snapshot(&env), before);
}

#[tokio::test]
async fn merge_refuses_dirty_main_tree() {
    let env = picked(VERIFY_TRUE, "echo hi > a.txt").await;
    std::fs::write(env.repo.join("README.md"), "local edit\n").unwrap();
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("main working tree has uncommitted changes"));
    assert_eq!(main_snapshot(&env), before);
    assert_eq!(
        std::fs::read_to_string(env.repo.join("README.md")).unwrap(),
        "local edit\n"
    );
    assert_eq!(task(&env).await.state, TaskState::Picked);
}

#[tokio::test]
async fn merge_requires_picked() {
    let env = ready(VERIFY_TRUE, "echo hi > a.txt").await;
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("task task-1 is ready").and(contains("herd pick task-1")));
    env.herd(["merge", "task-9", "--yes"])
        .assert()
        .failure()
        .stderr(contains("no such task task-9"));
    assert_eq!(main_snapshot(&env), before);
}

#[tokio::test]
async fn pr_strategy_not_implemented_yet() {
    let head = format!("{VERIFY_TRUE}[merge]\nstrategy = \"pr\"\n");
    let env = picked(&head, "echo hi > a.txt").await;
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("merge strategy \"pr\" is not implemented yet"));
    assert_eq!(main_snapshot(&env), before);
    assert_eq!(task(&env).await.state, TaskState::Picked);
}

fn with_strategy(verify: &str, strategy: &str) -> String {
    format!("{verify}[merge]\nstrategy = \"{strategy}\"\n")
}

fn parents(env: &TestEnv, rev: &str) -> Vec<String> {
    env.git_stdout(&["log", "-1", "--format=%P", rev])
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn temp_worktree(env: &TestEnv) -> std::path::PathBuf {
    env.repo.join(".herd/worktrees/.merge-task-1")
}

#[tokio::test]
async fn merge_strategy_merge_creates_merge_commit() {
    let env = picked(&with_strategy(VERIFY_TRUE, "merge"), "echo hi > a.txt").await;
    commit_on_main(&env, "other.txt", "other\n");
    let old_main = env.git_stdout(&["rev-parse", "main"]);
    let branch_head = env.git_stdout(&["rev-parse", "herd/task-1/p"]);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains("merged task-1: main is now at ").and(contains("(merge)")));
    assert_eq!(parents(&env, "main"), vec![old_main, branch_head]);
    assert_eq!(
        env.git_stdout(&["log", "-1", "--format=%s", "main"]),
        "herd: merge Add file (task-1, p)"
    );
    assert_eq!(env.git_stdout(&["show", "main:a.txt"]), "hi");
    assert_eq!(env.git_stdout(&["show", "main:other.txt"]), "other");
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(!temp_worktree(&env).exists());
    assert_eq!(env.git_stdout(&["status", "--porcelain", "-uno"]), "");
}

#[tokio::test]
async fn merge_strategy_squash_creates_single_commit() {
    let env = picked(&with_strategy(VERIFY_TRUE, "squash"), "echo hi > a.txt").await;
    let old_main = env.git_stdout(&["rev-parse", "main"]);
    let branch_tree = env.git_stdout(&["rev-parse", "herd/task-1/p^{tree}"]);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains("(squash)"));
    assert_eq!(parents(&env, "main"), vec![old_main]);
    assert_eq!(env.git_stdout(&["rev-parse", "main^{tree}"]), branch_tree);
    let body = env.git_stdout(&["log", "-1", "--format=%B", "main"]);
    assert!(
        body.starts_with("herd: Add file (task-1, p)\n\nSquashed ")
            && body.contains(" commit(s) from herd/task-1/p."),
        "{body}"
    );
    assert_eq!(task(&env).await.state, TaskState::Merged);
}

#[tokio::test]
async fn merge_strategy_merge_conflict_sets_flag() {
    let env = picked(
        &with_strategy(VERIFY_TRUE, "merge"),
        "echo agent > README.md",
    )
    .await;
    commit_on_main(&env, "README.md", "main\n");
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains(
            "merge of herd/task-1/p into main conflicts in: README.md; task stays Picked",
        ));
    assert_eq!(main_snapshot(&env), before);
    let t = task(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert!(t.conflict);
}

#[tokio::test]
async fn merge_strategy_squash_verify_fail_keeps_main() {
    // Passes at the end of the run, fails only on the merge candidate.
    let head = with_strategy(
        "[verify]\ncommands = [\"test ! -f a.txt || case $PWD in *.merge-*) false;; esac\"]\n",
        "squash",
    );
    let env = picked(&head, "echo hi > a.txt").await;
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("verify failed after merge; task stays Picked"));
    assert_eq!(main_snapshot(&env), before);
    assert_eq!(task(&env).await.state, TaskState::Picked);
    let report = herd_verify::read_report(
        &env.run_dir(&herd_core::ids::RunId::parse("task-1-p").unwrap())
            .join("verify-merge.json"),
    )
    .expect("verify-merge.json");
    assert_eq!(report.passed, Some(false));
    assert!(!temp_worktree(&env).exists());
}

#[tokio::test]
async fn merge_refuses_when_main_moved_before_fast_forward() {
    // Only in the temporary verify worktree: add a commit to the main repo's main.
    let verify = "[verify]\ncommands = [\"case $PWD in *.merge-*) git -C ../../.. -c core.hooksPath=/dev/null commit --no-verify --allow-empty -q -m moved;; esac\"]\n";
    let env = picked(&with_strategy(verify, "squash"), "echo hi > a.txt").await;
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("cannot fast-forward main; task stays Picked"));
    assert_eq!(
        env.git_stdout(&["log", "-1", "--format=%s", "main"]),
        "moved"
    );
    assert_eq!(task(&env).await.state, TaskState::Picked);
    assert!(!temp_worktree(&env).exists());
}

#[tokio::test]
async fn merge_recovers_stale_verify_worktree() {
    let env = picked(&with_strategy(VERIFY_TRUE, "merge"), "echo hi > a.txt").await;
    let stale = temp_worktree(&env);
    env.git_stdout(&[
        "worktree",
        "add",
        "--detach",
        stale.to_str().unwrap(),
        "HEAD",
    ]);
    assert!(stale.exists());
    env.herd(["merge", "task-1", "--yes"]).assert().success();
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(!stale.exists());
}

#[tokio::test]
async fn merge_strategy_squash_refuses_without_confirmation() {
    let env = picked(&with_strategy(VERIFY_TRUE, "squash"), "echo hi > a.txt").await;
    let before = main_snapshot(&env);
    env.herd(["merge", "task-1"])
        .write_stdin("y\n")
        .assert()
        .failure()
        .stderr(contains(
            "refusing to merge without confirmation; pass --yes",
        ));
    assert_eq!(main_snapshot(&env), before);
    assert!(!temp_worktree(&env).exists());
    assert_eq!(task(&env).await.state, TaskState::Picked);
}

#[tokio::test]
async fn merge_lists_files_left_by_verify() {
    let head = "[verify]\ncommands = [\"echo out > verify-out.txt\"]\n";
    let env = picked(head, "echo hi > a.txt").await;
    env.herd(["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(
            contains("1 manually changed file(s)")
                .and(contains("  verify-out.txt\n"))
                .and(contains("merged task-1")),
        );
}

#[tokio::test]
async fn merge_ignores_redirected_dot_git() {
    let env = picked(VERIFY_TRUE, "echo hi > a.txt").await;
    std::fs::write(worktree(&env).join("manual.txt"), "by hand\n").unwrap();
    // The worktree's `.git` pointer now names the main repository.
    std::fs::write(
        worktree(&env).join(".git"),
        format!("gitdir: {}\n", env.repo.join(".git").display()),
    )
    .unwrap();
    env.herd(["merge", "task-1", "--yes"]).assert().success();
    assert_eq!(env.git_stdout(&["show", "main:manual.txt"]), "by hand");
    assert_eq!(env.git_stdout(&["show", "main:a.txt"]), "hi");
    assert_eq!(env.git_stdout(&["status", "--porcelain", "-uno"]), "");
}
