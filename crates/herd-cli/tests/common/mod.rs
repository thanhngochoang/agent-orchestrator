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
        Self::from_tempdir(tempfile::tempdir().unwrap())
    }

    /// Like [`TestEnv::new`], but rooted in cargo's per-target temp dir
    /// instead of the system temp dir: a sandboxed agent may write `/tmp`,
    /// `/var/tmp` and `$TMPDIR`, so the repo must not be beneath them.
    pub fn outside_tmp() -> Self {
        let parent = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let mut temp_roots = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
        temp_roots.extend(std::env::var_os("TMPDIR").map(PathBuf::from));
        for t in temp_roots {
            let t = std::fs::canonicalize(&t).unwrap_or(t);
            assert!(
                !parent.starts_with(&t),
                "{} is beneath {}",
                parent.display(),
                t.display()
            );
        }
        Self::from_tempdir(tempfile::tempdir_in(parent).unwrap())
    }

    fn from_tempdir(tmp: TempDir) -> Self {
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let repo = root.join("repo");
        let herd_home = root.join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&herd_home).unwrap();
        git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "init"]);
        // herd's own end-of-run commit uses the repo's git identity; give the
        // test repo one so the result does not depend on the developer's config.
        git(&repo, &["config", "user.name", "test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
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

/// The scenario loop shared by the fake CLIs. `$D` is the fake's state dir:
/// the scenario is read on fd 3, so `read` consumes the process's stdin.
/// Commands: `emit <json>`, `read` (one stdin line appended to
/// `received.jsonl`), `sleep <s>`, `stderr <text>`, `exit <n>`, `wait-eof`,
/// `sh <command line>` (run with `sh -c` in the agent's cwd, stdin from
/// `/dev/null`). Argv goes to `argv.txt`, the cwd to `cwd.txt`.
const FAKE_CLI_LOOP: &str = r#"pwd > "$D/cwd.txt"
: > "$D/argv.txt"
for a in "$@"; do printf '%s\n' "$a" >> "$D/argv.txt"; done
exec 3< "$D/scenario"
while IFS= read -r line <&3; do
  cmd=${line%% *}
  arg=${line#* }
  case "$cmd" in
    emit) printf '%s\n' "$arg" ;;
    read) IFS= read -r got; printf '%s\n' "$got" >> "$D/received.jsonl" ;;
    sleep) sleep "$arg" ;;
    stderr) printf '%s\n' "$arg" >&2 ;;
    exit) exit "$arg" ;;
    wait-eof) cat > /dev/null ;;
    sh) sh -c "$arg" < /dev/null ;;
  esac
done
exit 0
"#;

/// Fake `claude` CLI driven by `$CLAUDE_CONFIG_DIR/scenario` (see
/// [`FAKE_CLI_LOOP`] for the commands).
pub fn fake_claude_script() -> String {
    format!(
        r#"#!/bin/sh
case "$1" in
  --version) echo '2.1.319 (Claude Code)'; exit 0 ;;
  --help) cat <<'HERD_FAKE_HELP_EOF'
{help}HERD_FAKE_HELP_EOF
    exit 0 ;;
esac
D="$CLAUDE_CONFIG_DIR"
{body}"#,
        help = include_str!("../fixtures/fake-cli/claude-help.txt"),
        body = FAKE_CLI_LOOP
    )
}

/// Fake `agy` whose state dir `dir` is baked in (agy gets no per-profile env).
pub fn fake_agy_script(dir: &Path) -> String {
    let q = dir.to_str().unwrap().replace('\'', "'\\''");
    format!(
        r#"#!/bin/sh
case "$1" in
  --version) echo '1.5.28'; exit 0 ;;
  --help) echo 'Usage: agy [command]'; echo '  acp   Start the Agent Client Protocol server'; exit 0 ;;
esac
if [ "$1 $2" = "acp --help" ]; then
  echo 'Usage: agy acp [flags]'; echo '  --app-data-dir string'; echo '  --gemini-dir string'; echo '  --login'; exit 0
