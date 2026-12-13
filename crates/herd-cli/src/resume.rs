//! Restarting a run whose supervisor died (`herd resume`, M6).
//!
//! The supervisor side lives in [`crate::supervisor`]: a run with
//! `resumes > 0` reuses its worktree and continues its CLI session with
//! [`RESUME_PROMPT`] as the first turn.

/// The first turn of a resumed run (plus the kind's `PROMPT_SUFFIX`).
pub const RESUME_PROMPT: &str = "herd: your previous session was interrupted because herd's supervisor stopped. Continue the task where you left off; your earlier changes are still in this worktree.";

use anyhow::{Result, anyhow, bail};
use herd_core::config::ProfileKind;
use herd_core::ids::{ProfileId, TaskId};
use herd_core::state::{FailureKind, RunState, TaskKind, TaskState};
use herd_store::{RunRecord, StoreError};

use crate::dispatch::{load_config, spawn_runs, start_check};
use crate::inbox::sanitise;
use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;

const LOST: RunState = RunState::Failed(FailureKind::SupervisorLost);

fn run_state_name(s: &RunState) -> &'static str {
    match s {
        RunState::Starting => "starting",
        RunState::Running => "running",
        RunState::Waiting => "waiting",
        RunState::Verifying => "verifying",
        RunState::Done { .. } => "done",
        RunState::Failed(_) => "failed",
        RunState::Aborted => "aborted",
    }
}

fn task_state_name(s: TaskState) -> String {
    format!("{s:?}").to_lowercase()
}

/// `herd resume <task> [--agent p]`: restarts a run whose supervisor was lost
/// (same worktree, same CLI session) now, under the queue's rules, or refuses.
/// Returns the line to print. herd never resumes on its own.
pub async fn resume(paths: &HerdPaths, task: &str, agent: Option<&str>) -> Result<String> {
    if std::env::var_os("HERD_RUN_ID").is_some() {
        bail!("refusing to resume from inside an agent run");
    }
    let task_id = TaskId::parse(task)?;
    let agent = agent.map(ProfileId::parse).transpose()?;
    let store = crate::task::require_store(paths).await?;
    // A dead supervisor's run is only `supervisor-lost` once reaped.
    crate::lifecycle::reap(paths, &store, now_ms()).await?;

    let rec = store
        .get_task(&task_id)
        .await?
        .ok_or_else(|| anyhow!("unknown task '{task_id}'"))?;
    if rec.kind == TaskKind::Planner {
        bail!("{task_id} is a planner task");
    }
    if !matches!(rec.state, TaskState::Running | TaskState::Ready) {
        bail!(
            "cannot resume {task_id} in state {}",
            task_state_name(rec.state)
        );
    }
    let runs = store.list_runs(Some(&task_id)).await?;
    let run: &RunRecord = match &agent {
        Some(p) => {
            let r = runs
                .iter()
                .find(|r| &r.profile == p)
                .ok_or_else(|| anyhow!("{task_id} has no run on {p}"))?;
            if r.state != LOST {
                bail!(
                    "the run of {task_id} on {p} is {}, not supervisor-lost",
                    run_state_name(&r.state)
                );
            }
            r
        }
        None => {
            let lost: Vec<&RunRecord> = runs.iter().filter(|r| r.state == LOST).collect();
            match lost.as_slice() {
                [] => bail!("{task_id} has no run whose supervisor was lost"),
                [one] => one,
                many => {
                    let names: Vec<String> = many.iter().map(|r| r.profile.to_string()).collect();
                    bail!(
                        "{task_id} has several runs whose supervisor was lost ({}); pass --agent",
                        names.join(", ")
                    )
                }
            }
        }
    };

    let cfg = load_config(paths)?;
    if cfg
        .profiles
        .get(run.profile.as_str())
        .is_some_and(|p| p.kind == ProfileKind::Exec)
    {
        bail!(
            "profile {} is an exec profile; its runs cannot be resumed (use herd reassign)",
            run.profile
        );
    }
    if run.session_id.is_none() {
        bail!(
            "no session id was recorded for {}; it cannot be resumed (use herd reassign)",
            run.id
        );
    }
    let tree_ok = match (&run.worktree, &run.branch) {
        (Some(wt), Some(branch)) => {
            wt.is_dir()
                && herd_git::run_tree(&paths.repo, wt, branch).is_ok_and(|t| t.git_dir.is_dir())
        }
        _ => false,
    };
    if !tree_ok {
        bail!(
            "the worktree of {} is gone; it cannot be resumed (use herd reassign)",
            run.id
        );
    }
    // The reap already SIGKILLed a leftover agent; if its group still exists
    // it is not gone yet (or the number was reused). Never signal it here.
    if let Some(pg) = run.agent_pgid
        && !crate::lifecycle::from_previous_boot(run)
        && crate::lifecycle::group_exists(pg)
    {
        bail!(
            "the agent of {} is still running (process group {pg}); try again later",
            run.id
        );
    }

    // Same refusal as `task add`: never claim a run whose sandbox cannot be
    // set up (it would only fail at start).
    if let Some(c) = cfg.profiles.get(run.profile.as_str()).filter(|c| c.sandbox)
        && let Err(reason) =
            crate::sandbox::availability().and_then(|_| crate::sandbox::check_profile(c, paths))
    {
        bail!(
            "profile \"{}\" has sandbox = true, but {}",
            run.profile,
            herd_core::text::sanitise(&reason)
        );
    }

    let now = now_ms();
    let started = store
        .resume_run(&run.id, |snap| {
            start_check(snap, &cfg, now, &rec, &run.profile)
        })
        .await;
    let started = match started {
        Ok(r) => r,
        Err(StoreError::Refused(why)) => {
            bail!("cannot start now: {}; try again later", sanitise(&why))
        }
        Err(StoreError::RunState { state, .. }) => bail!(
            "the run of {task_id} on {} is {state}, not supervisor-lost",
            run.profile
        ),
        Err(StoreError::InvalidTask(_)) => bail!(
            "no session id was recorded for {}; it cannot be resumed (use herd reassign)",
            run.id
        ),
        Err(StoreError::TaskState { state, .. }) => {
            bail!("cannot resume {task_id} in state {state}")
        }
        Err(e) => return Err(e.into()),
    };
    let mut runs = [started];
    spawn_runs(paths, &store, &mut runs).await;
    let [started] = runs;
    if matches!(started.state, RunState::Failed(_)) {
        bail!("could not start {}", started.id);
    }
    Ok(format!(
        "resumed {} ({}, {})\n",
        started.id, started.task, started.profile
    ))
}
