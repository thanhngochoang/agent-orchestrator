//! `herd abort`, `herd clean` and recovery of runs whose supervisor died.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use herd_core::ids::{ProfileId, RunId, TaskId};
use herd_core::request::RequestState;
use herd_core::state::{FailureKind, RunState, TaskState};
use herd_store::{RunRecord, Store};

use crate::paths::HerdPaths;

/// A heartbeat older than this, together with a missing supervisor, marks a run dead.
const STALE_MS: i64 = 30_000;
/// How long `abort` waits after SIGTERM before escalating to SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(10);
/// How long `abort` waits for the supervisor to record the end after SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether `pid` exists. EPERM means it exists but is not ours: alive.
fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only probes for existence.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Sends `sig` to a process group; a group that is already gone (ESRCH) is fine.
fn signal_group(pgid: i32, sig: libc::c_int) {
    if pgid <= 1 {
        return;
    }
    // SAFETY: plain signal delivery to a process group recorded by our own supervisor.
    unsafe {
        libc::killpg(pgid, sig);
    }
}

/// Whether a process group still exists (EPERM: exists, not ours).
pub(crate) fn group_exists(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only probes for existence.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The run's recorded pid/pgid belong to an earlier boot: its supervisor and
/// agent are certainly gone, and the numbers may now name unrelated
/// processes, so they must never be signalled or probed.
pub(crate) fn from_previous_boot(r: &RunRecord) -> bool {
    crate::boot::is_previous_boot(r.boot_id.as_deref())
}

/// Last sign of life: the heartbeat, or the start time before the first one.
fn last_seen_ms(r: &RunRecord) -> i64 {
    r.heartbeat_ms.unwrap_or(r.started_ms)
}

/// True when the run's processes were recorded in an earlier boot, or its
/// supervisor has not been seen for 30 s and is gone. A run whose supervisor
/// never registered a pid counts as gone.
fn supervisor_lost(r: &RunRecord, now_ms: i64) -> bool {
    from_previous_boot(r)
        || (now_ms - last_seen_ms(r) > STALE_MS && !r.supervisor_pid.is_some_and(pid_alive))
}

/// Marks runs whose supervisor died as `Failed(SupervisorLost)` and kills the
/// agent process group they left behind (never for a run from an earlier
/// boot: that group is gone and its number may be reused). Returns the runs
/// it marked.
pub async fn reap_stale(store: &Store, now_ms: i64) -> Result<Vec<RunId>> {
    let mut reaped = Vec::new();
    for r in store.list_runs(None).await? {
        if r.state.is_terminal() || !supervisor_lost(&r, now_ms) {
            continue;
        }
        if !from_previous_boot(&r)
            && let Some(pg) = r.agent_pgid
            && group_exists(pg)
        {
            signal_group(pg, libc::SIGKILL);
        }
        // Expire first: once the run is marked lost, nobody must still be able
        // to approve its requests. A failure here must not skip the run (it is
        // never revisited once terminal) nor the others; the sweep below retries.
        if let Err(e) = store.expire_pending_for_run(&r.id, now_ms).await {
            eprintln!("warning: cannot expire requests of {}: {e}", r.id);
        }
        match store
            .set_run_state(&r.id, &RunState::Failed(FailureKind::SupervisorLost))
            .await
        {
            Ok(()) => reaped.push(r.id),
            Err(e) => {
                // Lost a race with a supervisor that just finished: nothing to reap.
                let ended = store
                    .get_run(&r.id)
                    .await?
                    .is_some_and(|c| c.state.is_terminal());
                if !ended {
                    return Err(e).with_context(|| format!("cannot mark {} as lost", r.id));
                }
            }
        }
    }
    sweep_terminal_requests(store, now_ms).await;
    Ok(reaped)
}

/// [`reap_stale`], then finishes the reaped planner runs (skeleton plan
/// file, `Draft`, worktree and branch removed) as their supervisor would have.
pub async fn reap(paths: &HerdPaths, store: &Store, now_ms: i64) -> Result<Vec<RunId>> {
    let reaped = reap_stale(store, now_ms).await?;
    for id in &reaped {
        crate::planner::finish_orphaned_planner(paths, store, id).await;
    }
    Ok(reaped)
}

/// Expires pending requests that belong to runs which already ended (left by
/// a crash between ending a run and expiring its requests). Best effort.
async fn sweep_terminal_requests(store: &Store, now_ms: i64) {
    let Ok(pending) = store.list_requests(Some(RequestState::Pending), 0).await else {
        return;
    };
    let mut seen = std::collections::HashSet::new();
    for req in pending {
        if !seen.insert(req.run.clone()) {
            continue;
        }
        if let Ok(Some(run)) = store.get_run(&req.run).await
            && run.state.is_terminal()
            && let Err(e) = store.expire_pending_for_run(&run.id, now_ms).await
        {
            eprintln!("warning: cannot expire requests of {}: {e}", run.id);
        }
    }
}

/// Polls until every run in `pending` is terminal or `until` passes;
/// returns the ones still running. Also hands the agent group SIGTERM once
/// it appears (a run that was still Starting when abort was requested).
async fn wait_terminal(
    store: &Store,
    pending: Vec<RunId>,
    until: Instant,
    mut on_record: impl FnMut(&RunRecord),
) -> Result<Vec<RunId>> {
    let mut pending = pending;
    loop {
        let mut still = Vec::new();
        for id in pending {
            if let Some(r) = store.get_run(&id).await?
                && !r.state.is_terminal()
            {
                on_record(&r);
                still.push(id);
            }
        }
        pending = still;
        if pending.is_empty() || Instant::now() >= until {
            return Ok(pending);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Aborts the task's non-terminal runs (optionally only one profile's):
/// SIGTERM to each agent group, SIGKILL after 10 s. The supervisor records
/// `Aborted`; worktree and branch are kept. A run from an earlier boot has
/// nothing left to signal and is marked `Aborted` directly.
pub async fn abort_runs(
    paths: &HerdPaths,
    store: &Store,
    task: &TaskId,
    profile: Option<&ProfileId>,
) -> Result<Vec<RunId>> {
    if store.get_task(task).await?.is_none() {
        bail!("unknown task '{task}'");
    }
    let mut runs = store.list_runs(Some(task)).await?;
    if let Some(p) = profile {
        runs.retain(|r| &r.profile == p);
        if runs.is_empty() {
            bail!("task '{task}' has no run for agent '{p}'");
        }
    }
    runs.retain(|r| !r.state.is_terminal());
    if runs.is_empty() {
        bail!("task '{task}' has no active runs to abort");
    }

    let ids: Vec<RunId> = runs.iter().map(|r| r.id.clone()).collect();
    let mut live = Vec::new();
    for r in &runs {
        store.request_abort(&r.id).await?;
        if from_previous_boot(r) {
            // Nothing can record the abort for it; a lost race with a run that
            // just ended is fine.
            if let Err(e) = store.set_run_state(&r.id, &RunState::Aborted).await
                && !store
                    .get_run(&r.id)
                    .await?
                    .is_some_and(|c| c.state.is_terminal())
            {
                return Err(e).with_context(|| format!("cannot mark {} as aborted", r.id));
            }
            crate::planner::finish_orphaned_planner(paths, store, &r.id).await;
            continue;
        }
        if let Some(pg) = r.agent_pgid {
            signal_group(pg, libc::SIGTERM);
        }
        live.push(r);
    }
    let mut termed: Vec<RunId> = live
        .iter()
        .filter(|r| r.agent_pgid.is_some())
        .map(|r| r.id.clone())
        .collect();
    let live: Vec<RunId> = live.iter().map(|r| r.id.clone()).collect();

    // Phase 1: wait for graceful exit; catch agents that spawned after our first look.
    let pending = wait_terminal(store, live, Instant::now() + TERM_GRACE, |r| {
        if !from_previous_boot(r)
            && let Some(pg) = r.agent_pgid
            && !termed.contains(&r.id)
        {
            signal_group(pg, libc::SIGTERM);
            termed.push(r.id.clone());
        }
    })
    .await?;

    // Phase 2: escalate.
    for id in &pending {
        if let Some(r) = store.get_run(id).await?
            && !from_previous_boot(&r)
            && let Some(pg) = r.agent_pgid
        {
            signal_group(pg, libc::SIGKILL);
        }
    }
    let pending = wait_terminal(store, pending, Instant::now() + KILL_GRACE, |r| {
        if !from_previous_boot(r)
            && let Some(pg) = r.agent_pgid
        {
            signal_group(pg, libc::SIGKILL);
        }
    })
    .await?;

    // Phase 3: a supervisor that is gone cannot record the abort; do it for it.
    let mut stuck = Vec::new();
    for id in pending {
        let Some(r) = store.get_run(&id).await? else {
            continue;
        };
        let dead = from_previous_boot(&r) || !r.supervisor_pid.is_some_and(pid_alive);
        if dead && store.set_run_state(&id, &RunState::Aborted).await.is_ok() {
            crate::planner::finish_orphaned_planner(paths, store, &id).await;
            continue;
        }
        if !store
            .get_run(&id)
            .await?
            .is_some_and(|c| c.state.is_terminal())
        {
            stuck.push(id.to_string());
        }
    }
    if !stuck.is_empty() {
        bail!(
            "run(s) {} did not stop after SIGKILL (supervisor still alive)",
            stuck.join(", ")
        );
    }
    Ok(ids)
}

/// Removes the worktrees of `Aborted` runs and of the runs not picked in a
/// task that is `Picked` or `Merged` (branches are kept); returns how many.
/// Worktrees that are already gone are skipped.
pub async fn clean(paths: &HerdPaths, store: &Store) -> Result<usize> {
    let mut decided = std::collections::HashMap::new();
    for t in store.list_tasks().await? {
        if matches!(t.state, TaskState::Picked | TaskState::Merged) {
            decided.insert(t.id, t.picked_run);
        }
    }
    let mut removed = 0;
    for r in store.list_runs(None).await? {
        let unpicked = r.state.is_terminal()
            && decided
                .get(&r.task)
                .is_some_and(|picked| picked.as_ref() != Some(&r.id));
        if r.state != RunState::Aborted && !unpicked {
            continue;
        }
        let Some(wt) = r.worktree else { continue };
        if !wt.exists() {
            continue;
        }
        herd_git::remove_worktree(&paths.repo, &wt, None)
            .with_context(|| format!("cannot remove worktree {}", wt.display()))?;
        removed += 1;
    }
    Ok(removed)
}
