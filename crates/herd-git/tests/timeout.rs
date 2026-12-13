//! Recovery after a git command times out. Every test here sets the
//! process-wide command timeout to 1 s, so they live in their own binary.

use herd_core::ids::{ProfileId, TaskId};
use herd_git::*;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn git_out(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_out(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repo whose `main` moved after the run's worktree was cut, so rebasing the
/// run's branch onto `main` replays one commit.
fn diverged() -> (tempfile::TempDir, Worktree) {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    git(r, &["init", "-q", "-b", "main"]);
    git(r, &["config", "user.name", "test"]);
    git(r, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(r.join("a.txt"), "a\n").unwrap();
    git(r, &["add", "-A"]);
    git(r, &["commit", "-q", "-m", "init"]);
    let wt = create_worktree(
        r,
        Path::new(".herd/worktrees"),
        &TaskId::from_seq(1),
        &ProfileId::parse("p").unwrap(),
        "main",
    )
    .unwrap();
    std::fs::write(wt.path.join("b.txt"), "b\n").unwrap();
    assert!(commit_all(&wt.tree(), "b").unwrap());
    std::fs::write(r.join("c.txt"), "c\n").unwrap();
    git(r, &["add", "-A"]);
    git(r, &["commit", "-q", "-m", "c"]);
    (d, wt)
}

fn head_ref(wt: &Worktree) -> String {
    let o = git_out(&wt.path, &["symbolic-ref", "-q", "HEAD"]);
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn in_progress(wt: &Worktree) -> bool {
    wt.git_dir.join("rebase-merge").exists() || wt.git_dir.join("rebase-apply").exists()
}

#[test]
fn timed_out_rebase_is_aborted() {
    set_command_timeout(Duration::from_secs(1));
    let (d, wt) = diverged();
    // Signing the replayed commit hangs (no index.lock is held then).
    let gpg = d.path().join("gpg.sh");
    std::fs::write(&gpg, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&gpg, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    git(d.path(), &["config", "commit.gpgsign", "true"]);
    git(d.path(), &["config", "gpg.program", gpg.to_str().unwrap()]);
    let before = git(&wt.path, &["rev-parse", "HEAD"]);
    let err = rebase(&wt.tree(), "refs/heads/main").unwrap_err();
    assert!(matches!(err, GitError::Timeout { .. }), "{err}");
    assert!(err.to_string().contains("timed out after 1 s"), "{err}");
    assert!(!in_progress(&wt), "rebase still in progress");
    assert_eq!(head_ref(&wt), format!("refs/heads/{}", wt.branch));
    assert_eq!(git(&wt.path, &["rev-parse", "HEAD"]), before);
}

#[test]
fn timed_out_rebase_that_cannot_be_aborted_names_recovery() {
    set_command_timeout(Duration::from_secs(1));
    let (d, wt) = diverged();
    // Checking out a file hangs every time, also during `rebase --abort`.
    git(d.path(), &["config", "filter.slow.smudge", "sleep 30"]);
    git(d.path(), &["config", "filter.slow.clean", "cat"]);
    std::fs::create_dir_all(d.path().join(".git/info")).unwrap();
    std::fs::write(d.path().join(".git/info/attributes"), "*.txt filter=slow\n").unwrap();
    let err = rebase(&wt.tree(), "refs/heads/main")
        .unwrap_err()
        .to_string();
    let want = format!(
        "git rebase timed out and could not be aborted; run: git -C {} rebase --abort",
        wt.path.display()
    );
    assert!(err.contains(&want), "{err}");
    let lock = wt.git_dir.join("index.lock");
    if lock.exists() {
        assert!(
            err.contains(&format!(
                "{} exists: the killed git left it behind",
                lock.display()
            )),
            "{err}"
        );
    }
}

#[test]
fn timeout_names_stale_index_lock() {
    set_command_timeout(Duration::from_secs(1));
    let (d, wt) = diverged();
    git(d.path(), &["config", "filter.slow.clean", "sleep 30"]);
    std::fs::create_dir_all(d.path().join(".git/info")).unwrap();
    std::fs::write(d.path().join(".git/info/attributes"), "*.txt filter=slow\n").unwrap();
    // `git add -A` runs the clean filter while holding the index lock.
    std::fs::write(wt.path.join("new.txt"), "x\n").unwrap();
    let err = worktree_diff(&wt.tree(), &wt.base_commit).unwrap_err();
    assert!(matches!(err, GitError::Timeout { .. }), "{err}");
    let lock = wt.git_dir.join("index.lock");
    assert!(lock.exists(), "git should have left its lock");
    assert!(
        err.to_string().ends_with(&format!(
            "; {} exists: the killed git left it behind, or another git process created it \
             meanwhile; remove it once no git process is running, then check git status",
            lock.display()
        )),
        "{err}"
    );
    // herd never deletes it.
    assert!(lock.exists());
}

#[test]
fn lock_present_before_is_not_blamed() {
    set_command_timeout(Duration::from_secs(1));
    let (d, wt) = diverged();
    // A clean filter on the untracked file hangs the rebase while it
    // refreshes the index, before git needs index.lock; the lock someone else
    // holds is therefore not the killed git's.
    git(d.path(), &["config", "filter.slow.clean", "sleep 30"]);
    std::fs::create_dir_all(d.path().join(".git/info")).unwrap();
    std::fs::write(d.path().join(".git/info/attributes"), "*.txt filter=slow\n").unwrap();
    std::fs::write(wt.path.join("new.txt"), "x\n").unwrap();
    // Make a tracked file stat-dirty with the same size, so git must hash it
    // (through the filter) to know whether it changed. Without this the hang
    // only happens when the entry is racily clean; otherwise git got to
    // index.lock first and failed fast, which made this test flaky (~6%).
    std::fs::write(wt.path.join("b.txt"), "x\n").unwrap();
    let lock = wt.git_dir.join("index.lock");
    std::fs::write(&lock, "").unwrap();
    let err = rebase(&wt.tree(), "refs/heads/main").unwrap_err();
    assert!(matches!(err, GitError::Timeout { .. }), "{err}");
    let text = err.to_string();
    assert!(!text.contains("killed git left it behind"), "{text}");
    assert!(
        text.contains(&format!(
            "; {} exists (it was already there when this git command started): another git \
             process may be running; remove it only once none is, then check git status",
            lock.display()
        )),
        "{text}"
    );
    assert!(lock.exists());
}
