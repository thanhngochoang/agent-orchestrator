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
    if cfg.merge.strategy == MergeStrategy::Pr {
        return merge_pr(paths, &store, &cfg, &rec, confirm).await;
    }
    // Fail fast: a run that cannot ask must not rebase or verify first.
    if confirm == Confirm::Refuse {
        bail!(NO_CONFIRMATION);
    }

    let (run, wt, branch, tree) = picked_run_tree(paths, &store, &rec).await?;
    let run_id = run.id.clone();
    let main = cfg.project.main_branch.as_str();

    // 2. Changes made in the worktree after the run ended.
    let manual = commit_manual_changes(&tree, &wt, &rec.title, task, run.profile.as_str())?;

    if cfg.merge.strategy != MergeStrategy::Rebase {
        return merge_candidate(
            paths, &store, &cfg, &rec, &run, &wt, &branch, manual, confirm,
        )
        .await;
    }

    // 3. Rebase herd's branch (never main) onto main.
    rebase_onto_main(&store, &id, &tree, main).await?;

    // 4. Verify what would land on main.
    if !verify_merge(paths, &cfg, &rec, &run_id, &wt).await? {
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
    let out = format!("merged {task}: {main} is now at {sha7} ({n} commit(s))\n");

    finish(paths, &store, &cfg, &wt, &branch, out).await
}

/// The picked run, its worktree and branch, and herd's git handle on it.
async fn picked_run_tree(
    paths: &HerdPaths,
    store: &herd_store::Store,
    rec: &herd_store::TaskRecord,
) -> Result<(
    herd_store::RunRecord,
    std::path::PathBuf,
    String,
    herd_git::RunTree,
)> {
    let task = rec.id.as_str();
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
    Ok((run, wt, branch, tree))
}

/// Rebases herd's branch (never main) onto `main`; a conflict is recorded on
/// the task and fails the merge.
async fn rebase_onto_main(
    store: &herd_store::Store,
    id: &TaskId,
    tree: &herd_git::RunTree,
    main: &str,
) -> Result<()> {
    let main_ref = format!("refs/heads/{main}");
    match herd_git::rebase(tree, &main_ref).with_context(|| format!("cannot rebase onto {main}"))? {
        RebaseOutcome::Conflict(files) => {
            store.set_task_conflict(id, true).await?;
            bail!(
                "rebase onto {main} conflicts in: {}; task stays Picked",
                sanitise(&files)
            );
        }
        RebaseOutcome::Done => store.set_task_conflict(id, false).await?,
    }
    Ok(())
}

fn gh(repo: &std::path::Path, args: &[&str]) -> Result<std::process::Output> {
    let timeout = herd_git::command_timeout();
    let mut cmd = std::process::Command::new("gh");
    cmd.args(args).current_dir(repo);
    herd_git::proc::output_with_timeout(&mut cmd, timeout).map_err(|e| match e {
        herd_git::proc::RunError::TimedOut => anyhow!(
            "gh {} timed out after {} s",
            sanitise(&args.join(" ")),
            timeout.as_secs()
        ),
        herd_git::proc::RunError::NeedsTerminal => anyhow!(
            "gh {} needs terminal input; run it yourself",
            sanitise(&args.join(" "))
        ),
        herd_git::proc::RunError::Io(e) => anyhow!(
            "cannot run gh: {}; install GitHub CLI or use another merge.strategy",
            sanitise(&e.to_string())
        ),
    })
}

/// The line printed when herd stops tracking an open pull request.
pub(crate) fn open_pr_note(url: &str) -> String {
    format!(
        "note: pull request {} is still open; close it on GitHub if you no longer need it\n",
        sanitise(url)
    )
}

fn gh_text(o: &std::process::Output) -> String {
    let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
    t.push_str(&String::from_utf8_lossy(&o.stderr));
    sanitise(t.trim())
}

