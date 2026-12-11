#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use herd_cli::paths::HerdPaths;
use herd_core::ids::{ProfileId, TaskId};
use tempfile::TempDir;

pub struct TestEnv {
    pub repo: PathBuf,
    pub herd_home: PathBuf,
    pub paths: HerdPaths,
    _tmp: TempDir,
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

impl TestEnv {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        let herd_home = root.join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&herd_home).unwrap();
        git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "init"]);
        // Library code reads HERD_HOME from the process env; tests only use it
        // through child processes or by constructing paths explicitly.
        let paths = HerdPaths::for_repo(repo.clone(), herd_home.clone());
        Self {
            repo,
            herd_home,
            paths,
            _tmp: tmp,
        }
    }

    pub fn herd<I, S>(&self, args: I) -> assert_cmd::Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut c = assert_cmd::Command::cargo_bin("herd").unwrap();
        c.current_dir(&self.repo).env("HERD_HOME", &self.herd_home);
        c.args(args);
        c
    }
}

pub fn pid(s: &str) -> ProfileId {
    ProfileId::parse(s).unwrap()
}

pub fn tid(n: u64) -> TaskId {
    TaskId::from_seq(n)
}
