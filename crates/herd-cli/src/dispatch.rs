//! Starting queued tasks.
//!
//! `dispatch` is called by `task add`, `merge` (once merged), each supervisor
//! just before it exits, and `herd dispatch`. The choice is made by
//! `schedule::select` inside `Store::claim`, on the claim's own snapshot, so
//! concurrent dispatchers can never start a task twice or exceed the limits.
//! `waiting_reasons` only reads; `herd status` uses it and never starts runs.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use herd_core::config::HerdConfig;
use herd_core::ids::{ProfileId, TaskId};
use herd_core::schedule::{self, ActiveRun, Candidate, Limits, Wait};
use herd_core::state::{FailureKind, RunState};
use herd_store::{RunRecord, Snapshot, Store, TaskRecord};

use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;
use crate::supervisor::spawn_supervisor;

/// `herd.toml`, or the defaults when there is none.
pub(crate) fn load_config(paths: &HerdPaths) -> Result<HerdConfig> {
    if paths.config.exists() {
        HerdConfig::load(&paths.config)
            .with_context(|| format!("cannot load {}", paths.config.display()))
    } else {
        Ok(HerdConfig::default())
    }
}

/// Profiles herd can run now: defined in `herd.toml`, with a usable status
/// row (`exec` profiles also with no row: they have no deny-probe).
pub(crate) fn usable_profiles(snap: &Snapshot, cfg: &HerdConfig, now: i64) -> BTreeSet<ProfileId> {
    cfg.profiles
        .iter()
        .filter_map(|(id, c)| Some((ProfileId::parse(id).ok()?, c.kind)))
        .filter(|(id, kind)| match snap.statuses.get(id) {
            Some((s, _)) => s.usable(now),
            None => *kind == herd_core::config::ProfileKind::Exec,
        })
        .map(|(id, _)| id)
        .collect()
}

fn decide(snap: &Snapshot, cfg: &HerdConfig, now: i64) -> (Vec<TaskId>, Vec<(TaskId, Wait)>) {
    let cands: Vec<Candidate> = snap
        .waiting
        .iter()
        .map(|t| Candidate {
            id: t.id.clone(),
            agents: t.agents.clone(),
            depends_on: t.depends_on.clone(),
            scope: t.scope.clone(),
            allow_overlap: t.allow_overlap,
        })
        .collect();
    select_on(&cands, snap, cfg, now)
}

/// Whether a new run of `task` on `profile` may start now, by the queue's
/// rules (`max_parallel`, `max_concurrent`, usable profile, scope), on the
/// given snapshot; `Err` carries the reason. The task's own other runs count
/// toward the limits but never overlap its scope. Dependencies are not
/// checked: the task has run already.
pub(crate) fn start_check(
    snap: &Snapshot,
    cfg: &HerdConfig,
    now: i64,
    task: &TaskRecord,
    profile: &ProfileId,
) -> Result<(), String> {
    let cand = Candidate {
        id: task.id.clone(),
        agents: vec![profile.clone()],
        depends_on: Vec::new(),
        scope: task.scope.clone(),
        allow_overlap: task.allow_overlap,
    };
    let (started, waits) = select_on(std::slice::from_ref(&cand), snap, cfg, now);
    if started.contains(&task.id) {
        return Ok(());
    }
    Err(waits
        .into_iter()
        .next()
        .map_or_else(|| "not startable".to_string(), |(_, w)| w.to_string()))
}

fn select_on(
    cands: &[Candidate],
    snap: &Snapshot,
    cfg: &HerdConfig,
    now: i64,
) -> (Vec<TaskId>, Vec<(TaskId, Wait)>) {
    let active: Vec<ActiveRun> = snap
        .active
        .iter()
        .map(|(r, t)| ActiveRun {
            task: r.task.clone(),
            profile: r.profile.clone(),
            scope: t.scope.clone(),
            allow_overlap: t.allow_overlap,
        })
        .collect();
    let limits = Limits {
        max_parallel: cfg.project.max_parallel,
        max_concurrent: cfg
            .profiles
            .iter()
            .filter_map(|(id, p)| Some((ProfileId::parse(id).ok()?, p.max_concurrent)))
            .collect(),
    };
    schedule::select(
        cands,
        &snap.merged,
        &active,
        &usable_profiles(snap, cfg, now),
        &limits,
    )
}