/// `strategy = "pr"`: push herd's rebased branch and open (or update) a pull
/// request; the task stays `Picked` until the PR is seen merged.
async fn merge_pr(
    paths: &HerdPaths,
    store: &herd_store::Store,
    cfg: &herd_core::config::HerdConfig,
    rec: &herd_store::TaskRecord,
    confirm: Confirm,
) -> Result<String> {
    let task = rec.id.as_str();
    let main = cfg.project.main_branch.as_str();
    let remote = cfg.merge.remote.as_str();

    // 1. An earlier pull request: record it if merged, drop it if closed.
    if let Some(url) = rec.pr_url.as_deref() {
        let surl = sanitise(url);
        let cannot = |d: String| anyhow!("cannot read pull request {surl}: {d}; task stays Picked");
        let o = gh(
            &paths.repo,
            &["pr", "view", url, "--json", "state,mergeCommit"],
        )?;
        if !o.status.success() {
            return Err(cannot(gh_text(&o)));
        }
        let v: serde_json::Value =
            serde_json::from_slice(&o.stdout).map_err(|e| cannot(sanitise(&e.to_string())))?;
        match v.get("state").and_then(|s| s.as_str()) {
            Some("OPEN") => {}
            Some("CLOSED") => {
                store.set_task_pr_url(&rec.id, None).await?;
                bail!(
                    "pull request {surl} was closed without merging; task stays Picked \
                     (the next herd merge opens a new one)"
                );
            }
            Some("MERGED") => {
                let oid = v
                    .pointer("/mergeCommit/oid")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(|| cannot("no merge commit in the answer".into()))?;
                let sha7 = &oid[..oid.len().min(7)];
                // An unknown commit means the local main has not got it yet.
                if !herd_git::is_ancestor(&paths.repo, oid, main).unwrap_or(false) {
                    bail!(
                        "pull request {surl} is merged but {main} does not contain {sha7} yet; \
                         update {main} (git pull) and run herd merge {task} again"
                    );
                }
                store.set_task_merged(&rec.id).await?;
                store.set_task_conflict(&rec.id, false).await?;
                let out = format!("merged {task} via {surl}: {main} contains {sha7}\n");
                let run = match rec.picked_run.as_ref() {
                    Some(r) => store.get_run(r).await?,
                    None => None,
                };
                return match run.and_then(|r| r.worktree.zip(r.branch)) {
                    Some((wt, branch)) => {
                        finish_recorded(paths, store, cfg, &wt, &branch, out).await
                    }
                    None => Ok(out),
                };
            }
            other => {
                return Err(cannot(format!(
                    "unexpected state {}",
                    sanitise(&format!("{other:?}"))
                )));
            }
        }
    }

    // Everything below pushes: it needs a confirmation.
    if confirm == Confirm::Refuse {
        bail!(NO_CONFIRMATION);
    }
    let (run, wt, branch, tree) = picked_run_tree(paths, store, rec).await?;

    // 2. Manual changes, rebase onto the local main, verify.
    let manual = commit_manual_changes(&tree, &wt, &rec.title, task, run.profile.as_str())?;
    rebase_onto_main(store, &rec.id, &tree, main).await?;
    if !verify_merge(paths, cfg, rec, &run.id, &wt).await? {
        bail!("verify failed after rebase; task stays Picked");
    }

    // 3. Confirm, then push.
    let question = match rec.pr_url.as_deref() {
        None => format!("Push {branch} to {remote} and open a pull request into {main}? [y/N] "),
        Some(url) => format!(
            "Push {branch} to {remote} (updates {})? [y/N] ",
            sanitise(url)
        ),
    };
    if !confirm_question(confirm, &question, manual.len())? {
        return Ok(format!("not merged; {task} stays Picked\n"));
    }
    herd_git::push_branch(&paths.repo, remote, &branch).map_err(|e| {
        anyhow!(
            "cannot push {branch} to {remote}: {}; task stays Picked",
            sanitise(&e.to_string())
        )
    })?;

    // 4. Open the pull request, or report the update.
    if let Some(url) = rec.pr_url.as_deref() {
        return Ok(format!("pushed {branch}; pull request {}\n", sanitise(url)));
    }
    let n = task_verify(rec, &cfg.verify).commands.len();
    let verify_line = if n == 0 {
        "Verify: no commands configured.".to_string()
    } else {
        format!("Verify after rebase onto {main}: passed ({n} command(s)).")
    };
    let body = format!(
        "Opened by herd for task {task} (agent {}).\n\n{verify_line}",
        run.profile
    );
    let o = gh(
        &paths.repo,
        &[
            "pr", "create", "--base", main, "--head", &branch, "--title", &rec.title, "--body",
            &body,
        ],
    )?;
    let stdout = String::from_utf8_lossy(&o.stdout);
    let url = stdout
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .filter(|l| o.status.success() && l.starts_with("https://"));
    let Some(url) = url else {
        let failure = format!("gh pr create printed no URL: {}", gh_text(&o));
        // An open PR for this branch (a re-run after a lost reply) is reused.
        let listed = gh(
            &paths.repo,
            &[
                "pr", "list", "--head", &branch, "--base", main, "--state", "open", "--json",
                "url", "--jq", ".[0].url",
            ],
        );
        let listed = match listed {
            Ok(l) if l.status.success() => Some(l),
            Ok(l) => {
                eprintln!(
                    "warning: cannot look up an open pull request for {}: {}",
                    sanitise(&branch),
                    gh_text(&l)
                );
                None
            }
            Err(e) => {
                eprintln!(
                    "warning: cannot look up an open pull request for {}: {}",
                    sanitise(&branch),
                    sanitise(&format!("{e:#}"))
                );
                None
            }
        };
        let existing = listed.and_then(|l| {
            String::from_utf8_lossy(&l.stdout)
                .lines()
                .map(str::trim)
                .find(|x| !x.is_empty())
                .filter(|x| x.starts_with("https://"))
                .map(str::to_string)
        });
        let Some(url) = existing else {
            bail!("{failure}");
        };
        store.set_task_pr_url(&rec.id, Some(&url)).await?;
        return Ok(format!(
            "found open pull request {}; recorded it\n",
            sanitise(&url)
        ));
    };
    store.set_task_pr_url(&rec.id, Some(url)).await?;
    Ok(format!("opened {}\n", sanitise(url)))
}

