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

// ---- strategy = "pr" (a fake `gh` on PATH; never the real gh or the network) ----

const PR_URL: &str = "https://example.invalid/o/r/pull/7";

struct Gh {
    dir: std::path::PathBuf,
    remote: std::path::PathBuf,
}

impl Gh {
    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("calls.log")).unwrap_or_default()
    }
    /// One entry per gh call, arguments split on the unit separator.
    fn calls(&self) -> Vec<Vec<String>> {
        self.log()
            .split('\u{1e}')
            .filter(|r| !r.is_empty())
            .map(|r| {
                let mut v: Vec<String> = r.split('\u{1f}').map(str::to_string).collect();
                v.pop(); // every argument is followed by the separator
                v
            })
            .collect()
    }
    fn set_view(&self, json: &str) {
        std::fs::write(self.dir.join("view.json"), json).unwrap();
    }
    fn fail_create_and_list(&self, url: &str) {
        std::fs::write(self.dir.join("create_fails"), "").unwrap();
        std::fs::write(self.dir.join("list.txt"), format!("{url}\n")).unwrap();
    }
    fn remote_has(&self, branch: &str) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&self.remote)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .status()
            .unwrap()
            .success()
    }
}

/// A picked task whose repo has a bare temp remote `origin` and a fake `gh`.
async fn pr_env(cmd: &str) -> (TestEnv, Gh) {
    let env = picked(&with_strategy(VERIFY_TRUE, "pr"), cmd).await;
    pr_setup(env)
}

/// Adds the bare remote `origin` and the fake `gh` to `env`.
fn pr_setup(env: TestEnv) -> (TestEnv, Gh) {
    let root = env.repo.parent().unwrap().to_path_buf();
    let remote = root.join("remote.git");
    std::process::Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .status()
        .unwrap();
    env.git_stdout(&["remote", "add", "origin", remote.to_str().unwrap()]);
    let dir = root.join("fakegh");
    std::fs::create_dir_all(&dir).unwrap();
    let gh = dir.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\nprintf '%s\\037' \"$@\" >> \"$FAKE_GH_DIR/calls.log\"\nprintf '\\036' >> \"$FAKE_GH_DIR/calls.log\"\n\
         if [ -e \"$FAKE_GH_DIR/stop\" ]; then kill -STOP $$; fi\n\
         case \"$2\" in view) cat \"$FAKE_GH_DIR/view.json\";; \
         list) if [ -e \"$FAKE_GH_DIR/list_fails\" ]; then echo 'boom' >&2; exit 1; fi; cat \"$FAKE_GH_DIR/list.txt\" 2>/dev/null;; \
         create) if [ -e \"$FAKE_GH_DIR/create_fails\" ]; then echo 'already exists' >&2; exit 1; fi; echo \"$FAKE_GH_URL\";; \
         *) echo \"$FAKE_GH_URL\";; esac\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    (env, Gh { dir, remote })
}

fn herd_gh<const N: usize>(env: &TestEnv, gh: &Gh, args: [&str; N]) -> assert_cmd::Command {
    let path = format!(
        "{}:{}",
        gh.dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut c = env.herd(args);
    c.env("PATH", path)
        .env("FAKE_GH_DIR", &gh.dir)
        .env("FAKE_GH_URL", PR_URL);
    c
}

#[tokio::test]
async fn pr_opens_pull_request() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    let before = env.git_stdout(&["rev-parse", "refs/heads/main"]);
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains(format!("opened {PR_URL}")));
    assert!(gh.remote_has("herd/task-1/p"));
    let calls = gh.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let c = &calls[0];
    assert_eq!(
        c[..9],
        [
            "pr",
            "create",
            "--base",
            "main",
            "--head",
            "herd/task-1/p",
            "--title",
            "Add file",
            "--body"
        ]
    );
    assert_eq!(
        c[9],
        "Opened by herd for task task-1 (agent p).\n\nVerify after rebase onto main: passed (1 command(s))."
    );
    assert_eq!(env.git_stdout(&["rev-parse", "refs/heads/main"]), before);
    let t = task(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert_eq!(t.pr_url.as_deref(), Some(PR_URL));
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains(format!("pr {PR_URL}")));
}