/// Starts every waiting task that may run now and spawns a supervisor per new
/// run. Returns the new runs; a run whose supervisor could not be spawned is
/// marked (and returned as) `Failed(Unknown)`, the reason printed to stderr.
pub async fn dispatch(paths: &HerdPaths, store: &Store) -> Result<Vec<RunRecord>> {
    let cfg = load_config(paths)?;
    // A dead supervisor's run would hold its slot forever.
    crate::lifecycle::reap(paths, store, now_ms()).await?;
    let now = now_ms();
    let mut runs = store.claim(|s| decide(s, &cfg, now).0).await?;
    spawn_runs(paths, store, &mut runs).await;
    Ok(runs)
}

/// Spawns a supervisor per new run. A run whose supervisor could not be
/// spawned is marked (and updated in `runs` as) `Failed(Unknown)`, the reason
/// printed to stderr.
pub(crate) async fn spawn_runs(paths: &HerdPaths, store: &Store, runs: &mut [RunRecord]) {
    for run in runs {
        match spawn_supervisor(paths, &run.id) {
            Ok(pid) => {
                // Recorded now (the supervisor writes the same value) so a
                // supervisor that dies before registering is detected sooner.
                if let Ok(pid) = i32::try_from(pid) {
                    let _ = store
                        .set_supervisor(&run.id, pid, crate::boot::current_boot_id())
                        .await;
                }
            }
            Err(e) => {
                eprintln!("herd: cannot start supervisor for {}: {e:#}", run.id);
                let failed = RunState::Failed(FailureKind::Unknown);
                if let Err(e) = store.set_run_state(&run.id, &failed).await {
                    eprintln!("herd: cannot mark {} failed: {e}", run.id);
                }
                run.state = failed;
            }
        }
    }
}

/// Why each waiting task is not running, from a read-only snapshot. Tasks that
/// could start now, and legacy tasks without agents, have no entry.
pub async fn waiting_reasons(paths: &HerdPaths, store: &Store) -> Result<BTreeMap<TaskId, String>> {
    let cfg = load_config(paths)?;
    let snap = store.snapshot().await?;
    let (_, waits) = decide(&snap, &cfg, now_ms());
    Ok(waits.into_iter().map(|(t, w)| (t, w.to_string())).collect())
}

/// `herd dispatch`.
pub async fn dispatch_command(paths: &HerdPaths) -> Result<String> {
    let store = crate::task::open_store(paths).await?;
    let runs = dispatch(paths, &store).await?;
    let mut out = String::new();
    for r in &runs {
        out.push_str(&started_line(r));
    }
    if runs.is_empty() {
        out.push_str("nothing to start\n");
    }
    let mut waits: Vec<_> = waiting_reasons(paths, &store).await?.into_iter().collect();
    // Queue order (`task-10` after `task-9`), not string order.
    waits.sort_by(|(a, _), (b, _)| {
        (a.as_str().len(), a.as_str()).cmp(&(b.as_str().len(), b.as_str()))
    });
    for (t, why) in waits {
        out.push_str(&format!("{t}  {why}\n"));
    }
    Ok(out)
}

/// `started <run> (<profile>)`, or `… failed to start` for a spawn failure.
pub(crate) fn started_line(r: &RunRecord) -> String {
    if matches!(r.state, RunState::Failed(_)) {
        format!("{} ({}) failed to start\n", r.id, r.profile)
    } else {
        format!("started {} ({})\n", r.id, r.profile)
    }
}