/// Lists, then commits, changes made in the worktree after the run ended (by
/// the user, or left behind by verify). Returns the changed paths.
fn commit_manual_changes(
    tree: &herd_git::RunTree,
    wt: &std::path::Path,
    title: &str,
    task: &str,
    profile: &str,
) -> Result<Vec<String>> {
    let manual = herd_git::changed_paths(tree).context("cannot list changes in the worktree")?;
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
    let msg = format!("herd: {title} ({task}, {profile}) — manual changes");
    herd_git::commit_all(tree, &msg).context("cannot commit manual changes in the worktree")?;
    Ok(manual)
}

/// Runs the verify commands in `dir` (a tree that is what would land on main)
/// and writes `verify-merge.json`. Returns whether verify did not fail.
async fn verify_merge(
    paths: &HerdPaths,
    cfg: &herd_core::config::HerdConfig,
    rec: &herd_store::TaskRecord,
    run_id: &herd_core::ids::RunId,
    dir: &std::path::Path,
) -> Result<bool> {
    let run_dir = paths.runs.join(run_id.as_str());
    let log_dir = run_dir.join(VERIFY_MERGE_LOGS);
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("cannot create {}", log_dir.display()))?;
    let env = agent_env(&base_env(), &[("HERD_RUN_ID".into(), run_id.to_string())]);
    let verify = task_verify(rec, &cfg.verify);
    let report = herd_verify::run_verify(
        dir,
        &verify.commands,
        verify.timeout,
        &env,
        &log_dir,
        || false,
    )
    .await;
    let report_path = run_dir.join(VERIFY_MERGE_JSON);
    herd_verify::write_report(&report_path, &report)
        .with_context(|| format!("cannot write {}", report_path.display()))?;
    Ok(report.passed != Some(false))
}

/// The `[y/N]` question: `Ok(true)` to go on. `Yes` never asks; `Refuse` is
/// turned away earlier, but still refuses here.
fn confirm_question(confirm: Confirm, question: &str, manual: usize) -> Result<bool> {
    match confirm {
        Confirm::Yes => Ok(true),
        Confirm::Refuse => bail!(NO_CONFIRMATION),
        Confirm::Ask => {
            let q = if manual > 0 {
                let base = question.strip_suffix("? [y/N] ").unwrap_or(question);
                format!("{base}, including {manual} manually changed file(s) listed above? [y/N] ")
            } else {
                question.to_string()
            };
            ask_on_terminal(&q)
        }
    }
}