#[tokio::test]
async fn pr_second_merge_updates_without_new_pr() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    gh.set_view("{\"state\":\"OPEN\",\"mergeCommit\":null}");
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains(format!(
            "pushed herd/task-1/p; pull request {PR_URL}"
        )));
    let calls = gh.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[1][..3], ["pr", "view", PR_URL]);
    assert_eq!(calls.iter().filter(|c| c[1] == "create").count(), 1);
}

#[tokio::test]
async fn pr_merged_marks_task_merged() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    // The PR was merged on the host and pulled: main contains the branch.
    env.git_stdout(&["merge", "--ff-only", "herd/task-1/p"]);
    let oid = env.git_stdout(&["rev-parse", "refs/heads/main"]);
    gh.set_view(&format!(
        "{{\"state\":\"MERGED\",\"mergeCommit\":{{\"oid\":\"{oid}\"}}}}"
    ));
    // No --yes and no TTY: recording a merged PR needs no confirmation.
    herd_gh(&env, &gh, ["merge", "task-1"])
        .assert()
        .success()
        .stdout(contains(format!(
            "merged task-1 via {PR_URL}: main contains {}",
            &oid[..7]
        )));
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(!branch_exists(&env, "herd/task-1/p"));
}

/// Opens the PR, pulls its merge into main, and lets `edit` touch the worktree after.
async fn pr_merged_with(edit: impl Fn(&TestEnv, &std::path::Path)) -> (TestEnv, Gh, String) {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    env.git_stdout(&["merge", "--ff-only", "herd/task-1/p"]);
    let oid = env.git_stdout(&["rev-parse", "refs/heads/main"]);
    let wt = worktree(&env);
    edit(&env, &wt);
    gh.set_view(&format!(
        "{{\"state\":\"MERGED\",\"mergeCommit\":{{\"oid\":\"{oid}\"}}}}"
    ));
    let out = herd_gh(&env, &gh, ["merge", "task-1"]).assert().success();
    let out = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    (env, gh, out)
}

#[tokio::test]
async fn pr_merged_keeps_worktree_with_local_changes() {
    let (env, _gh, out) = pr_merged_with(|_, wt| {
        std::fs::write(wt.join("mine.txt"), "precious").unwrap();
    })
    .await;
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(worktree(&env).join("mine.txt").exists());
    assert!(branch_exists(&env, "herd/task-1/p"));
    assert!(out.contains("warning: kept "), "{out}");
    assert!(
        out.contains("the worktree has uncommitted changes"),
        "{out}"
    );
}

#[tokio::test]
async fn pr_merged_keeps_branch_with_unpushed_commit() {
    let (env, _gh, out) = pr_merged_with(|_, wt| {
        std::fs::write(wt.join("more.txt"), "x").unwrap();
        for args in [&["add", "-A"][..], &["commit", "-q", "-m", "more"][..]] {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(wt)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok);
        }
    })
    .await;
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(worktree(&env).join("more.txt").exists());
    assert!(branch_exists(&env, "herd/task-1/p"));
    assert!(out.contains("warning: kept "), "{out}");
}

#[tokio::test]
async fn pr_merged_but_main_stale_errors() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    let oid = env.git_stdout(&["rev-parse", "refs/heads/herd/task-1/p"]);
    gh.set_view(&format!(
        "{{\"state\":\"MERGED\",\"mergeCommit\":{{\"oid\":\"{oid}\"}}}}"
    ));
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("git pull"));
    assert_eq!(task(&env).await.state, TaskState::Picked);
}

#[tokio::test]
async fn pr_closed_clears_url() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    gh.set_view("{\"state\":\"CLOSED\",\"mergeCommit\":null}");
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("was closed without merging"));
    let t = task(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert_eq!(t.pr_url, None);
}

