//! Inherited git environment must not redirect herd's git calls. One test per
//! binary: it changes this process's environment.

use herd_core::ids::{ProfileId, TaskId};
use herd_git::*;
use std::path::Path;
use std::process::Command;

const VARS: &[&str] = &[
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CEILING_DIRECTORIES",
];

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    for v in VARS {
        cmd.env_remove(v);
    }
    let out = cmd
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn inherited_git_env_is_scrubbed() {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["config", "user.name", "test"]);
    git(
        repo.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    git(repo.path(), &["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "init"]);
    let bogus = repo.path().join("bogus");
    // SAFETY: the only test in this binary; no other thread reads the env.
    unsafe {
        std::env::set_var("GIT_INDEX_FILE", bogus.join("index"));
        std::env::set_var("GIT_OBJECT_DIRECTORY", &bogus);
        std::env::set_var("GIT_ALTERNATE_OBJECT_DIRECTORIES", &bogus);
        std::env::set_var("GIT_CONFIG_COUNT", "1");
        std::env::set_var("GIT_CONFIG_KEY_0", "user.name");
        std::env::set_var("GIT_CONFIG_VALUE_0", "injected");
        std::env::set_var("GIT_CONFIG_PARAMETERS", "'user.email'='injected@x'");
        std::env::set_var("GIT_CEILING_DIRECTORIES", repo.path());
    }
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &TaskId::from_seq(1),
        &ProfileId::parse("p").unwrap(),
        "main",
    )
    .unwrap();
    std::fs::write(wt.path.join("new.txt"), "hi\n").unwrap();
    assert!(commit_all(&wt.tree(), "herd: x").unwrap());
    let out = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .arg("-C")
        .arg(&wt.path)
        .args(["log", "-1", "--format=%an <%ae>"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "test <test@example.invalid>"
    );
    assert!(!bogus.exists());
}