/// `merge` and `squash`: build the candidate commit from `git merge-tree`
/// without touching any worktree, verify it in a temporary detached worktree,
/// ask, then fast-forward main to exactly that commit.
#[allow(clippy::too_many_arguments)]
async fn merge_candidate(
    paths: &HerdPaths,
    store: &herd_store::Store,
    cfg: &herd_core::config::HerdConfig,
    rec: &herd_store::TaskRecord,
    run: &herd_store::RunRecord,
    wt: &std::path::Path,
    branch: &str,
    manual: Vec<String>,
    confirm: Confirm,
) -> Result<String> {
    let strategy = cfg.merge.strategy;
    let main = cfg.project.main_branch.as_str();
    let task = rec.id.as_str();
    let main_sha = herd_git::branch_head(&paths.repo, main)?;
    let branch_sha = herd_git::branch_head(&paths.repo, branch)?;
    let n = herd_git::count_commits(&paths.repo, main, branch)?;

    let tree_oid = match herd_git::merge_tree(&paths.repo, main, branch)
        .with_context(|| format!("cannot merge {branch} into {main}"))?
    {
        herd_git::MergeTreeOutcome::Conflict(files) => {
            store.set_task_conflict(&rec.id, true).await?;
            bail!(
                "merge of {branch} into {main} conflicts in: {}; task stays Picked",
                sanitise(&files)
            );
        }
        herd_git::MergeTreeOutcome::Clean(t) => {
            store.set_task_conflict(&rec.id, false).await?;
            t
        }
    };
    let (parents, message): (Vec<&str>, String) = if strategy == MergeStrategy::Merge {
        (
            vec![main_sha.as_str(), branch_sha.as_str()],
            format!("herd: merge {} ({task}, {})", rec.title, run.profile),
        )
    } else {
        (
            vec![main_sha.as_str()],
            format!(
                "herd: {} ({task}, {})\n\nSquashed {n} commit(s) from {branch}.",
                rec.title, run.profile
            ),
        )
    };
    let candidate = herd_git::commit_tree(&paths.repo, &tree_oid, &parents, &message)
        .context("cannot create the merge commit")?;
    let sha7 = &candidate[..candidate.len().min(7)];

    // Verify the candidate in a temporary worktree, removed in every case.
    let tmp = paths
        .repo
        .join(&cfg.project.worktree_root)
        .join(format!(".merge-{task}"));
    herd_git::add_detached_worktree(&paths.repo, &tmp, &candidate)
        .context("cannot create the temporary verify worktree")?;
    let verified = verify_merge(paths, cfg, rec, &run.id, &tmp).await;
    let removed = herd_git::remove_worktree(&paths.repo, &tmp, None);
    let verified = verified?;
    if let Err(e) = removed {
        eprintln!(
            "warning: cannot remove {}: {}",
            sanitise(&tmp.display().to_string()),
            sanitise(&e.to_string())
        );
    }
    if !verified {
        bail!("verify failed after merge; task stays Picked");
    }

    let question = if strategy == MergeStrategy::Merge {
        format!("Merge {branch} into {main} as {sha7} (merge commit over {n} commit(s))? [y/N] ")
    } else {
        format!("Squash {n} commit(s) from {branch} onto {main} as {sha7}? [y/N] ")
    };
    if !confirm_question(confirm, &question, manual.len())? {
        return Ok(format!("not merged; {task} stays Picked\n"));
    }

    if herd_git::branch_head(&paths.repo, branch)? != branch_sha {
        bail!("branch {branch} moved since confirmation; task stays Picked");
    }
    herd_git::fast_forward_to(&paths.repo, main, &candidate)
        .with_context(|| format!("cannot fast-forward {main}; task stays Picked"))?;
    store.set_task_merged(&rec.id).await?;
    store.set_task_conflict(&rec.id, false).await?;
    let out = format!(
        "merged {task}: {main} is now at {sha7} ({})\n",
        strategy_name(strategy)
    );
    finish(paths, store, cfg, wt, branch, out).await
}