#[tokio::test]
async fn pr_push_rejected_keeps_task_picked() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    env.git_stdout(&["remote", "set-url", "origin", "/nonexistent/remote.git"]);
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("cannot push herd/task-1/p to origin"));
    assert_eq!(task(&env).await.pr_url, None);
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn pr_gh_missing_errors() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    // A PATH with git, sh and true but no gh.
    let bin = gh.dir.join("nogh");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["git", "sh", "true"] {
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .unwrap();
        let found = String::from_utf8(out.stdout).unwrap();
        std::os::unix::fs::symlink(found.trim(), bin.join(tool)).unwrap();
    }
    env.herd(["merge", "task-1", "--yes"])
        .env("PATH", &bin)
        .assert()
        .failure()
        .stderr(contains("cannot run gh"));
    let t = task(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert_eq!(t.pr_url, None);
}

#[tokio::test]
async fn pr_without_confirmation_is_refused_before_pushing() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    herd_gh(&env, &gh, ["merge", "task-1"])
        .assert()
        .failure()
        .stderr(contains("refusing to merge without confirmation"));
    assert!(!gh.remote_has("herd/task-1/p"));
}

#[tokio::test]
async fn pr_url_cleared_when_another_agent_is_picked() {
    let head = with_strategy(VERIFY_TRUE, "pr");
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        &head,
        &[("p", "echo a > a.txt"), ("q", "echo b > b.txt")],
    ));
    env.herd(["task", "add", "Add file", "--agents", "p,q"])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;
    env.herd(["pick", "task-1", "p"]).assert().success();
    let (env, gh) = pr_setup(env);
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    assert_eq!(task(&env).await.pr_url.as_deref(), Some(PR_URL));

    env.herd(["pick", "task-1", "q"]).assert().success();
    assert_eq!(task(&env).await.pr_url, None);
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("pr https://").not());
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains(format!("opened {PR_URL}")));
    let calls = gh.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(
        calls[1][..6],
        ["pr", "create", "--base", "main", "--head", "herd/task-1/q"]
    );
}

fn git_in(wt: &std::path::Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

#[tokio::test]
async fn pr_merged_keeps_worktree_when_inspection_fails() {
    let (env, _gh, out) = pr_merged_with(|env, wt| {
        // Unregister the worktree so herd cannot find its git dir.
        let admin = env
            .repo
            .join(".git/worktrees")
            .join(wt.file_name().unwrap());
        std::fs::remove_file(admin.join("gitdir")).unwrap();
    })
    .await;
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(worktree(&env).exists());
    assert!(branch_exists(&env, "herd/task-1/p"));
    assert!(out.contains("cannot inspect the worktree"), "{out}");
}

#[tokio::test]
async fn pr_merged_squash_warning_names_reason() {
    let (_env, _gh, out) = pr_merged_with(|_, wt| {
        std::fs::write(wt.join("more.txt"), "x").unwrap();
        git_in(wt, &["add", "-A"]);
        git_in(wt, &["commit", "-q", "-m", "more"]);
    })
    .await;
    assert!(
        out.contains("has commits not reachable from main (normal after a squash or rebase merge"),
        "{out}"
    );
}

#[tokio::test]
async fn pr_merged_dirty_warning_names_reason() {
    let (_env, _gh, out) = pr_merged_with(|_, wt| {
        std::fs::write(wt.join("mine.txt"), "x").unwrap();
    })
    .await;
    assert!(
        out.contains("the worktree has uncommitted changes"),
        "{out}"
    );
}

#[tokio::test]
async fn pr_merged_missing_worktree_keeps_unmerged_branch() {
    let (env, _gh, out) = pr_merged_with(|env, wt| {
        std::fs::write(wt.join("more.txt"), "x").unwrap();
        git_in(wt, &["add", "-A"]);
        git_in(wt, &["commit", "-q", "-m", "more"]);
        env.git_stdout(&["worktree", "remove", "--force", wt.to_str().unwrap()]);
    })
    .await;
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(branch_exists(&env, "herd/task-1/p"));
    assert!(out.contains("warning: kept herd/"), "{out}");
}

#[tokio::test]
async fn pr_create_failure_records_existing_pr() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    let url = "https://github.com/o/r/pull/7";
    gh.fail_create_and_list(url);
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success()
        .stdout(contains(format!(
            "found open pull request {url}; recorded it"
        )));
    let t = task(&env).await;
    assert_eq!(t.state, TaskState::Picked);
    assert_eq!(t.pr_url.as_deref(), Some(url));
}

