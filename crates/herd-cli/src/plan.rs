//! `herd plan "<goal>"`: start a planner run that drafts a plan.

use std::fmt::Write as _;

use anyhow::{Result, bail};
use herd_core::config::{HerdConfig, ProfileKind};
use herd_core::ids::{PlanId, ProfileId};
use herd_core::plan::{PlannedTaskSpec, foreign_verify, parse_plan};
use herd_core::state::{PlanState, RunState, TaskKind};
use herd_store::{NewTask, PlanRecord, PlannedTask, Store, StoreError, TaskRecord};

use crate::dispatch::{dispatch, load_config, waiting_reasons};
use crate::inbox::sanitise;
use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;
use crate::planner::{plan_path, planner_prompt, write_plan_file};
use crate::task::{
    open_existing_store, open_store, refuse_unusable_profiles, require_main_commit, task_state_str,
    unusable_profile_error, warn_unignored_worktree_root,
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

    // Only kinds `plan approve` accepts; the others would be rejected later.
    let all: Vec<ProfileId> = cfg
        .profiles
        .iter()
        .filter(|(_, p)| matches!(p.kind, ProfileKind::Claude | ProfileKind::Exec))
        .filter_map(|(id, _)| ProfileId::parse(id).ok())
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

/// Loads a plan or fails with `unknown plan <id>`; no state is created.
async fn load_plan(paths: &HerdPaths, plan: &str) -> Result<(Store, PlanRecord)> {
    let id = PlanId::parse(plan)?;
    if let Some(store) = open_existing_store(paths).await?
        && let Some(rec) = store.get_plan(&id).await?
    {
        return Ok((store, rec));
    }
    bail!("unknown plan {plan}");
}

/// The plan file's tasks, or the list of everything wrong with it.
fn read_plan_file(
    paths: &HerdPaths,
    plan: &PlanId,
    cfg: &HerdConfig,
) -> Result<Result<Vec<PlannedTaskSpec>, Vec<String>>> {
    let path = plan_path(paths, plan);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("plan file {} is missing", path.display())
        }
        Err(e) => bail!("cannot read plan file {}: {e}", path.display()),
    };
    Ok(parse_plan(&text, cfg))
}

fn invalid_text(errors: &[String]) -> String {
    let mut out = String::from("invalid:\n");
    for e in errors {
        let _ = writeln!(out, "  {}", sanitise(e));
    }
    out
}

/// The validation part of `plan show` / `plan edit`; also whether it is valid.
fn validation_text(paths: &HerdPaths, plan: &PlanId, cfg: &HerdConfig) -> Result<(String, bool)> {
    Ok(match read_plan_file(paths, plan, cfg)? {
        Ok(tasks) => {
            let mut out = format!("valid: {} task(s)\n", tasks.len());
            for t in &tasks {
                let agents: Vec<&str> = t.agents.iter().map(ProfileId::as_str).collect();
                let deps = if t.depends_on.is_empty() {
                    "-".to_string()
                } else {
                    sanitise(&t.depends_on.join(", "))
                };
                let _ = writeln!(
                    out,
                    "  {}  [{}]  depends on: {deps}  {}",
                    sanitise(&t.id),
                    sanitise(&agents.join(", ")),
                    sanitise(&t.title)
                );
            }
            (out, true)
        }
        Err(errors) => (invalid_text(&errors), false),
    })
}

fn plan_header(paths: &HerdPaths, p: &PlanRecord) -> String {
    format!(
        "{}  {}  {}\nfile: {}\n",
        p.id,
        p.state.as_str(),
        sanitise(&p.goal),
        plan_path(paths, &p.id).display()
    )
}

/// `herd plan show <plan>`; read-only.
pub async fn plan_show(paths: &HerdPaths, plan: &str) -> Result<String> {
    let (store, rec) = load_plan(paths, plan).await?;
    let mut out = plan_header(paths, &rec);
    match rec.state {
        PlanState::Drafting => {
            let planner = rec
                .planner_task
                .as_ref()
                .map_or_else(|| "?".to_string(), ToString::to_string);
            let _ = writeln!(out, "drafting: planner {planner}");
        }
        PlanState::Draft => {
            let cfg = load_config(paths)?;
            out.push_str(&validation_text(paths, &rec.id, &cfg)?.0);
        }
        PlanState::Approved => {
            for t in store.list_tasks().await? {
                if t.plan.as_ref() == Some(&rec.id)
                    && let Some(local) = &t.plan_task
                {
                    let _ = writeln!(
                        out,
                        "  {} -> {}  {}",
                        sanitise(local),
                        t.id,
                        task_state_str(t.state)
                    );
                }
            }
        }
        PlanState::Rejected => {}
    }
    Ok(out)
}

fn require_draft(rec: &PlanRecord, verb: &str) -> Result<()> {
    if rec.state != PlanState::Draft {
        bail!(
            "plan {} is {}; only draft plans can be {verb}",
            rec.id,
            rec.state.as_str()
        );
    }
    Ok(())
}