/// After a pull request was found merged: like `finish`, but the worktree and branch are
/// kept when they hold work that is not on main (uncommitted changes or commits made
/// after the PR was opened), since nothing has merged or committed them.
async fn finish_recorded(
    paths: &HerdPaths,
    store: &herd_store::Store,
    cfg: &herd_core::config::HerdConfig,
    wt: &std::path::Path,
    branch: &str,
    out: String,
) -> Result<String> {
    let main = cfg.project.main_branch.as_str();
    let head = herd_git::branch_head(&paths.repo, branch);
    if !wt.exists() && matches!(head, Err(herd_git::GitError::UnknownRev(_))) {
        // Worktree and branch are both gone: nothing to keep or delete.
        herd_git::remove_worktree(&paths.repo, wt, None).unwrap_or_else(|e| {
            eprintln!(
                "warning: cannot prune worktrees: {}",
                sanitise(&e.to_string())
            )
        });
        return start_waiting(paths, store, out).await;
    }
    let unmerged = head
        .and_then(|h| herd_git::is_ancestor(&paths.repo, &h, main))
        .map(|a| !a);
    let kept_reason = if wt.exists() {
        match herd_git::run_tree(&paths.repo, wt, branch) {
            Err(e) => Some(format!(
                "cannot inspect the worktree: {}",
                sanitise(&e.to_string())
            )),
            Ok(tree) => {
                if herd_git::changed_paths(&tree)
                    .map(|c| !c.is_empty())
                    .unwrap_or(true)
                {
                    Some("the worktree has uncommitted changes".to_string())
                } else if unmerged.unwrap_or(true) {
                    Some(format!(
                        "{} has commits not reachable from {} (normal after a squash or rebase \
                         merge on GitHub; delete them yourself once the PR has everything)",
                        sanitise(branch),
                        sanitise(main)
                    ))
                } else {
                    None
                }
            }
        }
        .map(|why| {
            format!(
                "warning: kept {} and {}: {why}\n",
                sanitise(&wt.display().to_string()),
                sanitise(branch)
            )
        })
    } else if unmerged.unwrap_or(true) {
        Some(format!(
            "warning: kept {}: it has commits not reachable from {}\n",
            sanitise(branch),
            sanitise(main)
        ))
    } else {
        None
    };
    if let Some(line) = kept_reason {
        let mut out = out;
        out.push_str(&line);
        return start_waiting(paths, store, out).await;
    }
    finish(paths, store, cfg, wt, branch, out).await
}

/// After main has moved: clean up herd's branch (only warns on failure), then
/// start queued tasks that were waiting for this one.
async fn finish(
    paths: &HerdPaths,
    store: &herd_store::Store,
    cfg: &herd_core::config::HerdConfig,
    wt: &std::path::Path,
    branch: &str,
    mut out: String,
) -> Result<String> {
    // Clean up herd's branch; main has already moved, so only warn.
    if cfg.merge.delete_branch_after_merge {
        let cleanup = herd_git::remove_worktree(&paths.repo, wt, None)
            .and_then(|()| herd_git::delete_branch(&paths.repo, branch));
        match cleanup {
            Ok(()) => out.push_str(&format!("deleted worktree and branch {branch}\n")),
            Err(e) => eprintln!(
                "warning: cannot remove worktree/branch {}: {}",
                sanitise(branch),
                sanitise(&e.to_string())
            ),
        }
    }

    start_waiting(paths, store, out).await
}

/// Tasks waiting for this one (or for capacity) may start now. main has moved; a failure
/// here is only a warning.
async fn start_waiting(
    paths: &HerdPaths,
    store: &herd_store::Store,
    mut out: String,
) -> Result<String> {
    match crate::dispatch::dispatch(paths, store).await {
        Ok(runs) => {
            for r in &runs {
                out.push_str(&crate::dispatch::started_line(r));
            }
        }
        Err(e) => eprintln!("warning: cannot start queued tasks: {e:#}"),
    }
    Ok(out)
}
