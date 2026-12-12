//! `herd compare`, `herd diff` and `herd pick`: compare the finished runs of
//! one task (test results and diff) and pick the one to merge.

use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::{Result, anyhow, bail};
use herd_core::config::HerdConfig;
use herd_core::ids::{ProfileId, TaskId};
use herd_core::state::{FailureKind, RunState, TaskState};
use herd_store::{RunRecord, Store};
use herd_verify::{CommandStatus, VerifyReport};

use crate::inbox::sanitise;
use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;
use crate::supervisor::{DIFF_ERROR, VERIFY_JSON};
use crate::task::{open_existing_store, table};

const DIFF_PATCH: &str = "diff.patch";
const NONE: &str = "—";

/// Lines added and removed in a unified diff, ignoring the `+++`/`---` headers.
pub fn diff_stat(patch: &[u8]) -> (u64, u64) {
    let (mut added, mut removed) = (0, 0);
    for line in patch.split(|b| *b == b'\n') {
        if line.starts_with(b"+") && !line.starts_with(b"+++ ") {
            added += 1;
        } else if line.starts_with(b"-") && !line.starts_with(b"--- ") {
            removed += 1;
        }
    }
    (added, removed)
}

/// `45s`, `7m10s`, `1h02m`.
pub fn format_duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, secs % 3600 / 60)
    }
}

pub struct CompareRow {
    pub agent: String,
    pub state: String,
    pub verify: Vec<String>,
    pub diff: String,
    pub time: String,
}

/// The comparison table, then one `#i  <command>` legend line per verify command.
pub fn render_compare(commands: &[String], rows: &[CompareRow]) -> String {
    let mut header: Vec<String> = vec!["AGENT".into(), "STATE".into()];
    header.extend((1..=commands.len()).map(|i| format!("#{i}")));
    header.extend(["DIFF".into(), "TIME".into()]);
    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let mut cells = vec![r.agent.clone(), r.state.clone()];
            cells.extend(
                (0..commands.len())
                    .map(|i| r.verify.get(i).cloned().unwrap_or_else(|| NONE.into())),
            );
            cells.push(r.diff.clone());
            cells.push(r.time.clone());
            cells
        })
        .collect();
    let header: Vec<&str> = header.iter().map(String::as_str).collect();
    let mut out = table(&header, &body);
    if !commands.is_empty() {
        out.push('\n');
        for (i, c) in commands.iter().enumerate() {
            let _ = writeln!(out, "#{}  {}", i + 1, sanitise(c));
        }
    }
    out
}

fn failure_kebab(k: &FailureKind) -> &'static str {
    match k {
        FailureKind::QuotaExhausted { .. } => "quota-exhausted",
        FailureKind::AuthExpired => "auth-expired",
        FailureKind::ContextOverflow => "context-overflow",
        FailureKind::ToolError => "tool-error",
        FailureKind::TaskFailed => "task-failed",
        FailureKind::SupervisorLost => "supervisor-lost",
        FailureKind::ProfileUnavailable => "profile-unavailable",
        FailureKind::Unknown => "unknown",
    }
}

pub(crate) fn state_cell(s: &RunState) -> String {
    match s {
        RunState::Starting => "starting".into(),
        RunState::Running => "running".into(),
        RunState::Waiting => "waiting".into(),
        RunState::Verifying => "verifying".into(),
        RunState::Done { .. } => "done".into(),
        RunState::Failed(k) => format!("failed:{}", failure_kebab(k)),
        RunState::Aborted => "aborted".into(),
    }
}

fn task_state_name(s: TaskState) -> String {
    format!("{s:?}").to_lowercase()
}

fn verify_cell(report: Option<&VerifyReport>, command: &str) -> String {
    let status = report
        .and_then(|r| r.commands.iter().find(|c| c.command == command))
        .map(|c| c.status);
    match status {
        Some(CommandStatus::Ok) => "ok",
        Some(CommandStatus::Fail) => "fail",
        Some(CommandStatus::Timeout) => "timeout",
        Some(CommandStatus::Skipped) | None => NONE,
    }
    .into()
}

fn diff_cell(paths: &HerdPaths, run: &RunRecord) -> String {
    let dir = paths.runs.join(run.id.as_str());
    match std::fs::read(dir.join(DIFF_PATCH)) {
        Ok(patch) => {
            let (a, d) = diff_stat(&patch);
            format!("+{a} -{d}")
        }
        Err(_) if dir.join(DIFF_ERROR).exists() => "error".into(),
        Err(_) => NONE.into(),
    }
}