/// `herd plan edit <plan>`: runs the editor, then validates like `show`.
/// Returns the text to print and the exit code (1 when the file is invalid).
pub async fn plan_edit(paths: &HerdPaths, plan: &str) -> Result<(String, i32)> {
    let (_store, rec) = load_plan(paths, plan).await?;
    require_draft(&rec, "edited")?;
    let file = plan_path(paths, &rec.id);
    if !file.exists() {
        bail!("plan file {} is missing", file.display());
    }
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_string());
    // $0 is deliberately unquoted so "code -w" word-splits into a command.
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg("$0 \"$1\"")
        .arg(&editor)
        .arg(&file)
        .status()?;
    if !status.success() {
        bail!("editor exited with {status}");
    }
    let cfg = load_config(paths)?;
    let (out, ok) = validation_text(paths, &rec.id, &cfg)?;
    Ok((out, i32::from(!ok)))
}

fn stdin_is_tty() -> bool {
    // SAFETY: isatty has no preconditions.
    let tty = unsafe { libc::isatty(0) };
    tty == 1
}

/// Asks on stderr and reads one line from stdin; only `y` / `yes` accept.
fn confirm(prompt: &str) -> Result<bool> {
    use std::io::Write as _;
    let mut err = std::io::stderr();
    err.write_all(prompt.as_bytes())?;
    err.flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let a = line.trim().to_ascii_lowercase();
    Ok(a == "y" || a == "yes")
}

/// `herd plan approve <plan> [--yes]`: creates the plan's tasks and
/// dispatches the ones that may start. Returns the text to print.
pub async fn plan_approve(paths: &HerdPaths, plan: &str, yes: bool) -> Result<String> {
    if std::env::var_os("HERD_RUN_ID").is_some() {
        bail!("refusing to approve a plan from inside an agent run");
    }
    let (store, rec) = load_plan(paths, plan).await?;
    require_draft(&rec, "approved")?;
    let cfg = load_config(paths)?;
    let specs = match read_plan_file(paths, &rec.id, &cfg)? {
        Ok(s) => s,
        Err(errors) => bail!("{}", invalid_text(&errors).trim_end()),
    };

    // The profiles must be usable now, as `task add` requires.
    let mut errors = Vec::new();
    let mut seen: Vec<&ProfileId> = Vec::new();
    for p in specs.iter().flat_map(|t| &t.agents) {
        if !seen.contains(&p) {
            seen.push(p);
            if let Some(e) = unusable_profile_error(&store, p).await? {
                errors.push(e);
            }
        }
    }
    if !errors.is_empty() {
        bail!("{}", invalid_text(&errors).trim_end());
    }

    let foreign = foreign_verify(&specs, &cfg);
    if !foreign.is_empty() {
        println!("Verify commands from the plan that are not in herd.toml:");
        for (task, cmd) in &foreign {
            println!("  {}: {}", sanitise(task), sanitise(cmd));
        }
        if !yes {
            if !stdin_is_tty() {
                bail!("refusing to approve plan verify commands without confirmation; pass --yes");
            }
            if !confirm("Allow these commands to run as verify? [y/N] ")? {
                return Ok(format!("plan {} not approved\n", rec.id));
            }
        }
    }

    let planned: Vec<PlannedTask> = specs
        .into_iter()
        .map(|t| PlannedTask {
            local_id: t.id,
            task: NewTask {
                title: t.title,
                prompt: t.prompt,
                scope: t.scope,
                agents: t.agents,
                verify: t.verify,
                allow_overlap: t.allow_overlap,
                kind: TaskKind::Work,
            },
            depends_on: t.depends_on,
        })
        .collect();
    let ids = match store.approve_plan(&rec.id, &planned, now_ms()).await {
        Ok(ids) => ids,
        Err(StoreError::InvalidPlanState(s)) => {
            bail!(
                "plan {} is {}; only draft plans can be approved",
                rec.id,
                s.as_str()
            )
        }
        Err(e) => return Err(e.into()),
    };
    let mut out = String::new();
    for (local, task) in &ids {
        let _ = writeln!(out, "{} -> {task}", sanitise(local));
    }
    for r in dispatch(paths, &store).await? {
        out.push_str(&crate::dispatch::started_line(&r));
    }
    Ok(out)
}

/// `herd plan reject <plan>`.
pub async fn plan_reject(paths: &HerdPaths, plan: &str) -> Result<String> {
    let (store, rec) = load_plan(paths, plan).await?;
    if rec.state == PlanState::Drafting {
        let planner = rec
            .planner_task
            .as_ref()
            .map_or_else(|| "<planner task>".to_string(), ToString::to_string);
        bail!(
            "plan {} is still being drafted; herd abort {planner} first",
            rec.id
        );
    }
    require_draft(&rec, "rejected")?;
    match store
        .set_plan_state(&rec.id, &[PlanState::Draft], PlanState::Rejected, now_ms())
        .await
    {
        Ok(()) => Ok(format!("rejected {}\n", rec.id)),
        Err(StoreError::InvalidPlanState(s)) => bail!(
            "plan {} is {}; only draft plans can be rejected",
            rec.id,
            s.as_str()
        ),
        Err(e) => Err(e.into()),
    }
}
