//! Detached per-run supervisor (`herd __supervise <run-id>`).
//!
//! One supervisor process per run: it creates the run's worktree, owns the
//! agent's process group, records its output to `transcript.jsonl`, writes a
//! heartbeat every 5 s and, once the agent is gone, stores `diff.patch` and the
//! final run state.
//!
//! Outcome rules:
//! - Any failure before the agent is running (config, unknown profile,
//!   unsupported kind, worktree, spawn) → `Failed(Unknown)`, reason logged in
//!   `supervisor.log`.
//! - Agent killed by a signal → `Failed(TaskFailed)` with `exit_code = None`
//!   (the signal is only logged, not encoded into the exit code).
//! - A failing `worktree_diff` is logged and leaves no `diff.patch`; it does not
//!   change the run's final state (the agent's own outcome is kept).
//! - `abort_requested` already set when the agent is about to be spawned →
//!   `Aborted` without spawning it.
//! - Once the agent's pipes are closed (or the drain grace ran out) its whole
//!   process group is SIGKILLed before the diff is taken, so a detached
//!   grandchild cannot keep changing the worktree after `diff.patch` exists.

use std::collections::HashMap;
use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use herd_core::config::{HerdConfig, ProfileKind};
use herd_core::env::agent_env;
use herd_core::ids::RunId;
use herd_core::state::{FailureKind, RunState};
use herd_git::Worktree;
use herd_store::{RunRecord, Store};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};

use crate::paths::HerdPaths;
use crate::profile::kind_str;

const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// After the agent exits, how long to wait for its output pipes to close
/// before killing whatever is left of its process group (e.g. a background
/// grandchild still holding stdout).
const DRAIN_GRACE: Duration = Duration::from_secs(10);
/// Test-only override of [`DRAIN_GRACE`] in milliseconds; read only by `supervise`.
const DRAIN_GRACE_ENV: &str = "HERD_TEST_DRAIN_GRACE_MS";

const SUPERVISOR_LOG: &str = "supervisor.log";
const TRANSCRIPT: &str = "transcript.jsonl";
const DIFF: &str = "diff.patch";
/// Written next to `supervisor.log` when the diff could not be computed or stored.
pub const DIFF_ERROR: &str = "diff.error";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn run_dir(paths: &HerdPaths, run: &RunId) -> PathBuf {
    paths.runs.join(run.as_str())
}

/// Starts `herd __supervise <run>` (via `current_exe()`) detached; returns its PID.
pub fn spawn_supervisor(paths: &HerdPaths, run: &RunId) -> Result<u32> {
    let exe = std::env::current_exe().context("cannot locate the herd executable")?;
    spawn_supervisor_with_exe(&exe, paths, run)
}

/// Starts `<exe> __supervise <run>` in its own session (`setsid`), with stdin
/// from `/dev/null` and stdout+stderr appended to `runs/<run>/supervisor.log`.
/// Does not wait for it.
pub fn spawn_supervisor_with_exe(exe: &Path, paths: &HerdPaths, run: &RunId) -> Result<u32> {
    let dir = run_dir(paths, run);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let log_path = dir.join(SUPERVISOR_LOG);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__supervise")
        .arg(run.as_str())
        .current_dir(&paths.repo)
        .env("HERD_HOME", &paths.herd_home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe; nothing else runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("cannot start supervisor {}", exe.display()))?;
    let pid = child.id();
    // Reap the supervisor when it exits so a long-lived caller keeps no zombie.
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    Ok(pid)
}

/// Appends timestamped lines to `supervisor.log`; never fails the caller.
struct SupLog(PathBuf);

impl SupLog {
    fn line(&self, msg: impl Display) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.0) {
            let _ = writeln!(f, "[{}] {msg}", now_ms());
        }
    }
}

