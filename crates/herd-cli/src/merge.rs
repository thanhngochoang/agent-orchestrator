//! `herd merge`: the one place herd changes the user's main branch.
//!
//! Rebase the picked run's branch onto main, verify the result, ask the user,
//! then fast-forward main. Every failure before the fast-forward leaves main
//! and the main working tree untouched and the task `Picked`.

use std::io::{BufRead as _, IsTerminal as _, Write as _};

use anyhow::{Context, Result, anyhow, bail};
use herd_core::config::MergeStrategy;
use herd_core::env::agent_env;
use herd_core::ids::TaskId;
use herd_core::state::TaskState;
use herd_git::RebaseOutcome;

use crate::inbox::sanitise;
use crate::paths::HerdPaths;
use crate::supervisor::{base_env, task_verify};
use crate::task::open_existing_store;

pub const VERIFY_MERGE_JSON: &str = "verify-merge.json";
/// Directory (inside the run dir) for the logs of the post-rebase verify, so
/// they do not overwrite the run's own `verify-<n>.log`.
const VERIFY_MERGE_LOGS: &str = "verify-merge";

fn strategy_name(s: MergeStrategy) -> &'static str {
    match s {
        MergeStrategy::Rebase => "rebase",
        MergeStrategy::Merge => "merge",
        MergeStrategy::Squash => "squash",
        MergeStrategy::Pr => "pr",
    }
}

/// How the user is asked before main moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    /// `--yes`: do not ask.
    Yes,
    /// Ask `[y/N]` on stderr and read the answer from stdin (a terminal).
    Ask,
    /// No `--yes` and stdin is not a terminal: refuse.
    Refuse,
}

impl Confirm {
    pub fn from_env(yes: bool) -> Self {
        if yes {
            Self::Yes
        } else if std::io::stdin().is_terminal() {
            Self::Ask
        } else {
            Self::Refuse
        }
    }
}