#[tokio::test]
async fn pr_create_failure_without_open_pr_keeps_error() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    std::fs::write(gh.dir.join("create_fails"), "").unwrap();
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains("gh pr create printed no URL"));
    assert_eq!(task(&env).await.pr_url, None);
}

#[tokio::test]
async fn gh_pr_list_failure_is_warned() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    std::fs::write(gh.dir.join("create_fails"), "").unwrap();
    std::fs::write(gh.dir.join("list_fails"), "").unwrap();
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .failure()
        .stderr(contains(
            "warning: cannot look up an open pull request for herd/task-1/",
        ))
        .stderr(contains("gh pr create printed no URL"));
}

#[tokio::test]
async fn pick_other_run_notes_open_pr() {
    let head = with_strategy(VERIFY_TRUE, "pr");
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        &head,
        &[("p", "echo a > a.txt"), ("q", "echo b > b.txt")],
    ));
    env.herd(["task", "add", "Add file", "--agents", "p,q"])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;
    env.herd(["pick", "task-1", "p"]).assert().success();
    let (env, gh) = pr_setup(env);
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    env.herd(["pick", "task-1", "q"])
        .assert()
        .success()
        .stdout(contains(format!(
            "note: pull request {PR_URL} is still open;"
        )));
    assert_eq!(task(&env).await.pr_url, None);
}

#[tokio::test]
async fn pr_merged_missing_worktree_and_branch_finishes_quietly() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .assert()
        .success();
    env.git_stdout(&["merge", "--ff-only", "herd/task-1/p"]);
    let oid = env.git_stdout(&["rev-parse", "refs/heads/main"]);
    let wt = worktree(&env);
    env.git_stdout(&["worktree", "remove", "--force", wt.to_str().unwrap()]);
    env.git_stdout(&["branch", "-D", "herd/task-1/p"]);
    gh.set_view(&format!(
        "{{\"state\":\"MERGED\",\"mergeCommit\":{{\"oid\":\"{oid}\"}}}}"
    ));
    let out = herd_gh(&env, &gh, ["merge", "task-1"]).assert().success();
    let out = out.get_output();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(!stdout.contains("warning"), "{stdout}");
    assert!(!stderr.contains("warning"), "{stderr}");
    assert_eq!(task(&env).await.state, TaskState::Merged);
    assert!(!branch_exists(&env, "herd/task-1/p"));
    assert!(!env.git_stdout(&["worktree", "list"]).contains("task-1-p"));
}

#[tokio::test]
async fn gh_waiting_for_terminal_is_stopped() {
    let (env, gh) = pr_env("echo hi > a.txt").await;
    std::fs::write(gh.dir.join("stop"), "").unwrap();
    herd_gh(&env, &gh, ["merge", "task-1", "--yes"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .failure()
        .stderr(contains("needs terminal input; run it yourself"));
    assert_eq!(task(&env).await.pr_url, None);
}

#[tokio::test]
async fn git_timeout_from_herd_toml_applies() {
    let head = format!("{VERIFY_TRUE}[git]\ntimeout = \"1s\"\n");
    let env = picked(&head, "echo hi > a.txt").await;
    // Checking a.txt out in the main tree hangs.
    env.git_stdout(&["config", "filter.slow.smudge", "sleep 30"]);
    std::fs::create_dir_all(env.repo.join(".git/info")).unwrap();
    std::fs::write(env.repo.join(".git/info/attributes"), "*.txt filter=slow\n").unwrap();
    let start = std::time::Instant::now();
    env.herd(["merge", "task-1", "--yes"])
        .timeout(std::time::Duration::from_secs(25))
        .assert()
        .failure()
        .stderr(contains("timed out after 1 s"));
    assert!(start.elapsed() < std::time::Duration::from_secs(20));
    assert_eq!(task(&env).await.state, TaskState::Picked);
}