/// Body of `herd __supervise <run>`.
pub async fn supervise(paths: &HerdPaths, run: &RunId) -> Result<()> {
    let dir = run_dir(paths, run);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let log = SupLog(dir.join(SUPERVISOR_LOG));
    let store = Store::open(&paths.db)
        .await
        .with_context(|| format!("cannot open {}", paths.db.display()))?;
    let rec = store
        .get_run(run)
        .await?
        .ok_or_else(|| anyhow!("no such run: {run}"))?;
    if rec.state != RunState::Starting {
        bail!("run {run} is {:?}, expected Starting", rec.state);
    }
    let my_pid = std::process::id() as i32;
    log.line(format_args!("supervisor {my_pid} started for run {run}"));
    let drain_grace = std::env::var(DRAIN_GRACE_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(DRAIN_GRACE, Duration::from_millis);

    let started = async {
        store
            .set_supervisor(run, my_pid, crate::boot::current_boot_id())
            .await?;
        start_agent(paths, &store, &rec, &dir).await
    };
    let started = match started.await {
        Ok(Some(s)) => s,
        Ok(None) => {
            log.line("abort requested before the agent started; not starting it");
            store
                .set_run_state(run, &RunState::Aborted)
                .await
                .with_context(|| format!("cannot mark run {run} as Aborted"))?;
            return Ok(());
        }
        Err(e) => {
            log.line(format_args!("run failed before the agent started: {e:#}"));
            if let Err(e2) = store
                .set_run_state(run, &RunState::Failed(FailureKind::Unknown))
                .await
            {
                log.line(format_args!("cannot mark run failed: {e2}"));
            }
            return Err(e);
        }
    };
    log.line(format_args!(
        "agent started (pid {}) in {}",
        started.pgid,
        started.worktree.path.display()
    ));
    monitor(&store, run, started, &dir, &log, drain_grace).await
}

struct Started {
    child: Child,
    pgid: i32,
    worktree: Worktree,
    transcript: File,
}

fn kill_group(pgid: i32) {
    // SAFETY: plain syscall; pgid is the agent's own process group.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

async fn start_agent(
    paths: &HerdPaths,
    store: &Store,
    rec: &RunRecord,
    dir: &Path,
) -> Result<Option<Started>> {
    let cfg = HerdConfig::load(&paths.config)
        .with_context(|| format!("cannot load {}", paths.config.display()))?;
    let id = &rec.profile;
    let profile = cfg
        .profiles
        .get(id.as_str())
        .ok_or_else(|| anyhow!("profile \"{id}\" is not defined in herd.toml"))?;
    if profile.kind != ProfileKind::Exec {
        bail!(
            "profile \"{id}\": kind \"{}\" adapter not implemented until M1/M3",
            kind_str(profile.kind)
        );
    }
    let (program, args) = profile
        .command
        .split_first()
        .ok_or_else(|| anyhow!("profile \"{id}\" has an empty command"))?;
    let task = store
        .get_task(&rec.task)
        .await?
        .ok_or_else(|| anyhow!("no such task: {}", rec.task))?;

    let worktree = herd_git::create_worktree(
        &paths.repo,
        &cfg.project.worktree_root,
        &rec.task,
        id,
        &cfg.project.main_branch,
    )
    .context("cannot create worktree")?;
    store
        .set_worktree(
            &rec.id,
            &worktree.path,
            &worktree.branch,
            &worktree.base_commit,
        )
        .await?;

    let base: HashMap<String, String> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let env = agent_env(
        &base,
        &[
            ("HERD_RUN_ID".into(), rec.id.to_string()),
            ("HERD_PROMPT".into(), task.prompt),
        ],
    );
    let current = store
        .get_run(&rec.id)
        .await?
        .ok_or_else(|| anyhow!("no such run: {}", rec.id))?;
    if current.abort_requested {
        return Ok(None);
    }
    // Opened before spawning: once the agent runs, nothing may fail early.
    let transcript_path = dir.join(TRANSCRIPT);
    let transcript = File::create(&transcript_path)
        .with_context(|| format!("cannot create {}", transcript_path.display()))?;

    let child = Command::new(program)
        .args(args)
        .current_dir(&worktree.path)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot start agent command {:?}", profile.command))?;
    let pgid = child
        .id()
        .ok_or_else(|| anyhow!("agent exited before its pid was known"))? as i32;

    let recorded = async {
        store
            .set_processes(
                &rec.id,
                std::process::id() as i32,
                Some(pgid),
                crate::boot::current_boot_id(),
            )
            .await?;
        store.set_run_state(&rec.id, &RunState::Running).await
    };
    if let Err(e) = recorded.await {
        kill_group(pgid);
        return Err(anyhow::Error::new(e).context("cannot record the running agent"));
    }
    Ok(Some(Started {
        child,
        pgid,
        worktree,
        transcript,
    }))
}

#[derive(Serialize)]
struct TranscriptLine<'a> {
    t_ms: i64,
    stream: &'static str,
    line: &'a str,
}

/// Copies one output stream into the transcript, one JSON object per `\n`-line
/// (a final unterminated line is kept). Each record is written with a single
/// `write_all` under the shared lock, so records never interleave.
async fn pump<R: AsyncRead + Unpin>(
    reader: R,
    stream: &'static str,
    out: Arc<Mutex<File>>,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf).await? == 0 {
            return Ok(());
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        let text = String::from_utf8_lossy(&buf);
        let mut rec = serde_json::to_vec(&TranscriptLine {
            t_ms: now_ms(),
            stream,
            line: &text,
        })?;
        rec.push(b'\n');
        out.lock()
            .map_err(|_| io::Error::other("transcript lock poisoned"))?
            .write_all(&rec)?;
    }
}

