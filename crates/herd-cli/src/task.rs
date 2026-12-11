//! `herd task add`, `herd status` and `herd logs`.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use herd_core::config::HerdConfig;
use herd_core::ids::{ProfileId, TaskId};
use herd_core::request::ProfileStatus;
use herd_core::state::{FailureKind, RunState, TaskState};
use herd_store::{RunRecord, Store};

use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;
use crate::supervisor::spawn_supervisor;

const FOLLOW_POLL: Duration = Duration::from_millis(200);

const NO_STATE: &str = "no herd state in this repo";

pub(crate) async fn open_store(paths: &HerdPaths) -> Result<Store> {
    paths.ensure_dirs()?;
    Store::open(&paths.db)
        .await
        .with_context(|| format!("cannot open {}", paths.db.display()))
}

/// Opens the store only if herd has state here; read-only commands must not
/// create `.herd/` in a repo that never used herd.
pub(crate) async fn open_existing_store(paths: &HerdPaths) -> Result<Option<Store>> {
    if !paths.has_state() {
        return Ok(None);
    }
    open_store(paths).await.map(Some)
}

async fn require_store(paths: &HerdPaths) -> Result<Store> {
    open_existing_store(paths)
        .await?
        .ok_or_else(|| anyhow!("{NO_STATE} (add a task first with `herd task add`)"))
}

/// Warns when worktrees would land outside `.herd/` (which herd git-ignores).
fn warn_unignored_worktree_root(cfg: &HerdConfig) {
    let normal: std::path::PathBuf = cfg
        .project
        .worktree_root
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .collect();
    if !normal.starts_with(".herd") {
        eprintln!(
            "herd: warning: project.worktree_root \"{}\" is outside .herd/; \
             git-ignore it so run worktrees are never committed",
            cfg.project.worktree_root.display()
        );
    }
}

pub struct AddArgs {
    pub title: String,
    pub agents: Vec<String>,
    pub prompt: Option<String>,
    pub scope: Vec<String>,
}