fn ask_on_terminal(question: &str) -> Result<bool> {
    eprint!("{question}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

const NO_CONFIRMATION: &str = "refusing to merge without confirmation; pass --yes";

/// Merges the picked run of `task` into the main branch. Returns the lines to print.
pub async fn merge(paths: &HerdPaths, task: &str, confirm: Confirm) -> Result<String> {
    if std::env::var_os("HERD_RUN_ID").is_some() {
        bail!("refusing to merge from inside an agent (HERD_RUN_ID is set)");
    }
    let no_such = || anyhow!("no such task {task}");
    let id = TaskId::parse(task).map_err(|_| no_such())?;
    let store = open_existing_store(paths).await?.ok_or_else(no_such)?;
    let rec = store.get_task(&id).await?.ok_or_else(no_such)?;
    crate::plan::refuse_planner(&rec)?;
    if rec.state != TaskState::Picked {
        bail!(
            "task {task} is {}; only a picked task can be merged (herd pick {task} <agent>)",
            format!("{:?}", rec.state).to_lowercase()
        );
    }
    let cfg = crate::dispatch::load_config(paths)?;
    if cfg.merge.strategy != MergeStrategy::Rebase {
        bail!(
            "merge strategy \"{}\" is not implemented yet",
            strategy_name(cfg.merge.strategy)
        );
    }
    // Fail fast: a run that cannot ask must not rebase or verify first.
    if confirm == Confirm::Refuse {
        bail!(NO_CONFIRMATION);
    }

    let run_id = rec
        .picked_run
        .clone()
        .ok_or_else(|| anyhow!("task {task} is picked but records no run"))?;
    let run = store
        .get_run(&run_id)
        .await?
        .ok_or_else(|| anyhow!("picked run {run_id} does not exist"))?;
    let (Some(wt), Some(branch)) = (run.worktree.clone(), run.branch.clone()) else {
        bail!("run {run_id} has no worktree");
    };
    // herd's git calls use the worktree's git dir as found from the main
    // repo, never the agent-writable `.git` pointer inside the worktree.
    let tree = herd_git::run_tree(&paths.repo, &wt, &branch)
        .map_err(|e| anyhow!("worktree of {run_id} is gone ({}): {e}", wt.display()))?;
    let main = cfg.project.main_branch.as_str();
    let main_ref = format!("refs/heads/{main}");

    // 2. Changes made in the worktree after the run ended (by the user, or
    //    left behind by verify): listed, then committed.
    let manual = herd_git::changed_paths(&tree).context("cannot list changes in the worktree")?;
    if !manual.is_empty() {
        let mut list = format!(
            "{} manually changed file(s) in {} will be committed:\n",
            manual.len(),
            sanitise(&wt.display().to_string())
        );
        for p in &manual {
            list.push_str(&format!("  {}\n", sanitise(p)));
        }
        print!("{list}");
        std::io::stdout().flush()?;
    }
    let msg = format!(
        "herd: {} ({task}, {}) — manual changes",
        rec.title, run.profile
    );
    herd_git::commit_all(&tree, &msg).context("cannot commit manual changes in the worktree")?;

    // 3. Rebase herd's branch (never main) onto main.
    match herd_git::rebase(&tree, &main_ref)
        .with_context(|| format!("cannot rebase onto {main}"))?
    {
        RebaseOutcome::Conflict(files) => {
            store.set_task_conflict(&id, true).await?;
            bail!(
                "rebase onto {main} conflicts in: {}; task stays Picked",
                sanitise(&files)
            );
        }
        RebaseOutcome::Done => store.set_task_conflict(&id, false).await?,
    }

    // 4. Verify what would land on main.
    let dir = paths.runs.join(run_id.as_str());
    let log_dir = dir.join(VERIFY_MERGE_LOGS);
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("cannot create {}", log_dir.display()))?;
    let env = agent_env(&base_env(), &[("HERD_RUN_ID".into(), run_id.to_string())]);
    let verify = task_verify(&rec, &cfg.verify);
    let report = herd_verify::run_verify(
        &wt,
        &verify.commands,
        verify.timeout,
        &env,
        &log_dir,
        || false,
    )
    .await;
    let report_path = dir.join(VERIFY_MERGE_JSON);
    herd_verify::write_report(&report_path, &report)
        .with_context(|| format!("cannot write {}", report_path.display()))?;
    if report.passed == Some(false) {
        bail!("verify failed after rebase; task stays Picked");
    }

    // 5. Confirm.
    let head = herd_git::branch_head(&paths.repo, &branch)?;
    let sha7 = &head[..head.len().min(7)];
    let n = herd_git::count_commits(&paths.repo, main, &branch)?;
    if confirm == Confirm::Ask {
        let k = manual.len();
        let question = if k > 0 {
            format!(
                "Fast-forward {main} to {sha7} ({n} commit(s) from {branch}, including {k} \
                 manually changed file(s) listed above)? [y/N] "
            )
        } else {
            format!("Fast-forward {main} to {sha7} ({n} commit(s) from {branch})? [y/N] ")
        };
        if !ask_on_terminal(&question)? {
            return Ok(format!("not merged; {task} stays Picked\n"));
        }
    }

    // 6. Move main.
    // Exactly the commit the user confirmed (the branch must not have moved).
    herd_git::fast_forward(&paths.repo, main, &branch, &head)
        .with_context(|| format!("cannot fast-forward {main}; task stays Picked"))?;
    store.set_task_merged(&id).await?;
    store.set_task_conflict(&id, false).await?;
    let mut out = format!("merged {task}: {main} is now at {sha7} ({n} commit(s))\n");

    // 7. Clean up herd's branch; main has already moved, so only warn.
    if cfg.merge.delete_branch_after_merge {
        let cleanup = herd_git::remove_worktree(&paths.repo, &wt, None)
            .and_then(|()| herd_git::delete_branch(&paths.repo, &branch));
        match cleanup {
            Ok(()) => out.push_str(&format!("deleted worktree and branch {branch}\n")),
            Err(e) => eprintln!("warning: cannot remove worktree/branch {branch}: {e}"),
        }
    }

    // 8. Tasks waiting for this one (or for capacity) may start now. main
    //    has moved; a failure here is only a warning.
    match crate::dispatch::dispatch(paths, &store).await {
        Ok(runs) => {
            for r in &runs {
                out.push_str(&crate::dispatch::started_line(r));
            }
        }
        Err(e) => eprintln!("warning: cannot start queued tasks: {e:#}"),
    }
    Ok(out)
}