async fn monitor(
    store: &Store,
    run: &RunId,
    started: Started,
    dir: &Path,
    log: &SupLog,
    drain_grace: Duration,
) -> Result<()> {
    let Started {
        mut child,
        pgid,
        worktree,
        transcript,
    } = started;
    let transcript = Arc::new(Mutex::new(transcript));
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let out_task = tokio::spawn(pump(stdout, "stdout", transcript.clone()));
    let err_task = tokio::spawn(pump(stderr, "stderr", transcript));
    let readers = async {
        for (name, task) in [("stdout", out_task), ("stderr", err_task)] {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log.line(format_args!("reading agent {name} failed: {e}")),
                Err(e) => log.line(format_args!("agent {name} reader crashed: {e}")),
            }
        }
    };
    tokio::pin!(readers);

    // Heartbeat while the agent runs or its output is still draining.
    let mut tick = tokio::time::interval(HEARTBEAT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut status: Option<io::Result<ExitStatus>> = None;
    let mut drain_deadline = None;
    let mut readers_done = false;
    let mut killed_leftovers = false;
    while status.is_none() || !readers_done {
        tokio::select! {
            s = child.wait(), if status.is_none() => {
                status = Some(s);
                drain_deadline = Some(tokio::time::Instant::now() + drain_grace);
            }
            () = &mut readers, if !readers_done => readers_done = true,
            () = tokio::time::sleep_until(drain_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if drain_deadline.is_some() && !readers_done && !killed_leftovers =>
            {
                log.line("agent exited but its output is still open; killing its process group");
                kill_group(pgid);
                killed_leftovers = true;
            }
            _ = tick.tick() => {
                if let Err(e) = store.heartbeat(run, now_ms()).await {
                    log.line(format_args!("heartbeat failed: {e}"));
                }
            }
        }
    }
    // Stdio-detached leftovers (e.g. `nohup x >/dev/null &`) must not touch the
    // worktree after the diff is taken. ESRCH (group already gone) is ignored.
    kill_group(pgid);

    let status = status.expect("loop ends only after the agent exited");
    let exit_code = status.as_ref().ok().and_then(|s| s.code());
    match &status {
        Ok(s) => match s.signal() {
            Some(sig) => log.line(format_args!("agent killed by signal {sig}")),
            None => log.line(format_args!("agent exited with code {exit_code:?}")),
        },
        Err(e) => log.line(format_args!("waiting for the agent failed: {e}")),
    }
    if let Err(e) = store.set_exit_code(run, exit_code).await {
        log.line(format_args!("cannot record exit code: {e}"));
    }

    let diff_path = dir.join(DIFF);
    let wt_path = worktree.path.clone();
    let base = worktree.base_commit.clone();
    let diff_error =
        match tokio::task::spawn_blocking(move || herd_git::worktree_diff(&wt_path, &base)).await {
            Ok(Ok(bytes)) => std::fs::write(&diff_path, bytes)
                .err()
                .map(|e| format!("cannot write {}: {e}", diff_path.display())),
            Ok(Err(e)) => Some(format!("cannot compute diff: {e}")),
            Err(e) => Some(format!("diff task crashed: {e}")),
        };
    if let Some(msg) = diff_error {
        log.line(&msg);
        let one_line = msg.replace(['\n', '\r'], " ");
        if let Err(e) = std::fs::write(dir.join(DIFF_ERROR), format!("{one_line}\n")) {
            log.line(format_args!("cannot write {DIFF_ERROR}: {e}"));
        }
    }

    let abort_requested = match store.get_run(run).await {
        Ok(Some(r)) => r.abort_requested,
        Ok(None) => false,
        Err(e) => {
            log.line(format_args!("cannot re-read run: {e}"));
            false
        }
    };
    let next = match &status {
        _ if abort_requested => RunState::Aborted,
        Ok(s) if s.success() => RunState::Done {
            verify_passed: None,
        },
        Ok(_) => RunState::Failed(FailureKind::TaskFailed),
        Err(_) => RunState::Failed(FailureKind::Unknown),
    };
    log.line(format_args!("run finished: {next:?}"));
    store
        .set_run_state(run, &next)
        .await
        .with_context(|| format!("cannot mark run {run} as {next:?}"))?;
    Ok(())
}
