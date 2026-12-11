//! The planner run: its prompt, reading the plan it wrote, and turning the
//! result into `.herd/plans/<plan>.toml`.
//!
//! The planner's `HERD_PLAN.toml` is agent output: it is opened without
//! following symlinks, must be a regular file of at most [`MAX_PLAN_BYTES`]
//! UTF-8 bytes, and is stored as text only. It is never parsed or approved
//! here; the user reviews it with `herd plan show/edit/approve`.

use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use herd_core::ids::{PlanId, ProfileId, RunId};
use herd_core::state::{PlanState, RunState, TaskKind};
use herd_store::{RunRecord, Store};

use crate::paths::HerdPaths;
use crate::supervisor::now_ms;

/// Prompt of the planner run; `{goal}` and `{profiles}` are replaced.
pub const PLANNER_PROMPT: &str = r#"You are the planner for herd. Goal: {goal}

Read the repository; do not change any source file. Write the plan to the file HERD_PLAN.toml in the current directory, in this TOML format, one [[task]] table per task:

[[task]]
id = "short-kebab-id"
title = "one line"
prompt = "complete instructions for the coding agent"
agents = ["profile-id"]   # choose from: {profiles}
depends_on = []           # ids of tasks that must be merged first
scope = ["path/prefix/"]  # files or directories this task will change
verify = []               # optional: extra verify commands

Prefer small tasks with disjoint scopes. Write nothing except HERD_PLAN.toml.
"#;

/// The file the planner writes at the root of its worktree.
pub const PLAN_FILE: &str = "HERD_PLAN.toml";
/// Largest plan file herd reads.
pub const MAX_PLAN_BYTES: u64 = 1 << 20;

/// [`PLANNER_PROMPT`] for `goal` (inserted verbatim) and the profile ids.
pub fn planner_prompt(goal: &str, profiles: &[ProfileId]) -> String {
    let profiles: Vec<&str> = profiles.iter().map(ProfileId::as_str).collect();
    // `{profiles}` first: the goal is user text and may contain `{profiles}`.
    PLANNER_PROMPT
        .replace("{profiles}", &profiles.join(", "))
        .replacen("{goal}", goal, 1)
}

/// Reads `<worktree>/HERD_PLAN.toml`; the error is the reason shown in the
/// skeleton plan file.
pub fn collect_plan(worktree: &Path) -> Result<String, String> {
    let path = worktree.join(PLAN_FILE);
    // O_NONBLOCK: opening a FIFO must not wait for a writer.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path);
    let file = match file {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!("{PLAN_FILE} is a symlink"));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(format!("planner did not write {PLAN_FILE}"));
        }
        Err(e) if e.raw_os_error() == Some(libc::EISDIR) => {
            return Err(format!("{PLAN_FILE} is not a regular file"));
        }
        Err(e) => return Err(format!("cannot open {PLAN_FILE}: {e}")),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat {PLAN_FILE}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{PLAN_FILE} is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PLAN_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {PLAN_FILE}: {e}"))?;
    if bytes.len() as u64 > MAX_PLAN_BYTES {
        return Err(format!("{PLAN_FILE} is larger than 1 MiB"));
    }
    String::from_utf8(bytes).map_err(|_| format!("{PLAN_FILE} is not UTF-8"))
}

/// `.herd/plans/<plan>.toml`.
pub fn plan_path(paths: &HerdPaths, plan: &PlanId) -> PathBuf {
    paths.herd_dir.join("plans").join(format!("{plan}.toml"))
}

/// Writes the plan file atomically (temp file in `.herd/plans/`, then
/// rename); creates `.herd/plans/` with mode 0700 if missing.
pub fn write_plan_file(paths: &HerdPaths, plan: &PlanId, contents: &str) -> io::Result<PathBuf> {
    let path = plan_path(paths, plan);
    let dir = path.parent().expect("plan path has a parent");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let tmp = dir.join(format!(".{plan}.toml.tmp-{}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(contents.as_bytes())?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map(|()| path)
}

/// End of a planner run, whatever its outcome: if the plan is still
/// `Drafting`, store `contents` as the plan file and move the plan to
/// `Draft`; then remove the planner's worktree and branch. Every failure is
/// only passed to `log`.
pub(crate) async fn finish_planner(
    paths: &HerdPaths,
    store: &Store,
    rec: &RunRecord,
    plan: &PlanId,
    contents: &str,
    log: &(dyn Fn(&str) + Sync),
) {
    match store.get_plan(plan).await {
        Ok(Some(p)) if p.state == PlanState::Drafting => {
            match write_plan_file(paths, plan, contents) {
                Ok(p) => log(&format!("wrote plan file {}", p.display())),
                Err(e) => log(&format!("cannot write the plan file of {plan}: {e}")),
            }
            if let Err(e) = store
                .set_plan_state(plan, &[PlanState::Drafting], PlanState::Draft, now_ms())
                .await
            {
                log(&format!("cannot mark {plan} as draft: {e}"));
            }
        }
        // Already drafted (or decided): never overwrite the plan file.
        Ok(Some(_)) => {}
        Ok(None) => log(&format!("plan {plan} does not exist")),
        Err(e) => log(&format!("cannot read plan {plan}: {e}")),
    }
    // The worktree path as recorded once created; none → nothing was created.
    let worktree = match store.get_run(&rec.id).await {
        Ok(Some(r)) => r.worktree,
        Ok(None) => None,
        Err(e) => {
            log(&format!("cannot re-read run {}: {e}", rec.id));
            None
        }
    };
    if let Some(wt) = worktree {
        let repo = paths.repo.clone();
        let branch = format!("herd/{}/{}", rec.task, rec.profile);
        let removed = tokio::task::spawn_blocking(move || {
            herd_git::remove_worktree(&repo, &wt, Some(&branch))
        })
        .await;
        match removed {
            Ok(Ok(())) => log("removed the planner worktree and branch"),
            Ok(Err(e)) => log(&format!("cannot remove the planner worktree: {e}")),
            Err(e) => log(&format!("worktree removal crashed: {e}")),
        }
    }
}

/// Skeleton plan file of a planner run that did not succeed.
pub(crate) fn failed_planner_skeleton(state: &RunState) -> String {
    let word = match state {
        RunState::Aborted => "aborted",
        _ => "failed",
    };
    herd_core::plan::skeleton(&format!("planner run {word}"))
}

/// For a run that ended without its supervisor (reaped as lost, or aborted
/// by `herd abort` / from an earlier boot): when its task is a planner, do
/// what the supervisor would have done (skeleton plan file, `Draft`,
/// worktree and branch removed). Call after the terminal run state is
/// written. Errors are printed as warnings and never fail the caller.
pub(crate) async fn finish_orphaned_planner(paths: &HerdPaths, store: &Store, run: &RunId) {
    let warn = |m: &str| eprintln!("herd: warning: {run}: {m}");
    let rec = match store.get_run(run).await {
        Ok(Some(r)) if r.state.is_terminal() => r,
        Ok(_) => return,
        Err(e) => return warn(&format!("cannot read run: {e}")),
    };
    let plan = match store.get_task(&rec.task).await {
        Ok(Some(t)) if t.kind == TaskKind::Planner => match t.plan {
            Some(p) => p,
            None => return,
        },
        Ok(_) => return,
        Err(e) => return warn(&format!("cannot read task {}: {e}", rec.task)),
    };
    let contents = failed_planner_skeleton(&rec.state);
    finish_planner(paths, store, &rec, &plan, &contents, &warn).await;
}
