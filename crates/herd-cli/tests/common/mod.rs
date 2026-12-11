#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use herd_cli::paths::HerdPaths;
use herd_core::ids::{ProfileId, RunId, TaskId};
use herd_store::{RunRecord, Store};
use tempfile::TempDir;

pub struct TestEnv {
    pub repo: PathBuf,
    pub herd_home: PathBuf,
    pub paths: HerdPaths,
    _tmp: TempDir,
}

fn herd_exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_herd"))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Kills every supervisor and agent process group recorded in the DB.
/// Runs on its own thread + runtime so it also works from `Drop` inside a tokio test.
fn kill_all_recorded(db: PathBuf) {
    if !db.exists() {
        return;
    }
    let _ = std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async {
            let Ok(store) = Store::open(&db).await else {
                return;
            };
            let Ok(runs) = store.list_runs(None).await else {
                return;
            };
            // Some tests record this very process (or its group) as a stand-in
            // for a reused pid; never signal ourselves, init, or "all processes".
            let me = std::process::id() as i32;
            // SAFETY: getpgrp has no preconditions.
            let my_group = unsafe { libc::getpgrp() };
            for r in runs {
                // SAFETY: plain signal delivery to pids recorded by our own children.
                unsafe {
                    if let Some(p) = r.supervisor_pid
                        && p > 1
                        && p != me
                    {
                        libc::kill(p, libc::SIGKILL);
                    }
                    if let Some(pg) = r.agent_pgid
                        && pg > 1
                        && pg != my_group
                    {
                        libc::kill(-pg, libc::SIGKILL);
                    }
                }
            }
        });
    })
    .join();
}

/// Panic-safe cleanup: a failing assertion must not leak `sleep` processes.
impl Drop for TestEnv {
    fn drop(&mut self) {
        kill_all_recorded(self.paths.db.clone());
    }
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

impl TestEnv {
    /// A repo whose `herd.toml` holds one `exec` profile running `argv`.
    pub fn with_exec_profile(id: &str, argv: &[&str]) -> Self {
        let mut cmd = toml_edit::Array::new();
        for a in argv {
            cmd.push(*a);
        }
        Self::with_config(&format!(
            "[profiles.{id}]\nkind = \"exec\"\ncommand = {cmd}\n"
        ))
    }

    /// A repo whose `herd.toml` holds several `exec` profiles, each running `sh -c <cmd>`.
    pub fn with_exec_profiles(profiles: &[(&str, &str)]) -> Self {
        Self::with_config(&Self::exec_profiles_toml("", profiles))
    }

    /// Raw `herd.toml` text: `head` followed by the given `sh -c` exec profiles.
    pub fn exec_profiles_toml(head: &str, profiles: &[(&str, &str)]) -> String {
        let mut out = String::from(head);
        for (id, cmd) in profiles {
            let mut argv = toml_edit::Array::new();
            for a in ["sh", "-c", cmd] {
                argv.push(a);
            }
            out.push_str(&format!(
                "\n[profiles.{id}]\nkind = \"exec\"\ncommand = {argv}\n"
            ));
        }
        out
    }

    /// A repo with the given raw `herd.toml`.
    pub fn with_config(toml: &str) -> Self {
        let env = Self::new();
        std::fs::write(&env.paths.config, toml).unwrap();
        env
    }

    pub async fn store(&self) -> Store {
        self.paths.ensure_dirs().unwrap();
        Store::open(&self.paths.db).await.unwrap()
    }

    /// Creates a task and a run (state Starting) for `profile`.
    pub async fn new_run(&self, profile: &str) -> RunId {
        let store = self.store().await;
        let task = store
            .create_task("test task", "the test prompt", &[])
            .await
            .unwrap();
        store.create_run(&task, &pid(profile)).await.unwrap().id
    }

    pub fn run_dir(&self, run: &RunId) -> PathBuf {
        self.paths.runs.join(run.as_str())
    }

    pub fn supervisor_log(&self, run: &RunId) -> String {
        std::fs::read_to_string(self.run_dir(run).join("supervisor.log")).unwrap_or_default()
    }

    /// Polls until `cond` holds for the run; panics with diagnostics after 20 s.
    pub async fn wait_until(&self, run: &RunId, cond: impl Fn(&RunRecord) -> bool) -> RunRecord {
        let store = self.store().await;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let r = store.get_run(run).await.unwrap().expect("run exists");
            if cond(&r) {
                return r;
            }
            if Instant::now() > deadline {
                panic!(
                    "timed out waiting for run {run}; last record: {r:?}\nsupervisor.log:\n{}",
                    self.supervisor_log(run)
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Polls until the task is Ready; panics with the task and run states after 20 s.
    pub async fn wait_task_ready(&self, task: &str) {
        let store = self.store().await;
        let id = TaskId::parse(task).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let t = store.get_task(&id).await.unwrap().expect("task exists");
            if t.state == herd_core::state::TaskState::Ready {
                return;
            }
            if Instant::now() > deadline {
                let runs = store.list_runs(Some(&id)).await.unwrap();
                panic!("timed out waiting for {task} to be Ready; task {t:?}; runs {runs:?}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Kills every recorded agent process group and supervisor now (also done on drop).
    pub async fn kill_runs(&self) {
        kill_all_recorded(self.paths.db.clone());
    }

    /// `new_run` plus a detached supervisor from the cargo-built `herd` binary.
    pub async fn start_run(&self, profile: &str) -> RunId {
        let run = self.new_run(profile).await;
        herd_cli::supervisor::spawn_supervisor_with_exe(herd_exe(), &self.paths, &run).unwrap();
        run
    }

    pub async fn wait_state(&self, run: &RunId, state: herd_core::state::RunState) -> RunRecord {
        self.wait_until(run, |r| r.state == state).await
    }

    pub async fn wait_terminal(&self, run: &RunId) -> RunRecord {
        self.wait_until(run, |r| r.state.is_terminal()).await
    }

    pub fn transcript(&self, run: &RunId) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(self.run_dir(run).join("transcript.jsonl")).unwrap();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    pub fn diff(&self, run: &RunId) -> String {
        String::from_utf8_lossy(&std::fs::read(self.run_dir(run).join("diff.patch")).unwrap())
            .into_owned()
    }
}

pub fn pid(s: &str) -> ProfileId {
    ProfileId::parse(s).unwrap()
}

pub fn tid(n: u64) -> TaskId {
    TaskId::from_seq(n)
}

/// Writes an executable script atomically (temp file + rename) so a concurrent
/// `exec` never sees a file still open for writing (`ETXTBSY`).
pub fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, body).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}