async fn task_runs(paths: &HerdPaths, task: &str) -> Result<(Store, TaskId, Vec<RunRecord>)> {
    let no_such = || anyhow!("no such task {task}");
    let id = TaskId::parse(task).map_err(|_| no_such())?;
    let store = open_existing_store(paths).await?.ok_or_else(no_such)?;
    let rec = store.get_task(&id).await?.ok_or_else(no_such)?;
    crate::plan::refuse_planner(&rec)?;
    let runs = store.list_runs(Some(&id)).await?;
    Ok((store, id, runs))
}

pub async fn compare(paths: &HerdPaths, task: &str) -> Result<String> {
    let (_store, _id, runs) = task_runs(paths, task).await?;
    let reports: HashMap<_, _> = runs
        .iter()
        .map(|r| {
            let path = paths.runs.join(r.id.as_str()).join(VERIFY_JSON);
            (r.id.clone(), herd_verify::read_report(&path))
        })
        .collect();
    let mut commands: Vec<String> = Vec::new();
    for r in &runs {
        for c in reports[&r.id].iter().flat_map(|rep| &rep.commands) {
            if !commands.contains(&c.command) {
                commands.push(c.command.clone());
            }
        }
    }
    if reports.values().all(Option::is_none) && paths.config.exists() {
        commands = HerdConfig::load(&paths.config)?.verify.commands;
    }
    let now = now_ms();
    let rows: Vec<CompareRow> = runs
        .iter()
        .map(|r| {
            let rep = reports[&r.id].as_ref();
            CompareRow {
                agent: r.profile.to_string(),
                state: state_cell(&r.state),
                verify: commands.iter().map(|c| verify_cell(rep, c)).collect(),
                diff: diff_cell(paths, r),
                time: if r.started_ms > 0 {
                    format_duration(r.ended_ms.unwrap_or(now) - r.started_ms)
                } else {
                    NONE.into()
                },
            }
        })
        .collect();
    Ok(render_compare(&commands, &rows))
}

/// The bytes of one run's `diff.patch`.
pub async fn diff(paths: &HerdPaths, task: &str, agent: Option<&str>) -> Result<Vec<u8>> {
    let (_store, _id, mut runs) = task_runs(paths, task).await?;
    match agent {
        Some(a) => {
            runs.retain(|r| r.profile.as_str() == a);
            if runs.is_empty() {
                bail!("task {task} has no run for agent {a}");
            }
        }
        None if runs.len() > 1 => {
            let names: Vec<&str> = runs.iter().map(|r| r.profile.as_str()).collect();
            bail!(
                "task {task} has several runs; pass --agent <{}>",
                names.join(", ")
            );
        }
        None => {}
    }
    let Some(run) = runs.first() else {
        bail!("task {task} has no runs");
    };
    let dir = paths.runs.join(run.id.as_str());
    match std::fs::read(dir.join(DIFF_PATCH)) {
        Ok(p) => Ok(p),
        Err(_) => {
            let why = std::fs::read_to_string(dir.join(DIFF_ERROR))
                .map(|e| format!(": {}", sanitise(e.trim())))
                .unwrap_or_default();
            bail!("no diff for {}{why}", run.id)
        }
    }
}

/// Marks `agent`'s run as the one to merge. Returns the line to print.
pub async fn pick(paths: &HerdPaths, task: &str, agent: &str, force: bool) -> Result<String> {
    let (store, id, runs) = task_runs(paths, task).await?;
    let profile = ProfileId::parse(agent)?;
    let rec = store
        .get_task(&id)
        .await?
        .ok_or_else(|| anyhow!("no such task {task}"))?;
    if !matches!(rec.state, TaskState::Ready | TaskState::Picked) {
        bail!(
            "task {task} is {}; wait until all runs finish",
            task_state_name(rec.state)
        );
    }
    let run = runs
        .iter()
        .find(|r| r.profile == profile)
        .ok_or_else(|| anyhow!("task {task} has no run for agent {agent}"))?;
    if !matches!(run.state, RunState::Done { .. }) {
        bail!(
            "run {} is {}; only finished runs can be picked",
            run.id,
            state_cell(&run.state)
        );
    }
    if !run.worktree.as_ref().is_some_and(|w| w.exists()) {
        bail!(
            "worktree for {} was removed by clean; it cannot be picked",
            run.id
        );
    }
    // The DB state is authoritative; verify.json is display-only.
    if run.state
        == (RunState::Done {
            verify_passed: Some(false),
        })
        && !force
    {
        bail!(
            "verify failed for {}; pass --force to pick it anyway",
            run.id
        );
    }
    let dropped_pr = rec
        .pr_url
        .as_deref()
        .filter(|_| rec.picked_run.as_ref() != Some(&run.id));
    store.set_task_picked(&id, Some(&run.id)).await?;
    let mut out = format!("picked {agent} for {task}; next: herd merge {task}\n");
    if let Some(url) = dropped_pr {
        out.push_str(&crate::merge::open_pr_note(url));
    }
    Ok(out)
}
