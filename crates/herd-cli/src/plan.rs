//! `herd plan "<goal>"`: start a planner run that drafts a plan.

use std::fmt::Write as _;

use anyhow::{Result, bail};
use herd_core::config::ProfileKind;
use herd_core::ids::ProfileId;
use herd_core::state::{PlanState, RunState, TaskKind};
use herd_store::{NewTask, Store, TaskRecord};

use crate::dispatch::{dispatch, load_config, waiting_reasons};
use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;
use crate::planner::{planner_prompt, write_plan_file};
use crate::task::{
    open_store, refuse_unusable_profiles, require_main_commit, warn_unignored_worktree_root,
};

/// Refuses review/merge commands on a planner task.
pub(crate) fn refuse_planner(task: &TaskRecord) -> Result<()> {
    if task.kind == TaskKind::Planner {
        let plan = task
            .plan
            .as_ref()
            .map_or_else(|| "<plan>".to_string(), ToString::to_string);
        bail!("{} is a planner task; see herd plan show {plan}", task.id);
    }
    Ok(())
}

/// Creates a plan and its planner task and dispatches it. Returns the text
/// to print.
pub async fn plan_command(paths: &HerdPaths, goal: &str, agent: Option<&str>) -> Result<String> {
    let cfg = load_config(paths)?;
    let Some(id) = agent.or(cfg.routing.planner.as_deref()) else {
        bail!("no planner profile: set routing.planner in herd.toml or pass --agent");
    };
    let id = ProfileId::parse(id)?;
    let Some(profile) = cfg.profiles.get(id.as_str()) else {
        bail!("unknown profile '{id}' (see `herd profile list`)");
    };
    if !matches!(profile.kind, ProfileKind::Claude | ProfileKind::Exec) {
        bail!("planner profile {id} must be of kind claude or exec");
    }
    require_main_commit(paths, &cfg)?;
    warn_unignored_worktree_root(&cfg);
    let store = open_store(paths).await?;
    refuse_unusable_profiles(&store, std::slice::from_ref(&id)).await?;

    let all: Vec<ProfileId> = cfg
        .profiles
        .keys()
        .filter_map(|p| ProfileId::parse(p).ok())
        .collect();
    let plan = store.create_plan(goal, now_ms()).await?;
    let task = store
        .create_task_queued(
            &NewTask {
                title: format!("plan for {plan}"),
                prompt: planner_prompt(goal, &all),
                scope: Vec::new(),
                agents: vec![id.clone()],
                verify: Some(Vec::new()),
                allow_overlap: true,
                kind: TaskKind::Planner,
            },
            Some(&plan),
        )
        .await?;
    store.set_plan_planner(&plan, &task).await?;

    let runs = dispatch(paths, &store).await?;
    let mut out = String::new();
    let mine = runs.iter().find(|r| r.task == task);
    match mine {
        Some(r) if matches!(r.state, RunState::Failed(_)) => {
            // No supervisor will finish this plan: draft it here.
            draft_skeleton(paths, &store, &plan, "planner run failed to start").await?;
            let _ = writeln!(
                out,
                "{plan}  planner {} ({}) failed to start",
                r.id, r.profile
            );
        }
        Some(r) => {
            let _ = writeln!(out, "{plan}  planner {} ({})", r.id, r.profile);
        }
        None => match waiting_reasons(paths, &store).await?.get(&task) {
            Some(why) => {
                let _ = writeln!(out, "{plan}  planner queued: {why}");
            }
            None => {
                // Started meanwhile by another dispatcher.
                for r in store.list_runs(Some(&task)).await? {
                    let _ = writeln!(out, "{plan}  planner {} ({})", r.id, r.profile);
                }
            }
        },
    }
    for r in runs.iter().filter(|r| r.task != task) {
        out.push_str(&crate::dispatch::started_line(r));
    }
    let _ = writeln!(out, "next: herd watch, then herd plan show {plan}");
    Ok(out)
}

async fn draft_skeleton(
    paths: &HerdPaths,
    store: &Store,
    plan: &herd_core::ids::PlanId,
    reason: &str,
) -> Result<()> {
    write_plan_file(paths, plan, &herd_core::plan::skeleton(reason))?;
    store
        .set_plan_state(plan, &[PlanState::Drafting], PlanState::Draft, now_ms())
        .await?;
    Ok(())
}