/// Creates the task and one run per agent, spawning a supervisor for each.
/// Returns the text to print and the exit code.
pub async fn add_task(paths: &HerdPaths, args: AddArgs) -> Result<(String, i32)> {
    // Validate everything before creating anything.
    let cfg = if paths.config.exists() {
        HerdConfig::load(&paths.config)
            .with_context(|| format!("cannot load {}", paths.config.display()))?
    } else {
        HerdConfig::default()
    };
    let mut profiles: Vec<ProfileId> = Vec::new();
    for a in &args.agents {
        let id = ProfileId::parse(a)?;
        if !cfg.profiles.contains_key(id.as_str()) {
            bail!("unknown profile '{id}' (see `herd profile list`)");
        }
        if profiles.contains(&id) {
            bail!("profile '{id}' given more than once in --agents");
        }
        profiles.push(id);
    }
    if profiles.is_empty() {
        bail!("--agents needs at least one profile");
    }
    let main = &cfg.project.main_branch;
    herd_git::resolve_commit(&paths.repo, main).map_err(|e| {
        anyhow!("main_branch '{main}' does not resolve to a commit: {e} (set project.main_branch in herd.toml, or make an initial commit)")
    })?;

    warn_unignored_worktree_root(&cfg);

    let store = open_store(paths).await?;
    let now = now_ms();
    for p in &profiles {
        let (status, reason) = store.get_profile_status(p).await?;
        if !status.usable(now) {
            let hint = match status {
                ProfileStatus::UnsafeAutoApprove => {
                    format!(" (run `herd profile check {p}` once the config is fixed)")
                }
                ProfileStatus::NeedsLogin => format!(" (run `herd profile login {p}`)"),
                _ => String::new(),
            };
            bail!("profile \"{p}\" is {}: {reason}{hint}", status.as_str());
        }
    }
    let mut problems = Vec::new();
    let active = store.count_active_runs(None).await?;
    let n = profiles.len() as u32;
    if active + n > cfg.project.max_parallel {
        problems.push(format!(
            "{active} active + {n} requested > max_parallel {}",
            cfg.project.max_parallel
        ));
    }
    for p in &profiles {
        let act = store.count_active_runs(Some(p)).await?;
        let max = cfg.profiles[p.as_str()].max_concurrent;
        if act + 1 > max {
            problems.push(format!(
                "profile '{p}' has {act} active run(s), max_concurrent {max}"
            ));
        }
    }
    if !problems.is_empty() {
        bail!(
            "capacity exceeded: {}; queueing arrives in M2",
            problems.join("; ")
        );
    }

    let prompt = args.prompt.unwrap_or_else(|| args.title.clone());
    let task = store.create_task(&args.title, &prompt, &args.scope).await?;
    let mut out = format!("{task}\n");
    let mut failures = Vec::new();
    for p in &profiles {
        let run = store.create_run(&task, p).await?;
        match spawn_supervisor(paths, &run.id) {
            Ok(pid) => {
                // Record the pid now (the supervisor writes the same value) so a
                // supervisor that dies before registering is detected sooner.
                // Best effort: the supervisor records it itself as well.
                if let Ok(pid) = i32::try_from(pid) {
                    let _ = store
                        .set_supervisor(&run.id, pid, crate::boot::current_boot_id())
                        .await;
                }
                let _ = writeln!(out, "  {} ({p})", run.id);
            }
            Err(e) => {
                let _ = store
                    .set_run_state(&run.id, &RunState::Failed(FailureKind::Unknown))
                    .await;
                let _ = writeln!(out, "  {} ({p}) failed to start", run.id);
                failures.push(format!("{}: {e:#}", run.id));
            }
        }
    }
    if failures.is_empty() {
        Ok((out, 0))
    } else {
        eprint!("{out}");
        bail!(
            "could not start {} run(s): {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

fn task_state_str(s: TaskState) -> &'static str {
    match s {
        TaskState::Pending => "Pending",
        TaskState::Running => "Running",
        TaskState::Ready => "Ready",
        TaskState::Picked => "Picked",
        TaskState::Merged => "Merged",
        TaskState::Discarded => "Discarded",
        TaskState::Blocked => "Blocked",
    }
}

fn run_state_str(s: &RunState, pending: usize) -> String {
    match s {
        RunState::Starting => "Starting".into(),
        RunState::Running => "Running".into(),
        RunState::Waiting => format!("waiting ({pending} pending)"),
        RunState::Verifying => "Verifying".into(),
        RunState::Done { .. } => "Done".into(),
        RunState::Failed(_) => "Failed".into(),
        RunState::Aborted => "Aborted".into(),
    }
}

fn failure_str(k: &FailureKind) -> String {
    match k {
        FailureKind::QuotaExhausted {
            retry_after_secs: Some(s),
        } => format!("QuotaExhausted (retry after {s}s)"),
        other => format!("{other:?}"),
    }
}

fn note(r: &RunRecord) -> String {
    let mut parts = Vec::new();
    if let RunState::Failed(k) = &r.state {
        parts.push(failure_str(k));
    }
    if let RunState::Done {
        verify_passed: Some(v),
    } = &r.state
    {
        parts.push(format!("verify {}", if *v { "passed" } else { "failed" }));
    }
    if let Some(c) = r.exit_code {
        parts.push(format!("exit {c}"));
    }
    parts.join(", ")
}

fn elapsed(r: &RunRecord, now: i64) -> String {
    let end = r.ended_ms.unwrap_or(now);
    let secs = ((end - r.started_ms).max(0) / 1000) as u64;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m{:02}s", secs / 3600, secs % 3600 / 60, secs % 60)
    }
}

pub(crate) fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for r in rows {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut s = String::new();
        let last = cells.len() - 1;
        for (i, c) in cells.iter().enumerate() {
            if i == last {
                s.push_str(c);
            } else {
                let _ = write!(s, "{c:<w$}  ", w = widths[i]);
            }
        }
        format!("{}\n", s.trim_end())
    };
    let mut out = line(header.to_vec());
    for r in rows {
        out.push_str(&line(r.iter().map(String::as_str).collect()));
    }
    out
}

pub async fn abort_task(
    paths: &HerdPaths,
    task: &TaskId,
    profile: Option<&ProfileId>,
) -> Result<Vec<herd_core::ids::RunId>> {
    let store = require_store(paths).await?;
    crate::lifecycle::abort_runs(&store, task, profile).await
}

pub async fn clean_worktrees(paths: &HerdPaths) -> Result<usize> {
    let Some(store) = open_existing_store(paths).await? else {
        return Ok(0);
    };
    crate::lifecycle::clean(paths, &store).await
}

