//! Detached per-run supervisor (`herd __supervise <run-id>`).
//!
//! One supervisor process per run: it creates the run's worktree, owns the
//! agent's process group, records its output to `transcript.jsonl`, writes a
//! heartbeat every 5 s and, once the agent is gone, stores `diff.patch` and the
//! final run state.
//!
//! Outcome rules:
//! - Any failure before the agent is running (config, unknown profile,
//!   worktree, spawn) → `Failed(Unknown)`, reason logged in
//!   `supervisor.log`. A sandboxed profile (`sandbox = true`) whose sandbox
//!   cannot be prepared → `Failed(SandboxUnavailable)` plus a `herd`
//!   transcript line `cannot sandbox the agent: {reason}`; the profile
//!   status is left alone.
//! - Agent killed by a signal → `Failed(TaskFailed)` with `exit_code = None`
//!   (the signal is only logged, not encoded into the exit code).
//! - A failing `worktree_diff` is logged and leaves no `diff.patch`; it does not
//!   change the run's final state (the agent's own outcome is kept).
//! - `abort_requested` already set when the agent is about to be spawned →
//!   `Aborted` without spawning it.
//! - Once the agent's pipes are closed (or the drain grace ran out) its whole
//!   process group is SIGKILLed before the diff is taken, so a detached
//!   grandchild cannot keep changing the worktree after `diff.patch` exists.
//! - Planner tasks (`TaskKind::Planner`) get no commit, diff or verify: on
//!   every path to the end the plan file is written (the planner's
//!   `HERD_PLAN.toml`, or a skeleton with the reason), the plan moves to
//!   `Draft`, and the planner's worktree and branch are removed, all before
//!   the final run state (success → `Done { verify_passed: None }`).
//! - A resumed run (`resumes > 0`, restarted by `Store::resume_run`) reuses
//!   its recorded worktree as is (gone → `Failed(Unknown)`), appends to its
//!   transcript after a `herd` line `resumed (session …, resume n)`, and
//!   continues its CLI session with [`crate::resume::RESUME_PROMPT`]; the rest
//!   (heartbeat, end-of-run commit, diff, verify) is unchanged.

use std::collections::HashMap;
use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use herd_adapters::session::Outcome;
use herd_approvals::Policy;
use herd_core::config::{HerdConfig, ProfileKind, VerifyConfig};
use herd_core::env::agent_env;
use herd_core::ids::{PlanId, RunId};
use herd_core::state::{FailureKind, RunState, TaskKind};
use herd_git::Worktree;
use herd_store::{RunRecord, Store, TaskRecord};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::agent_run::{self, AgentDriver, Verdict};
use crate::paths::HerdPaths;
use crate::profile::kind_str;

const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// After the agent exits, how long to wait for its output pipes to close
/// before killing whatever is left of its process group (e.g. a background
/// grandchild still holding stdout).
const DRAIN_GRACE: Duration = Duration::from_secs(10);
/// Test-only override of [`DRAIN_GRACE`] in milliseconds; read only by `supervise`.
const DRAIN_GRACE_ENV: &str = "HERD_TEST_DRAIN_GRACE_MS";

/// After the agent driver should have seen the end of stdout, how long to
/// wait for it before aborting it.
const DRIVER_GRACE: Duration = Duration::from_secs(5);
/// How often an abort request is looked for while verify runs.
const ABORT_POLL: Duration = Duration::from_secs(1);
/// How much of the agent's stderr is kept for `supervisor.log` (driven agents).
const STDERR_TAIL: usize = 8 * 1024;

const SUPERVISOR_LOG: &str = "supervisor.log";
const TRANSCRIPT: &str = "transcript.jsonl";
const DIFF: &str = "diff.patch";
/// Written next to `supervisor.log` when the diff could not be computed or stored.
pub const DIFF_ERROR: &str = "diff.error";
/// Verify report of a run, next to `transcript.jsonl`.
pub const VERIFY_JSON: &str = "verify.json";