fi
D='{q}'
{FAKE_CLI_LOOP}"#
    )
}

/// Fake `codex` CLI driven by `$CODEX_HOME/scenario` (see [`FAKE_CLI_LOOP`]).
pub fn fake_codex_script() -> String {
    format!(
        r#"#!/bin/sh
case "$1" in
  --version) echo 'codex-cli 0.0.0-fake'; exit 0 ;;
  --help) echo 'Usage: codex [OPTIONS] [PROMPT]'; echo '  app-server  [experimental] Run the app server'; exit 0 ;;
esac
D="$CODEX_HOME"
{FAKE_CLI_LOOP}"#
    )
}

impl TestEnv {
    /// Temp directory holding the repo, `HERD_HOME` and fake CLI state.
    pub fn root(&self) -> PathBuf {
        self.repo.parent().unwrap().to_path_buf()
    }

    /// `config_dir` of a profile created by [`TestEnv::with_fake_claude`]
    /// (the state dir of any fake CLI profile).
    pub fn claude_dir(&self, profile: &str) -> PathBuf {
        self.root().join(format!("claude-{profile}"))
    }

    /// State dir of a fake CLI profile (`config_dir` for `claude`).
    pub fn cli_dir(&self, profile: &str) -> PathBuf {
        self.claude_dir(profile)
    }