pub async fn status(paths: &HerdPaths) -> Result<String> {
    let Some(store) = open_existing_store(paths).await? else {
        return Ok(format!("{NO_STATE}\n"));
    };
    crate::lifecycle::reap_stale(&store, now_ms()).await?;
    let tasks = store.list_tasks().await?;
    let runs = store.list_runs(None).await?;
    let mut pending: std::collections::HashMap<herd_core::ids::RunId, usize> =
        std::collections::HashMap::new();
    for req in store
        .list_requests(Some(herd_core::request::RequestState::Pending), 0)
        .await?
    {
        *pending.entry(req.run).or_default() += 1;
    }
    let now = now_ms();
    let task_rows: Vec<Vec<String>> = tasks
        .iter()
        .map(|t| {
            vec![
                t.id.to_string(),
                task_state_str(t.state).into(),
                t.title.clone(),
            ]
        })
        .collect();
    let run_rows: Vec<Vec<String>> = runs
        .iter()
        .map(|r| {
            vec![
                r.id.to_string(),
                r.profile.to_string(),
                run_state_str(&r.state, pending.get(&r.id).copied().unwrap_or(0)),
                elapsed(r, now),
                note(r),
            ]
        })
        .collect();
    Ok(format!(
        "{}\n{}",
        table(&["TASK", "STATE", "TITLE"], &task_rows),
        table(&["RUN", "PROFILE", "STATE", "ELAPSED", "NOTE"], &run_rows)
    ))
}

struct Tail {
    profile: ProfileId,
    path: std::path::PathBuf,
    offset: u64,
    pending: Vec<u8>,
}

impl Tail {
    /// Reads newly appended bytes and prints complete lines; with `flush_rest`
    /// also an unterminated trailing line. Returns whether anything was read.
    fn pump(&mut self, prefix: bool, flush_rest: bool, out: &mut impl Write) -> Result<bool> {
        let mut f = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(e).with_context(|| format!("cannot read {}", self.path.display()));
            }
        };
        f.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        self.offset += buf.len() as u64;
        let got = !buf.is_empty();
        self.pending.extend_from_slice(&buf);
        let mut start = 0;
        while let Some(i) = self.pending[start..].iter().position(|b| *b == b'\n') {
            let line = self.pending[start..start + i].to_vec();
            start += i + 1;
            self.emit(&line, prefix, out)?;
        }
        self.pending.drain(..start);
        if flush_rest && !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.emit(&line, prefix, out)?;
        }
        out.flush()?;
        Ok(got)
    }

    fn emit(&self, raw: &[u8], prefix: bool, out: &mut impl Write) -> Result<()> {
        let v: serde_json::Value = match serde_json::from_slice(raw) {
            Ok(v) => v,
            Err(_) => return Ok(()), // not a transcript line; skip rather than fail
        };
        let stream = v["stream"].as_str().unwrap_or("stdout");
        let line = v["line"].as_str().unwrap_or("");
        if prefix {
            write!(out, "{} ", self.profile)?;
        }
        writeln!(out, "[{stream}] {line}")?;
        Ok(())
    }
}

pub async fn logs(paths: &HerdPaths, task: &str, agent: Option<&str>, follow: bool) -> Result<()> {
    match logs_inner(paths, task, agent, follow).await {
        // A closed pipe (`herd logs | head`) is a normal end.
        Err(e)
            if e.chain().any(|c| {
                c.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
            }) =>
        {
            Ok(())
        }
        r => r,
    }
}

async fn logs_inner(
    paths: &HerdPaths,
    task: &str,
    agent: Option<&str>,
    follow: bool,
) -> Result<()> {
    let task_id = TaskId::parse(task)?;
    let store = require_store(paths).await?;
    if store.get_task(&task_id).await?.is_none() {
        bail!("unknown task '{task}'");
    }
    let mut runs = store.list_runs(Some(&task_id)).await?;
    if let Some(a) = agent {
        runs.retain(|r| r.profile.as_str() == a);
        if runs.is_empty() {
            bail!("task '{task}' has no run for agent '{a}'");
        }
    }
    let prefix = agent.is_none() && runs.len() > 1;
    let mut tails: Vec<Tail> = runs
        .iter()
        .map(|r| Tail {
            profile: r.profile.clone(),
            path: paths.runs.join(r.id.as_str()).join("transcript.jsonl"),
            offset: 0,
            pending: Vec::new(),
        })
        .collect();
    let mut out = std::io::stdout().lock();
    if !follow {
        for t in &mut tails {
            t.pump(prefix, true, &mut out)?;
        }
        return Ok(());
    }
    let mut done = vec![false; tails.len()];
    while done.iter().any(|d| !d) {
        // A dead supervisor never ends its run; reap so -f cannot wait forever.
        crate::lifecycle::reap_stale(&store, now_ms()).await?;
        let mut any = false;
        for (i, t) in tails.iter_mut().enumerate() {
            if done[i] {
                continue;
            }
            // Check the state first: if the run had ended before this read,
            // the read below sees the whole file.
            let ended = store
                .get_run(&runs[i].id)
                .await?
                .is_some_and(|r| r.state.is_terminal());
            any |= t.pump(prefix, ended, &mut out)?;
            done[i] = ended;
        }
        if !any && done.iter().any(|d| !d) {
            tokio::time::sleep(FOLLOW_POLL).await;
        }
    }
    Ok(())
}
