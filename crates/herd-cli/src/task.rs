//! `herd task add`, `herd status` and `herd logs`.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use herd_core::config::{HerdConfig, ProfileKind};
use herd_core::ids::{ProfileId, TaskId};
use herd_core::request::ProfileStatus;
use herd_core::state::{FailureKind, RunState, TaskKind, TaskState};
use herd_store::{NewTask, RunRecord, Store, TaskEdit, TaskRecord};

use crate::dispatch::{dispatch, load_config, waiting_reasons};
use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;

const FOLLOW_POLL: Duration = Duration::from_millis(200);

pub(crate) const NO_STATE: &str = "no herd state in this repo";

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

pub(crate) async fn require_store(paths: &HerdPaths) -> Result<Store> {
    open_existing_store(paths)
        .await?
        .ok_or_else(|| anyhow!("{NO_STATE} (add a task first with `herd task add`)"))
}

/// Warns when worktrees would land outside `.herd/` (which herd git-ignores).
pub(crate) fn warn_unignored_worktree_root(cfg: &HerdConfig) {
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

/// Fails unless `project.main_branch` resolves to a commit.
pub(crate) fn require_main_commit(paths: &HerdPaths, cfg: &HerdConfig) -> Result<()> {
    let main = &cfg.project.main_branch;
    herd_git::resolve_commit(&paths.repo, main).map_err(|e| {
        anyhow!("main_branch '{main}' does not resolve to a commit: {e} (set project.main_branch in herd.toml, or make an initial commit)")
    })?;
    Ok(())
}

/// Why the user must fix `p` before a task can use it (`unsafe-auto-approve`,
/// `needs-login`, ...); `None` when it is usable or only in a cooldown,
/// which ends on its own so the task queues.
pub(crate) async fn unusable_profile_error(
    paths: &HerdPaths,
    store: &Store,
    cfg: &HerdConfig,
    p: &ProfileId,
) -> Result<Option<String>> {
    // First: no status (not even a never-checked exec profile) makes a
    // sandboxed profile usable on a system without the sandbox, or with a
    // writable directory that overlaps the repository.
    if let Some(c) = cfg.profiles.get(p.as_str()).filter(|c| c.sandbox)
        && let Err(reason) =
            crate::sandbox::availability().and_then(|_| crate::sandbox::check_profile(c, paths))
    {
        return Ok(Some(format!(
            "profile \"{p}\" has sandbox = true, but {}",
            herd_core::text::sanitise(&reason)
        )));
    }
    let Some((status, reason)) = store.find_profile_status(p).await? else {
        // Never checked: only `exec` (no deny-probe) is exempt. A profile
        // missing from the config keeps its own "unknown profile" handling.
        let needs_check = cfg
            .profiles
            .get(p.as_str())
            .is_some_and(|c| c.kind != ProfileKind::Exec);
        return Ok(needs_check.then(|| {
            format!("profile \"{p}\" has never been checked (run `herd profile check {p}`)")
        }));
    };
    if status.usable(now_ms()) || matches!(status, ProfileStatus::Cooldown { .. }) {
        return Ok(None);
    }
    let hint = match status {
        ProfileStatus::UnsafeAutoApprove => {
            format!(" (run `herd profile check {p}` once the config is fixed)")
        }
        ProfileStatus::NeedsLogin => format!(" (run `herd profile login {p}`)"),
        ProfileStatus::Unavailable => {
            format!(" (fix it, then run `herd profile check --no-probe {p}`)")
        }
        _ => String::new(),
    };
    Ok(Some(format!(
        "profile \"{p}\" is {}: {reason}{hint}",
        status.as_str()
    )))
}

/// Refuses profiles the user must fix first; see `unusable_profile_error`.
pub(crate) async fn refuse_unusable_profiles(
    paths: &HerdPaths,
    store: &Store,
    cfg: &HerdConfig,
    profiles: &[ProfileId],
) -> Result<()> {
    for p in profiles {
        if let Some(e) = unusable_profile_error(paths, store, cfg, p).await? {
            bail!("{e}");
        }
    }
    Ok(())
}

pub struct AddArgs {
    pub title: String,
    pub agents: Vec<String>,
    pub prompt: Option<String>,
    pub scope: Vec<String>,
    pub allow_overlap: bool,
}

/// Queues the task, then dispatches: it starts now if the queue allows,
/// otherwise it waits and the reason is printed. Returns the text to print
/// and the exit code.
pub async fn add_task(paths: &HerdPaths, args: AddArgs) -> Result<(String, i32)> {
    // Validate everything before creating anything.
    let cfg = load_config(paths)?;
    let profiles = parse_agents(&cfg, &args.agents)?;
    require_main_commit(paths, &cfg)?;

    warn_unignored_worktree_root(&cfg);

    let store = open_store(paths).await?;
    refuse_unusable_profiles(paths, &store, &cfg, &profiles).await?;

    let prompt = args.prompt.unwrap_or_else(|| args.title.clone());
    let task = store
        .create_task_queued(
            &NewTask {
                title: args.title,
                prompt,
                scope: args.scope,
                agents: profiles,
                verify: None,
                allow_overlap: args.allow_overlap,
                kind: TaskKind::Work,
            },
            None,
        )
        .await?;
    dispatch_and_report(paths, &store, &task).await
}

/// Parses `--agents` values: defined profiles, no duplicates, at least one,
/// and no more than `max_parallel` (a wider task could never start and would
/// hold up every task queued after it).
fn parse_agents(cfg: &HerdConfig, agents: &[String]) -> Result<Vec<ProfileId>> {
    let mut profiles: Vec<ProfileId> = Vec::new();
    for a in agents {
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
    let max = cfg.project.max_parallel;
    if profiles.len() > max as usize {
        bail!(
            "task needs {} agents but max_parallel is {max}",
            profiles.len()
        );
    }
    Ok(profiles)
}

/// Dispatches the queue and describes what happened to `task`: its runs, or
/// why it waits, then runs of other tasks that started. Returns the text to
/// print and the exit code.
async fn dispatch_and_report(
    paths: &HerdPaths,
    store: &Store,
    task: &TaskId,
) -> Result<(String, i32)> {
    let runs = dispatch(paths, store).await?;
    let (mine, others): (Vec<_>, Vec<_>) = runs.iter().partition(|r| &r.task == task);
    let mut out = String::new();
    if mine.is_empty() {
        let reasons = waiting_reasons(paths, store).await?;
        match reasons.get(task) {
            Some(why) => {
                let _ = writeln!(out, "{task} queued: {why}");
            }
            None => {
                // Started meanwhile by another dispatcher, or startable next time.
                let _ = writeln!(out, "{task}");
                for r in store.list_runs(Some(task)).await? {
                    let _ = writeln!(out, "  {} ({})", r.id, r.profile);
                }
            }
        }
    } else {
        let _ = writeln!(out, "{task}");
        for r in &mine {
            let failed = if matches!(r.state, RunState::Failed(_)) {
                " failed to start"
            } else {
                ""
            };
            let _ = writeln!(out, "  {} ({}){failed}", r.id, r.profile);
        }
    }
    for r in others {
        out.push_str(&crate::dispatch::started_line(r));
    }
    let failed: Vec<String> = mine
        .iter()
        .filter(|r| matches!(r.state, RunState::Failed(_)))
        .map(|r| r.id.to_string())
        .collect();
    if failed.is_empty() {
        Ok((out, 0))
    } else {
        eprint!("{out}");
        bail!(
            "could not start {} run(s): {}",
            failed.len(),
            failed.join(", ")
        )
    }
}

/// The refusal for a task that is no longer in the queue (`state` is the
/// task's state, or `started` when it already has a run).
fn not_queued(task: &TaskId, state: &str, verb: &str) -> anyhow::Error {
    let abort = if state == "running" && verb == "cancelled" {
        format!("; use herd abort {task}")
    } else {
        String::new()
    };
    anyhow!(
        "task {task} is {state}; only a queued task (pending or blocked, no runs) can be {verb}{abort}"
    )
}

/// Early, readable refusal of a task that is not queued; the store checks
/// again inside its write transaction (which also covers "has a run").
pub(crate) fn queued_only(task: &TaskRecord, verb: &str) -> Result<()> {
    if matches!(task.state, TaskState::Pending | TaskState::Blocked) {
        return Ok(());
    }
    Err(not_queued(
        &task.id,
        &task_state_str(task.state).to_lowercase(),
        verb,
    ))
}

/// Shared checks of `task cancel` / `task edit`; returns the open store and
/// the task, which belongs to no plan and is still queued.
async fn queued_task_for_change(
    paths: &HerdPaths,
    task: &str,
    verb: &str,
) -> Result<(Store, TaskRecord)> {
    if std::env::var_os("HERD_RUN_ID").is_some() {
        bail!("refusing to change tasks from inside an agent run");
    }
    let id = TaskId::parse(task)?;
    let store = require_store(paths).await?;
    // A dead supervisor's run would otherwise keep the task "started".
    crate::lifecycle::reap(paths, &store, now_ms()).await?;
    let rec = store
        .get_task(&id)
        .await?
        .ok_or_else(|| anyhow!("unknown task '{id}'"))?;
    if let Some(plan) = &rec.plan {
        bail!("task {id} belongs to plan {plan}; change it with herd plan amend {plan}");
    }
    queued_only(&rec, verb)?;
    Ok((store, rec))
}

/// Maps the store's "no longer queued" refusal to the user-facing message.
fn map_queue_error(e: herd_store::StoreError, task: &TaskId, verb: &str) -> anyhow::Error {
    match e {
        herd_store::StoreError::TaskState { state, .. } => not_queued(task, &state, verb),
        e => e.into(),
    }
}

/// `herd task cancel`: discards a queued task. Returns the line to print.
pub async fn cancel_task(paths: &HerdPaths, task: &str) -> Result<String> {
    let (store, rec) = queued_task_for_change(paths, task, "cancelled").await?;
    store
        .cancel_queued_task(&rec.id)
        .await
        .map_err(|e| map_queue_error(e, &rec.id, "cancelled"))?;
    Ok(format!("cancelled {}\n", rec.id))
}

pub struct EditArgs {
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub scope: Vec<String>,
    pub clear_scope: bool,
    pub agents: Option<Vec<String>>,
    pub allow_overlap: Option<bool>,
}

/// `herd task edit`: changes a queued task, then dispatches (the new scope
/// or agents may let it start now). Returns the text to print and the exit code.
pub async fn edit_task(paths: &HerdPaths, task: &str, args: EditArgs) -> Result<(String, i32)> {
    if std::env::var_os("HERD_RUN_ID").is_some() {
        bail!("refusing to change tasks from inside an agent run");
    }
    if args.scope.is_empty()
        && !args.clear_scope
        && args.title.is_none()
        && args.prompt.is_none()
        && args.agents.is_none()
        && args.allow_overlap.is_none()
    {
        bail!(
            "nothing to change; pass --title, --prompt, --scope, --clear-scope, --agents or --allow-overlap"
        );
    }
    if args.clear_scope && !args.scope.is_empty() {
        bail!("--scope and --clear-scope cannot be used together");
    }
    let (store, rec) = queued_task_for_change(paths, task, "edited").await?;
    let agents = match &args.agents {
        Some(a) => {
            let cfg = load_config(paths)?;
            let profiles = parse_agents(&cfg, a)?;
            refuse_unusable_profiles(paths, &store, &cfg, &profiles).await?;
            Some(profiles)
        }
        None => None,
    };
    let scope = if args.clear_scope {
        Some(Vec::new())
    } else if args.scope.is_empty() {
        None
    } else {
        Some(args.scope)
    };
    store
        .edit_queued_task(
            &rec.id,
            &TaskEdit {
                title: args.title,
                prompt: args.prompt,
                scope,
                agents,
                allow_overlap: args.allow_overlap,
            },
        )
        .await
        .map_err(|e| map_queue_error(e, &rec.id, "edited"))?;
    let (out, code) = dispatch_and_report(paths, &store, &rec.id).await?;
    Ok((format!("updated {}\n{out}", rec.id), code))
}

pub(crate) fn task_state_str(s: TaskState) -> &'static str {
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
        FailureKind::ProfileUnavailable | FailureKind::SandboxUnavailable => k.as_str().to_string(),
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
    crate::lifecycle::abort_runs(paths, &store, task, profile).await
}

pub async fn clean_worktrees(paths: &HerdPaths) -> Result<usize> {
    let Some(store) = open_existing_store(paths).await? else {
        return Ok(0);
    };
    crate::lifecycle::clean(paths, &store).await
}

pub struct TaskRow {
    pub id: TaskId,
    pub state: String,
    pub title: String,
    pub note: String,
}

pub struct RunRow {
    pub id: herd_core::ids::RunId,
    pub task: TaskId,
    pub profile: String,
    pub state: String,
    pub elapsed: String,
    pub note: String,
}

/// What `herd status` shows, as rows; every string is already sanitised.
pub struct StatusView {
    /// `[id, state, goal]` of every plan that is not rejected.
    pub plans: Vec<[String; 3]>,
    pub tasks: Vec<TaskRow>,
    pub runs: Vec<RunRow>,
}

/// Reads the status rows. Read-only: it does not reap lost supervisors.
pub async fn status_view(paths: &HerdPaths, store: &Store) -> Result<StatusView> {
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
    // Display only: a broken herd.toml must not hide the rest of the status.
    let reasons = crate::dispatch::waiting_reasons(paths, store)
        .await
        .unwrap_or_default();
    let now = now_ms();
    let mut hints = quota_hints(paths, store, &tasks, &runs, now).await;
    hints.extend(resume_hints(paths, &tasks, &runs));
    let mut plans = Vec::new();
    for p in store.list_plans().await? {
        if p.state != herd_core::state::PlanState::Rejected {
            plans.push([
                p.id.to_string(),
                p.state.as_str().to_string(),
                crate::inbox::sanitise(&p.goal),
            ]);
        }
    }
    let task_rows = tasks
        .iter()
        .map(|t| {
            let note = match (t.state, reasons.get(&t.id)) {
                (TaskState::Pending, Some(why)) => format!("queued: {why}"),
                (TaskState::Blocked, Some(why)) => format!("blocked: {why}"),
                (TaskState::Picked, _) => match &t.pr_url {
                    Some(url) => format!("pr {url}"),
                    None => String::new(),
                },
                _ => String::new(),
            };
            TaskRow {
                id: t.id.clone(),
                state: task_state_str(t.state).into(),
                title: crate::inbox::sanitise(&t.title),
                note: crate::inbox::sanitise(&note),
            }
        })
        .collect();
    let run_rows = runs
        .iter()
        .map(|r| RunRow {
            id: r.id.clone(),
            task: r.task.clone(),
            profile: r.profile.to_string(),
            state: run_state_str(&r.state, pending.get(&r.id).copied().unwrap_or(0)),
            elapsed: elapsed(r, now),
            note: match hints.get(&r.id) {
                Some(h) => format!("{}; try `{h}`", note(r)),
                None => note(r),
            },
        })
        .collect();
    Ok(StatusView {
        plans,
        tasks: task_rows,
        runs: run_rows,
    })
}

pub async fn status(paths: &HerdPaths) -> Result<String> {
    let Some(store) = open_existing_store(paths).await? else {
        return Ok(format!("{NO_STATE}\n"));
    };
    crate::lifecycle::reap(paths, &store, now_ms()).await?;
    let view = status_view(paths, &store).await?;
    let mut plans = String::new();
    for [id, state, goal] in &view.plans {
        let _ = writeln!(plans, "{id}  {state}  {goal}");
    }
    if !plans.is_empty() {
        plans.push('\n');
    }
    let task_rows: Vec<Vec<String>> = view
        .tasks
        .iter()
        .map(|t| {
            vec![
                t.id.to_string(),
                t.state.clone(),
                t.title.clone(),
                t.note.clone(),
            ]
        })
        .collect();
    let run_rows: Vec<Vec<String>> = view
        .runs
        .iter()
        .map(|r| {
            vec![
                r.id.to_string(),
                r.profile.clone(),
                r.state.clone(),
                r.elapsed.clone(),
                r.note.clone(),
            ]
        })
        .collect();
    Ok(format!(
        "{plans}{}\n{}",
        table(&["TASK", "STATE", "TITLE", "NOTE"], &task_rows),
        table(&["RUN", "PROFILE", "STATE", "ELAPSED", "NOTE"], &run_rows)
    ))
}

/// For each quota-exhausted run, the `herd reassign` command to continue its
/// task elsewhere: the first profile (config order) that is runnable, usable
/// now and has no run in the task, else a `<profile>` placeholder. A run that
/// was resumed and then failed (other than `SupervisorLost`, which `herd
/// resume` handles) gets the same hint while its task is running/ready.
async fn quota_hints(
    paths: &HerdPaths,
    store: &Store,
    tasks: &[TaskRecord],
    runs: &[RunRecord],
    now: i64,
) -> std::collections::HashMap<herd_core::ids::RunId, String> {
    let mut hints = std::collections::HashMap::new();
    let quota: Vec<&RunRecord> = runs
        .iter()
        .filter(|r| {
            let failed_after_resume = r.resumes > 0
                && matches!(&r.state, RunState::Failed(k) if *k != FailureKind::SupervisorLost)
                && tasks.iter().any(|t| {
                    t.id == r.task && matches!(t.state, TaskState::Running | TaskState::Ready)
                });
            failed_after_resume
                || matches!(
                    r.state,
                    RunState::Failed(FailureKind::QuotaExhausted { .. })
                )
        })
        .collect();
    if quota.is_empty() {
        return hints;
    }
    // Display only: a broken herd.toml just loses the suggestion.
    let cfg = load_config(paths).ok();
    let mut usable: Vec<ProfileId> = Vec::new();
    for id in cfg.iter().flat_map(|c| c.profiles.keys()) {
        let Ok(id) = ProfileId::parse(id) else {
            continue;
        };
        if store
            .get_profile_status(&id)
            .await
            .is_ok_and(|(s, _)| s.usable(now))
        {
            usable.push(id);
        }
    }
    for r in quota {
        let to = usable
            .iter()
            .find(|p| !runs.iter().any(|o| o.task == r.task && &o.profile == *p))
            .map_or_else(|| "<profile>".to_string(), ToString::to_string);
        hints.insert(r.id.clone(), format!("herd reassign {} --to {to}", r.task));
    }
    hints
}

/// For each lost-supervisor run that has a session and is not an `exec`
/// profile's, the `herd resume` command that restarts it. Display only: a
/// broken herd.toml just loses the suggestion.
fn resume_hints(
    paths: &HerdPaths,
    tasks: &[TaskRecord],
    runs: &[RunRecord],
) -> std::collections::HashMap<herd_core::ids::RunId, String> {
    // `herd resume` only takes running|ready work tasks.
    let resumable = |r: &&RunRecord| {
        tasks.iter().any(|t| {
            t.id == r.task
                && t.kind == TaskKind::Work
                && matches!(t.state, TaskState::Running | TaskState::Ready)
        })
    };
    let lost = |r: &&RunRecord| {
        r.state == RunState::Failed(FailureKind::SupervisorLost)
            && r.session_id.is_some()
            && resumable(r)
    };
    let mut hints = std::collections::HashMap::new();
    let Some(cfg) = load_config(paths).ok() else {
        return hints;
    };
    for r in runs.iter().filter(lost) {
        let kind = cfg.profiles.get(r.profile.as_str()).map(|p| p.kind);
        if kind.is_some_and(|k| k != herd_core::config::ProfileKind::Exec) {
            hints.insert(
                r.id.clone(),
                format!("herd resume {} --agent {}", r.task, r.profile),
            );
        }
    }
    hints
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
        crate::lifecycle::reap(paths, &store, now_ms()).await?;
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