    /// Records `ok` for `profile` in `profile_status`, as `herd profile check`
    /// would (own thread and runtime: callable from sync and async tests).
    pub fn mark_checked(&self, profile: &str) {
        self.paths.ensure_dirs().unwrap();
        let db = self.paths.db.clone();
        let id = pid(profile);
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let store = Store::open(&db).await.unwrap();
                    store
                        .set_profile_status(&id, &herd_core::request::ProfileStatus::Ok, "", 0)
                        .await
                        .unwrap();
                })
        })
        .join()
        .unwrap();
    }

    /// Sets up the fake CLI of `kind` (`"claude"`, `"antigravity"`, `"codex"`
    /// or `"local"`; codex/local use the state dir as `home`) for
    /// `profile` running `scenario`, and returns its `herd.toml` table.
    pub fn fake_profile_toml(&self, profile: &str, kind: &str, scenario: &str) -> String {
        use std::os::unix::fs::DirBuilderExt;
        let dir = self.cli_dir(profile);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        // herd refuses a never-checked profile (except `exec`); the fake
        // profiles stand for ones the user already ran `profile check` on.
        self.mark_checked(profile);
        std::fs::write(dir.join("scenario"), scenario).unwrap();
        let q = |p: &Path| toml_edit::Value::from(p.to_str().unwrap()).to_string();
        match kind {
            "claude" => {
                let bin = self.root().join("fake-claude");
                if !bin.exists() {
                    write_executable(&bin, &fake_claude_script());
                }
                format!(
                    "[profiles.{profile}]\nkind = \"claude\"\nconfig_dir = {}\nbinary = {}\n",
                    q(&dir),
                    q(&bin)
                )
            }
            "antigravity" => {
                let bin = self.root().join(format!("fake-agy-{profile}"));
                write_executable(&bin, &fake_agy_script(&dir));
                format!(
                    "[profiles.{profile}]\nkind = \"antigravity\"\nbinary = {}\n",
                    q(&bin)
                )
            }
            "codex" | "local" => {
                let bin = self.root().join("fake-codex");
                if !bin.exists() {
                    write_executable(&bin, &fake_codex_script());
                }
                let local = if kind == "local" {
                    "endpoint = \"http://127.0.0.1:9/v1\"\nmodel = \"fake-model\"\n"
                } else {
                    ""
                };
                format!(
                    "[profiles.{profile}]\nkind = \"{kind}\"\nhome = {}\nbinary = {}\n{local}",
                    q(&dir),
                    q(&bin)
                )
            }
            k => panic!("no fake CLI for kind {k}"),
        }
    }

    /// A repo with one profile of `kind` backed by the fake CLI running
    /// `scenario`. `extra_toml` is appended after the profile table, so bare
    /// keys (e.g. `auto_approve = [...]`) land in the profile and later
    /// tables (e.g. `[project]`) work as usual.
    pub fn with_fake_cli(profile: &str, kind: &str, scenario: &str, extra_toml: &str) -> Self {
        let env = Self::new();
        let toml = format!(
            "{}{extra_toml}\n",
            env.fake_profile_toml(profile, kind, scenario)
        );
        std::fs::write(&env.paths.config, toml).unwrap();
        env
    }

    /// [`TestEnv::with_fake_cli`] with kind `claude`.
    pub fn with_fake_claude(profile: &str, scenario: &str, extra_toml: &str) -> Self {
        Self::with_fake_cli(profile, "claude", scenario, extra_toml)
    }

    /// Like [`TestEnv::with_fake_cli`] for several profiles `(id, kind,
    /// scenario)`, plus raw `extra_toml` appended (after the profile tables,
    /// so use it for more tables only).
    pub fn with_fake_clis(profiles: &[(&str, &str, &str)], extra_toml: &str) -> Self {
        let env = Self::new();
        let mut toml = String::new();
        for (profile, kind, scenario) in profiles {
            toml.push_str(&env.fake_profile_toml(profile, kind, scenario));
            toml.push('\n');
        }
        toml.push_str(extra_toml);
        std::fs::write(&env.paths.config, toml).unwrap();
        env
    }

    /// [`TestEnv::with_fake_clis`] with kind `claude` for every profile.
    pub fn with_fake_claudes(profiles: &[(&str, &str)], extra_toml: &str) -> Self {
        let all: Vec<_> = profiles.iter().map(|(p, s)| (*p, "claude", *s)).collect();
        Self::with_fake_clis(&all, extra_toml)
    }

    /// Lines the fake CLI of `profile` read from its stdin, parsed as JSON.
    pub fn received(&self, profile: &str) -> Vec<serde_json::Value> {
        self.claude_received(profile)
    }

    /// Lines the fake claude read from its stdin, parsed as JSON.
    pub fn claude_received(&self, profile: &str) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(self.claude_dir(profile).join("received.jsonl"))
            .unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Polls until the run has exactly `n` requests; panics after 20 s.
    pub async fn wait_requests(&self, run: &RunId, n: usize) -> Vec<herd_store::RequestRecord> {
        let store = self.store().await;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let reqs: Vec<_> = store
                .list_requests(None, 0)
                .await
                .unwrap()
                .into_iter()
                .filter(|r| &r.run == run)
                .collect();
            if reqs.len() == n {
                return reqs;
            }
            if Instant::now() > deadline {
                panic!(
                    "timed out waiting for {n} request(s) of {run}; have {reqs:?}\nsupervisor.log:\n{}",
                    self.supervisor_log(run)
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Runs git in the main repo (test identity) and returns trimmed stdout.
    pub fn git_stdout(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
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
        String::from_utf8_lossy(&out.stdout).trim().to_string()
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

/// The Landlock ABI, or `None` (test skipped) when this kernel has no
/// Landlock (e.g. Docker Desktop's linuxkit kernel). With
/// `HERD_REQUIRE_LANDLOCK` set a missing Landlock is a failure instead.
#[cfg(target_os = "linux")]
pub fn landlock() -> Option<u32> {
    match herd_cli::sandbox::availability() {
        Ok(abi) => Some(abi),
        Err(e) => {
            assert!(
                e.starts_with("Landlock is not available in this kernel: "),
                "{e}"
            );
            assert!(
                std::env::var_os("HERD_REQUIRE_LANDLOCK").is_none(),
                "HERD_REQUIRE_LANDLOCK is set, but {e}"
            );
            eprintln!("skipped: {e}");
            None
        }
    }
}