pub(crate) fn now_ms() -> i64 {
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
#[derive(Clone)]
pub(crate) struct SupLog(PathBuf);

impl SupLog {
    pub(crate) fn line(&self, msg: impl Display) {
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
    // A planner's plan; `None` for work tasks (or an unreadable task, which
    // fails the run before the agent starts anyway).
    let planner = match store.get_task(&rec.task).await {
        Ok(Some(t)) if t.kind == TaskKind::Planner => t.plan,
        _ => None,
    };
    let result = run_to_end(paths, &store, &rec, &dir, &log, planner.as_ref()).await;
    // The run's final state is written: its slot is free for the queue.
    dispatch_on_exit(paths, &store, &log).await;
    result
}

/// Starts queued tasks; failures only go to `supervisor.log`.
async fn dispatch_on_exit(paths: &HerdPaths, store: &Store, log: &SupLog) {
    match crate::dispatch::dispatch(paths, store).await {
        Ok(runs) => {
            for r in runs {
                log.line(crate::dispatch::started_line(&r).trim_end());
            }
        }
        Err(e) => log.line(format_args!("dispatch failed: {e:#}")),
    }
}

/// Everything from registering the supervisor to writing the final run state.
async fn run_to_end(
    paths: &HerdPaths,
    store: &Store,
    rec: &RunRecord,
    dir: &Path,
    log: &SupLog,
    planner: Option<&PlanId>,
) -> Result<()> {
    let run = &rec.id;
    let my_pid = std::process::id() as i32;
    log.line(format_args!("supervisor {my_pid} started for run {run}"));
    let drain_grace = std::env::var(DRAIN_GRACE_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(DRAIN_GRACE, Duration::from_millis);

    if rec.resumes > 0 {
        log.line(format_args!(
            "resuming session {} (resume {})",
            rec.session_id.as_deref().unwrap_or("?"),
            rec.resumes
        ));
    }
    // Also rewrites the boot id a resumed run still carries from the lost one.
    let started = async {
        store
            .set_supervisor(run, my_pid, crate::boot::current_boot_id())
            .await?;
        start_agent(paths, store, rec, dir).await
    };
    let started = match started.await {
        Ok(Some(s)) => s,
        Ok(None) => {
            log.line("abort requested before the agent started; not starting it");
            if let Some(plan) = planner {
                let contents = planner_skeleton(&RunState::Aborted);
                crate::planner::finish_planner(paths, store, rec, plan, &contents, &|m: &str| {
                    log.line(m)
                })
                .await;
            }
            store
                .set_run_state(run, &RunState::Aborted)
                .await
                .with_context(|| format!("cannot mark run {run} as Aborted"))?;
            return Ok(());
        }
        Err(e) => {
            log.line(format_args!("run failed before the agent started: {e:#}"));
            let unavailable = e.downcast_ref::<crate::check::ProfileUnavailable>();
            let no_sandbox = e.downcast_ref::<crate::sandbox::Unavailable>();
            let kind = if unavailable.is_some() {
                FailureKind::ProfileUnavailable
            } else if no_sandbox.is_some() {
                FailureKind::SandboxUnavailable
            } else {
                FailureKind::Unknown
            };
            if let Some(u) = unavailable
                && let Err(e2) = crate::check::mark_unavailable(store, &rec.profile, &u.0).await
            {
                log.line(format_args!("cannot mark profile unavailable: {e2}"));
            }
            if let Some(plan) = planner {
                let contents = match (unavailable, no_sandbox) {
                    (Some(u), _) => herd_core::plan::skeleton(&format!(
                        "planner run failed: profile unavailable ({})",
                        u.0
                    )),
                    (None, Some(s)) => herd_core::plan::skeleton(&format!(
                        "planner run failed: cannot sandbox the agent ({})",
                        s.0
                    )),
                    (None, None) => planner_skeleton(&RunState::Failed(kind.clone())),
                };
                crate::planner::finish_planner(paths, store, rec, plan, &contents, &|m: &str| {
                    log.line(m)
                })
                .await;
            }
            if let Err(e2) = store.set_run_state(run, &RunState::Failed(kind)).await {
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
    let planner = planner.map(|plan| (paths, rec, plan));
    monitor(store, run, started, dir, log, drain_grace, planner).await
}

fn planner_skeleton(state: &RunState) -> String {
    crate::planner::failed_planner_skeleton(state)
}

struct Started {
    child: Child,
    pgid: i32,
    worktree: Worktree,
    transcript: Transcript,
    /// `herd: <title> (<task>, <profile>)`, for herd's end-of-run commit.
    commit_message: String,
    verify: VerifyConfig,
    /// `Some` for driven (non-`exec`) profiles: the protocol to drive over
    /// stdin/stdout.
    driver: Option<AgentDriver>,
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
    // Before anything is created: a missing or incompatible CLI fails the run
    // cleanly (no worktree) and marks the profile unavailable.
    let static_check = {
        let (id, profile) = (id.clone(), profile.clone());
        tokio::task::spawn_blocking(move || crate::check::check_profile(&id, &profile)).await?
    };
    if let Some(reason) = crate::check::unavailable_reason(&static_check) {
        return Err(crate::check::ProfileUnavailable(reason).into());
    }
    let exec_argv = match profile.kind {
        ProfileKind::Exec => Some(
            profile
                .command
                .split_first()
                .ok_or_else(|| anyhow!("profile \"{id}\" has an empty command"))?,
        ),
        _ => None,
    };
    let driven_env = match profile.kind {
        ProfileKind::Exec => None,
        _ => Some(agent_run::profile_env(id, profile)?),
    };
    let task = store
        .get_task(&rec.task)
        .await?
        .ok_or_else(|| anyhow!("no such task: {}", rec.task))?;
    // A resumed run continues its CLI session in the worktree it already has.
    let resume = match (rec.resumes, &rec.session_id) {
        (0, _) => None,
        (_, Some(session)) => Some(session.clone()),
        (_, None) => bail!("run {} has no session to resume", rec.id),
    };
    // A reassigned run carries its own prompt (the task's plus the context).
    let prompt = if resume.is_some() {
        crate::resume::RESUME_PROMPT.to_string()
    } else {
        rec.prompt.clone().unwrap_or_else(|| task.prompt.clone())
    };

    let worktree = match &resume {
        // Never recreated, reset or pre-committed: the lost run's uncommitted
        // changes stay for the agent and herd's end-of-run commit.
        Some(_) => existing_worktree(paths, rec)?,
        None => {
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
            worktree
        }
    };

    // agy: herd's own MCP server (`ask_user`) under a per-run name, with a
    // per-run token that only that server and the store ever see.
    let mcp = match profile.kind {
        ProfileKind::Antigravity => {
            let token = crate::mcp::new_token();
            store.set_mcp_token(&rec.id, &token).await?;
            let name = format!("herd-{}", crate::mcp::new_nonce());
            let exe = std::env::current_exe().context("cannot find the herd binary")?;
            let server =
                herd_adapters::acp::mcp_server(&name, &exe, rec.id.as_str(), &paths.repo, &token);
            Some((agent_run::McpSetup { server, name }, token))
        }
        _ => None,
    };
    // Never written to the transcript or supervisor.log.
    let secrets: Vec<String> = mcp.iter().map(|(_, t)| t.clone()).collect();
    let mcp = mcp.map(|(m, _)| m);

    let run_id = ("HERD_RUN_ID".to_string(), rec.id.to_string());
    let mut cmd = match (exec_argv, driven_env) {
        (Some((program, args)), _) => {
            let env = agent_env(
                &base_env(),
                &[run_id, ("HERD_PROMPT".into(), prompt.clone())],
            );
            let mut cmd = Command::new(program);
            cmd.args(args)
                .current_dir(&worktree.path)
                .env_clear()
                .envs(env)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);
            cmd
        }
        (None, Some(mut extra)) => {
            // The prompt goes over stdin, never through the environment.
            extra.insert(0, run_id);
            let env = agent_env(&base_env(), &extra);
            agent_run::command(profile, &worktree.path, env, resume.as_deref())
        }
        (None, None) => unreachable!("kind checked above"),
    };

    let current = store
        .get_run(&rec.id)
        .await?
        .ok_or_else(|| anyhow!("no such run: {}", rec.id))?;
    if current.abort_requested {
        return Ok(None);
    }
    // Opened before spawning: once the agent runs, nothing may fail early.
    // A resumed run appends to the lost run's transcript, never truncates it.
    let transcript_path = dir.join(TRANSCRIPT);
    let transcript = match &resume {
        Some(_) => OpenOptions::new()
            .create(true)
            .append(true)
            .open(&transcript_path),
        None => File::create(&transcript_path),
    }
    .with_context(|| format!("cannot open {}", transcript_path.display()))?;
    let transcript = Transcript::new(transcript, secrets).with_filter(match profile.kind {
        // `account/*` lines (either direction) are never recorded in full.
        ProfileKind::Codex | ProfileKind::Local => Some(herd_adapters::codex::redact_line),
        _ => None,
    });
    if let Some(session) = &resume {
        transcript
            .record(
                "herd",
                &format!("resumed (session {session}, resume {})", rec.resumes),
            )
            .with_context(|| format!("cannot write {}", transcript_path.display()))?;
    }

    // The worktree exists (created or reused) and, for agy, so do the DB's
    // `-wal`/`-shm` files: `store` holds a WAL connection. Never run a
    // sandboxed profile without its sandbox. The ruleset lives until this
    // function returns, past spawn().
    let sandbox = match crate::sandbox::prepare_for(profile, &worktree.path, paths) {
        Ok(s) => s,
        Err(reason) => {
            let e = crate::sandbox::Unavailable(herd_core::text::sanitise(&reason));
            if let Err(e2) = transcript.record("herd", &e.to_string()) {
                return Err(anyhow::Error::new(e)
                    .context(format!("cannot write {}: {e2}", transcript_path.display())));
            }
            return Err(e.into());
        }
    };
    if let Some(prepared) = &sandbox {
        crate::sandbox::apply(&mut cmd, prepared);
    }

    let mut child = cmd.spawn().with_context(|| match profile.kind {
        ProfileKind::Exec => format!("cannot start agent command {:?}", profile.command),
        _ => format!(
            "cannot start {} binary {:?}",
            kind_str(profile.kind),
            cmd.as_std().get_program()
        ),
    })?;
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
    let driver = match profile.kind {
        ProfileKind::Exec => None,
        kind => Some(AgentDriver {
            kind,
            stdin: child.stdin.take().expect("stdin is piped"),
            prompt,
            policy: Policy {
                worktree: worktree.path.clone(),
                auto_approve: profile.auto_approve.clone(),
            },
            approval_timeout: cfg.project.approval_timeout,
            mcp,
            model: profile.model.clone(),
            resume_session: resume,
            park: !profile.blocking_approval,
        }),
    };
    Ok(Some(Started {
        child,
        pgid,
        worktree,
        transcript,
        commit_message: format!("herd: {} ({}, {})", task.title, rec.task, id),
        verify: task_verify(&task, &cfg.verify),
        driver,
    }))
}

/// The worktree a lost run left behind, as recorded in the store; never
/// recreated. Missing record, directory or git registration →
/// `the worktree of {run} is gone`.
fn existing_worktree(paths: &HerdPaths, rec: &RunRecord) -> Result<Worktree> {
    let gone = format!("the worktree of {} is gone", rec.id);
    let (Some(path), Some(branch), Some(base_commit)) =
        (&rec.worktree, &rec.branch, &rec.base_commit)
    else {
        bail!(gone);
    };
    let tree = herd_git::run_tree(&paths.repo, path, branch).context(gone)?;
    Ok(Worktree {
        path: tree.path,
        branch: tree.branch,
        base_commit: base_commit.clone(),
        git_dir: tree.git_dir,
    })
}

/// `[verify].commands` in order, then the task's own commands not already
/// present verbatim. A task can only add to the project gate, never replace
/// it (`None` and `Some(vec![])` both mean just `[verify].commands`).
pub(crate) fn task_verify(task: &TaskRecord, cfg: &VerifyConfig) -> VerifyConfig {
    VerifyConfig {
        commands: {
            let mut commands = cfg.commands.clone();
            for c in task.verify.iter().flatten() {
                if !commands.contains(c) {
                    commands.push(c.clone());
                }
            }
            commands
        },
        timeout: cfg.timeout,
    }
}

pub(crate) fn base_env() -> HashMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

#[derive(Serialize)]
struct TranscriptLine<'a> {
    t_ms: i64,
    stream: &'a str,
    line: &'a str,
}

/// `transcript.jsonl`, shared by the output pumps, the agent driver and the
/// broker. Each record is written with a single `write_all` under the lock,
/// so records never interleave. Every `secrets` value (the run's MCP token)
/// is replaced with `<redacted>` in whatever is recorded.
#[derive(Clone)]
pub(crate) struct Transcript {
    file: Arc<Mutex<File>>,
    secrets: Arc<Vec<String>>,
    /// Applied to every recorded line before the secrets are scrubbed.
    filter: Option<fn(&str) -> String>,
}

impl Transcript {
    pub(crate) fn new(file: File, secrets: Vec<String>) -> Self {
        Transcript {
            file: Arc::new(Mutex::new(file)),
            secrets: Arc::new(secrets.into_iter().filter(|s| !s.is_empty()).collect()),
            filter: None,
        }
    }

    /// Every recorded line (any stream) goes through `filter` first.
    pub(crate) fn with_filter(mut self, filter: Option<fn(&str) -> String>) -> Self {
        self.filter = filter;
        self
    }

    /// `text` with every secret replaced by `<redacted>`.
    pub(crate) fn scrub(&self, text: &str) -> String {
        self.secrets
            .iter()
            .fold(text.to_string(), |t, s| t.replace(s.as_str(), "<redacted>"))
    }

    pub(crate) fn record(&self, stream: &str, line: &str) -> io::Result<()> {
        let line = match self.filter {
            Some(f) => self.scrub(&f(line)),
            None => self.scrub(line),
        };
        let mut rec = serde_json::to_vec(&TranscriptLine {
            t_ms: now_ms(),
            stream,
            line: &line,
        })?;
        rec.push(b'\n');
        self.file
            .lock()
            .map_err(|_| io::Error::other("transcript lock poisoned"))?
            .write_all(&rec)
    }
}

/// Copies one output stream into the transcript, one JSON object per `\n`-line
/// (a final unterminated line is kept), and forwards each line to `forward`
/// while its receiver is alive. Returns the last [`STDERR_TAIL`] bytes read.
async fn pump<R: AsyncRead + Unpin>(
    reader: R,
    stream: &'static str,
    out: Transcript,
    mut forward: Option<mpsc::Sender<String>>,
) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut tail: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf).await? == 0 {
            return Ok(tail);
        }
        tail.extend_from_slice(&buf);
        if tail.len() > STDERR_TAIL {
            tail.drain(..tail.len() - STDERR_TAIL);
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        let text = String::from_utf8_lossy(&buf);
        out.record(stream, &text)?;
        if let Some(tx) = &forward
            && tx.send(text.into_owned()).await.is_err()
        {
            // The driver is done; keep recording.
            forward = None;
        }
    }
}

/// Waits for `fut` while writing the run's heartbeat every 5 s.
async fn heartbeat_while<F: Future>(store: &Store, run: &RunId, log: &SupLog, fut: F) -> F::Output {
    tokio::pin!(fut);
    let mut tick = tokio::time::interval(HEARTBEAT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            out = &mut fut => return out,
            _ = tick.tick() => {
                if let Err(e) = store.heartbeat(run, now_ms()).await {
                    log.line(format_args!("heartbeat failed: {e}"));
                }
            }
        }
    }
}

/// Resolves when the agent driver finishes; never for exec runs.
async fn join_driver(h: &mut Option<JoinHandle<Outcome>>) -> Outcome {
    match h {
        Some(h) => h.await.unwrap_or(Outcome::EndOfOutput),
        None => std::future::pending().await,
    }
}

async fn abort_requested(store: &Store, run: &RunId, log: &SupLog) -> bool {
    match store.get_run(run).await {
        Ok(Some(r)) => r.abort_requested,
        Ok(None) => false,
        Err(e) => {
            log.line(format_args!("cannot re-read run: {e}"));
            false
        }
    }
}

async fn monitor(
    store: &Store,
    run: &RunId,
    started: Started,
    dir: &Path,
    log: &SupLog,
    drain_grace: Duration,
    planner: Option<(&HerdPaths, &RunRecord, &PlanId)>,
) -> Result<()> {
    let Started {
        mut child,
        pgid,
        worktree,
        transcript,
        commit_message,
        verify,
        driver,
    } = started;
    let driven = driver.is_some();
    let server = driver.as_ref().is_some_and(|d| d.kind.is_server());
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let mut note_poller = None;
    let (mut driver, forward) = match driver {
        Some(c) => {
            let (tx, rx) = mpsc::channel(256);
            let (note_tx, note_rx) = mpsc::channel(16);
            let h = agent_run::spawn_drive(store, run, c, rx, note_rx, &transcript);
            note_poller = Some(agent_run::spawn_note_poller(
                store.clone(),
                run.clone(),
                note_tx,
                log.clone(),
            ));
            (Some(h), Some(tx))
        }
        None => (None, None),
    };
    let out_task = tokio::spawn(pump(stdout, "stdout", transcript.clone(), forward));
    let err_task = tokio::spawn(pump(stderr, "stderr", transcript.clone(), None));
    // Resolves to the stderr tail once both streams are drained.
    let readers = async {
        let mut stderr_tail = Vec::new();
        for (name, task) in [("stdout", out_task), ("stderr", err_task)] {
            match task.await {
                Ok(Ok(tail)) if name == "stderr" => stderr_tail = tail,
                Ok(Ok(_)) => {}
                Ok(Err(e)) => log.line(format_args!("reading agent {name} failed: {e}")),
                Err(e) => log.line(format_args!("agent {name} reader crashed: {e}")),
            }
        }
        stderr_tail
    };
    tokio::pin!(readers);

    // Heartbeat while the agent runs or its output is still draining.
    let mut tick = tokio::time::interval(HEARTBEAT_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut status: Option<io::Result<ExitStatus>> = None;
    let mut drain_deadline = None;
    let mut readers_done = false;
    let mut stderr_tail = Vec::new();
    let mut killed_leftovers = false;
    let mut outcome: Option<Outcome> = None;
    let mut result_deadline = None;
    let mut killed_after_result = false;
    while status.is_none() || !readers_done {
        tokio::select! {
            s = child.wait(), if status.is_none() => {
                status = Some(s);
                drain_deadline = Some(tokio::time::Instant::now() + drain_grace);
            }
            tail = &mut readers, if !readers_done => {
                readers_done = true;
                stderr_tail = tail;
            }
            () = tokio::time::sleep_until(drain_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if drain_deadline.is_some() && !readers_done && !killed_leftovers =>
            {
                log.line("agent exited but its output is still open; killing its process group");
                kill_group(pgid);
                killed_leftovers = true;
            }
            o = join_driver(&mut driver), if driver.is_some() && outcome.is_none() => {
                // drive has closed stdin; the agent should now exit on its own.
                if !matches!(o, Outcome::EndOfOutput) && status.is_none() {
                    result_deadline = Some(tokio::time::Instant::now() + drain_grace);
                }
                outcome = Some(o);
            }
            () = tokio::time::sleep_until(result_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if result_deadline.is_some() && status.is_none() && !killed_after_result =>
            {
                log.line("agent did not exit after its result; killing its process group");
                kill_group(pgid);
                killed_after_result = true;
            }
            _ = tick.tick() => {
                if let Err(e) = store.heartbeat(run, now_ms()).await {
                    log.line(format_args!("heartbeat failed: {e}"));
                }
            }
        }
    }
    if let Some(p) = note_poller.take() {
        p.abort();
    }
    // Stdio-detached leftovers (e.g. `nohup x >/dev/null &`) must not touch the
    // worktree after the diff is taken. ESRCH (group already gone) is ignored.
    kill_group(pgid);
    // The group is dead: forget its pgid so `abort`/reap never signal it once
    // the number may be reused (verify can run for a long time). Abort during
    // verify goes through `abort_requested`.
    if let Err(e) = store
        .set_processes(
            run,
            std::process::id() as i32,
            None,
            crate::boot::current_boot_id(),
        )
        .await
    {
        log.line(format_args!("cannot clear the agent pgid: {e}"));
    }
    // stdout is closed, so drive sees the end of its input and returns after
    // handling every line (a final `result` included). Bounded anyway: a
    // response write blocked on a full pipe ends once the group is dead.
    if outcome.is_none()
        && let Some(mut h) = driver.take()
    {
        let o = match tokio::time::timeout(DRIVER_GRACE, &mut h).await {
            Ok(r) => r.unwrap_or(Outcome::EndOfOutput),
            Err(_) => {
                log.line("agent driver did not finish; aborting it");
                h.abort();
                Outcome::EndOfOutput
            }
        };
        outcome = Some(o);
    }
    // In-flight broker waits were dropped with the driver: nothing may stay
    // pending, and a Waiting run goes back to Running before it ends.
    expire_requests(store, run, log).await;
    if let Err(e) = store.sync_waiting(run).await {
        log.line(format_args!("cannot leave Waiting: {e}"));
    }
    if let Some(Outcome::ProtocolError(msg)) = &outcome {
        log.line(format_args!(
            "agent protocol error: {}",
            transcript.scrub(msg)
        ));
    }
    if driven && !stderr_tail.is_empty() {
        log.line(format_args!(
            "agent stderr (last {} bytes):\n{}",
            stderr_tail.len(),
            transcript.scrub(String::from_utf8_lossy(&stderr_tail).trim_end())
        ));
    }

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

    let verdict = match (&outcome, &status) {
        (Some(o), _) => agent_run::verdict(o, exit_code, server),
        (None, Ok(s)) if s.success() => Verdict::Verify,
        (None, Ok(_)) => Verdict::Failed(FailureKind::TaskFailed),
        (None, Err(_)) => Verdict::Failed(FailureKind::Unknown),
    };

    if let Some((paths, rec, plan)) = planner {
        let next = if abort_requested(store, run, log).await {
            RunState::Aborted
        } else {
            match verdict {
                Verdict::Verify => RunState::Done {
                    verify_passed: None,
                },
                Verdict::Failed(kind) => {
                    if let Some(o) = &outcome {
                        agent_run::mark_profile(store, &rec.profile, &kind, o, log).await;
                    }
                    RunState::Failed(kind)
                }
            }
        };
        let contents = match next {
            RunState::Done { .. } => {
                crate::planner::collect_plan(&worktree.path).unwrap_or_else(|why| {
                    log.line(format_args!("no usable plan: {why}"));
                    herd_core::plan::skeleton(&why)
                })
            }
            _ => planner_skeleton(&next),
        };
        // Not under `heartbeat_while`: a heartbeat write while this future
        // is suspended inside its own write transaction would wait on it.
        crate::planner::finish_planner(paths, store, rec, plan, &contents, &|m: &str| log.line(m))
            .await;
        log.line(format_args!("planner run finished: {next:?}"));
        let result = store
            .set_run_state(run, &next)
            .await
            .with_context(|| format!("cannot mark run {run} as {next:?}"));
        expire_requests(store, run, log).await;
        return result;
    }

    // Commit and diff before verify, so files verify creates stay out of both.
    heartbeat_while(
        store,
        run,
        log,
        commit_and_diff(&worktree, &commit_message, dir, log),
    )
    .await;

    let next = if abort_requested(store, run, log).await {
        RunState::Aborted
    } else {
        match verdict {
            Verdict::Verify => {
                store
                    .set_run_state(run, &RunState::Verifying)
                    .await
                    .with_context(|| format!("cannot mark run {run} as Verifying"))?;
                verify_phase(store, run, &worktree, &verify, dir, log).await
            }
            Verdict::Failed(kind) => {
                if let Some(o) = &outcome
                    && let Ok(Some(rec)) = store.get_run(run).await
                {
                    agent_run::mark_profile(store, &rec.profile, &kind, o, log).await;
                }
                RunState::Failed(kind)
            }
        }
    };
    log.line(format_args!("run finished: {next:?}"));
    let result = store
        .set_run_state(run, &next)
        .await
        .with_context(|| format!("cannot mark run {run} as {next:?}"));
    expire_requests(store, run, log).await;
    result
}

async fn expire_requests(store: &Store, run: &RunId, log: &SupLog) {
    match store.expire_pending_for_run(run, now_ms()).await {
        Ok(0) => {}
        Ok(n) => log.line(format_args!("expired {n} pending request(s)")),
        Err(e) => log.line(format_args!("cannot expire pending requests: {e}")),
    }
}

/// herd's own commit of the agent's work (hooks disabled), then `diff.patch`.
/// A failing commit (e.g. no git identity) is only logged; a failing diff is
/// logged and leaves [`DIFF_ERROR`].
async fn commit_and_diff(worktree: &Worktree, message: &str, dir: &Path, log: &SupLog) {
    let tree = worktree.tree();
    let msg = message.to_string();
    match tokio::task::spawn_blocking(move || herd_git::commit_all(&tree, &msg)).await {
        Ok(Ok(true)) => log.line(format_args!("committed the agent's work: {message}")),
        Ok(Ok(false)) => log.line("nothing to commit"),
        Ok(Err(e)) => log.line(format_args!("cannot commit the agent's work: {e}")),
        Err(e) => log.line(format_args!("commit task crashed: {e}")),
    }

    let diff_path = dir.join(DIFF);
    let tree = worktree.tree();
    let base = worktree.base_commit.clone();
    let diff_error =
        match tokio::task::spawn_blocking(move || herd_git::worktree_diff(&tree, &base)).await {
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
}

/// Runs `[verify]` in the worktree (heartbeat continues) and writes
/// `verify.json`. An abort requested meanwhile stops the running command and
/// ends the run `Aborted`.
async fn verify_phase(
    store: &Store,
    run: &RunId,
    worktree: &Worktree,
    verify: &VerifyConfig,
    dir: &Path,
    log: &SupLog,
) -> RunState {
    let cancelled = Arc::new(AtomicBool::new(false));
    let watcher = tokio::spawn({
        let (store, run, cancelled) = (store.clone(), run.clone(), cancelled.clone());
        async move {
            loop {
                if let Ok(Some(r)) = store.get_run(&run).await
                    && r.abort_requested
                {
                    cancelled.store(true, Ordering::SeqCst);
                    return;
                }
                tokio::time::sleep(ABORT_POLL).await;
            }
        }
    });
    let env = agent_env(&base_env(), &[("HERD_RUN_ID".into(), run.to_string())]);
    let flag = cancelled.clone();
    let report = heartbeat_while(
        store,
        run,
        log,
        herd_verify::run_verify(
            &worktree.path,
            &verify.commands,
            verify.timeout,
            &env,
            dir,
            move || flag.load(Ordering::SeqCst),
        ),
    )
    .await;
    watcher.abort();
    if let Err(e) = herd_verify::write_report(&dir.join(VERIFY_JSON), &report) {
        log.line(format_args!("cannot write {VERIFY_JSON}: {e}"));
    }
    if cancelled.load(Ordering::SeqCst) || abort_requested(store, run, log).await {
        RunState::Aborted
    } else {
        RunState::Done {
            verify_passed: report.passed,
        }
    }
}
