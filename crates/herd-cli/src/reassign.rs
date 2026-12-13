//! `herd reassign <task> --to <profile> [--from <profile>]`: start a new run of
//! a task on another profile, carrying the earlier attempt's diff and the end
//! of its transcript in the prompt. It starts now (same rules as the queue,
//! checked in one transaction) or is refused; it never queues.

use anyhow::{Result, anyhow, bail};
use herd_core::ids::{ProfileId, TaskId};
use herd_core::state::{RunState, TaskKind, TaskState};
use herd_store::{RunRecord, StoreError, TaskRecord};

use crate::dispatch::{load_config, spawn_runs, start_check, started_line};
use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;

/// `{diff}` is cut at 100 KiB, `{tail}` at 8 KiB.
const DIFF_LIMIT: usize = 100 * 1024;
const TAIL_LIMIT: usize = 8 * 1024;
/// Transcript lines (stdout only) put in `{tail}`.
const TAIL_LINES: usize = 40;
const NO_DIFF: &str = "(no diff available)";

/// Cuts `s` to at most `limit` bytes on a char boundary; a cut text gets a
/// `[truncated]` line.
fn truncate(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    let mut end = limit;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("[truncated]");
    out
}

/// Keeps the last `limit` bytes of `s`, starting at the first line boundary
/// inside that window (a char boundary when one line is longer than `limit`);
/// a cut text starts with a `[truncated]` line. The newest lines matter most.
fn truncate_tail(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    let mut start = s.len() - limit;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    let window = &s[start..];
    // A newline just before the window means it already starts a line.
    let at_line_start = s.as_bytes()[start - 1] == b'\n';
    let kept = if at_line_start {
        window
    } else {
        match window.find('\n') {
            Some(i) if i + 1 < window.len() => &window[i + 1..],
            _ => window,
        }
    };
    format!("[truncated]\n{kept}")
}

/// The `reassign` prompt template (verbatim from the M3 plan).
fn build_prompt(original: &str, from: &ProfileId, state: &str, diff: &str, tail: &str) -> String {
    let diff = truncate(diff.trim_end_matches('\n'), DIFF_LIMIT);
    let tail = truncate_tail(tail, TAIL_LIMIT);
    format!(
        "{original}\n\n[herd] An earlier attempt at this task by the agent \"{from}\" ended as {state}. \
         Continue its work rather than starting over. Its uncommitted and committed changes, \
         as a diff against the main branch at the time:\n\n```diff\n{diff}\n```\n\n\
         The last lines of its transcript:\n\n{tail}"
    )
}

/// `herd compare`'s state cell; a finished run whose verify failed says so.
fn state_str(s: &RunState) -> String {
    match s {
        RunState::Done {
            verify_passed: Some(false),
        } => "done (verify failed)".into(),
        other => crate::review::state_cell(other),
    }
}

/// The last `TAIL_LINES` stdout lines of the run's transcript, joined by `\n`.
fn transcript_tail(paths: &HerdPaths, run: &RunRecord) -> String {
    let path = paths.runs.join(run.id.as_str()).join("transcript.jsonl");
    let Ok(bytes) = std::fs::read(&path) else {
        return String::new();
    };
    let lines: Vec<String> = bytes
        .split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice::<serde_json::Value>(l).ok())
        .filter(|v| v["stream"].as_str() == Some("stdout"))
        .filter_map(|v| v["line"].as_str().map(str::to_owned))
        .collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n")
}

/// `diff.patch` of the run, else the diff of its worktree if it still exists.
fn source_diff(paths: &HerdPaths, run: &RunRecord) -> String {
    let patch = paths.runs.join(run.id.as_str()).join("diff.patch");
    if let Ok(bytes) = std::fs::read(&patch)
        && !bytes.is_empty()
    {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    if let (Some(wt), Some(branch), Some(base)) = (&run.worktree, &run.branch, &run.base_commit)
        && wt.is_dir()
        && let Ok(tree) = herd_git::run_tree(&paths.repo, wt, branch)
        && let Ok(bytes) = herd_git::worktree_diff(&tree, base)
        && !bytes.is_empty()
    {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    NO_DIFF.to_string()
}

fn task_state_name(s: TaskState) -> String {
    format!("{s:?}").to_lowercase()
}

/// The run whose work the new run continues: `--from`'s run, else the
/// picked run of a conflicted pick, else the most recently finished run that
/// did not pass verify.
fn source_run<'a>(
    task: &TaskRecord,
    runs: &'a [RunRecord],
    from: Option<&ProfileId>,
) -> Result<&'a RunRecord> {
    if let Some(p) = from {
        let run = runs
            .iter()
            .find(|r| &r.profile == p)
            .ok_or_else(|| anyhow!("{} has no run on {p}", task.id))?;
        if !run.state.is_terminal() {
            bail!("run {} is still active; herd abort it first", run.id);
        }
        return Ok(run);
    }
    if task.state == TaskState::Picked
        && let Some(picked) = &task.picked_run
        && let Some(run) = runs.iter().find(|r| &r.id == picked)
    {
        return Ok(run);
    }
    runs.iter()
        .enumerate()
        .filter(|(_, r)| {
            r.state.is_terminal()
                && r.state
                    != RunState::Done {
                        verify_passed: Some(true),
                    }
        })
        .max_by_key(|(i, r)| (r.ended_ms.unwrap_or(i64::MIN), *i))
        .map(|(_, r)| r)
        .ok_or_else(|| anyhow!("{} has no finished run to reassign; pass --from", task.id))
}

/// `herd reassign`. Returns the line to print.
pub async fn reassign(
    paths: &HerdPaths,
    task: &str,
    to: &str,
    from: Option<&str>,
) -> Result<String> {
    if std::env::var_os("HERD_RUN_ID").is_some() {
        bail!("refusing to reassign from inside an agent run");
    }
    let task_id = TaskId::parse(task)?;
    let to = ProfileId::parse(to)?;
    let from = from.map(ProfileId::parse).transpose()?;
    let store = crate::task::require_store(paths).await?;
    // A dead supervisor's run would look active and hold its slot.
    crate::lifecycle::reap(paths, &store, now_ms()).await?;

    let rec = store
        .get_task(&task_id)
        .await?
        .ok_or_else(|| anyhow!("unknown task '{task_id}'"))?;
    if rec.kind == TaskKind::Planner {
        bail!("{task_id} is a planner task");
    }
    let allowed = match rec.state {
        TaskState::Running | TaskState::Ready => true,
        TaskState::Picked => rec.conflict,
        _ => false,
    };
    if !allowed {
        bail!(
            "cannot reassign {task_id} in state {}",
            task_state_name(rec.state)
        );
    }
    let runs = store.list_runs(Some(&task_id)).await?;
    let src = source_run(&rec, &runs, from.as_ref())?;

    let cfg = load_config(paths)?;
    if !cfg.profiles.contains_key(to.as_str()) {
        bail!("unknown profile '{to}' (see `herd profile list`)");
    }
    if let Some(e) = crate::task::unusable_profile_error(paths, &store, &cfg, &to).await? {
        bail!("{e}");
    }
    if runs.iter().any(|r| r.profile == to) {
        bail!("{task_id} already has a run on {to}; choose another profile");
    }
    crate::task::require_main_commit(paths, &cfg)?;

    // The store clears pr_url of a Picked task; read it first.
    let dropped_pr = rec
        .pr_url
        .clone()
        .filter(|_| rec.state == TaskState::Picked);
    let prompt = build_prompt(
        &rec.prompt,
        &src.profile,
        &state_str(&src.state),
        &source_diff(paths, src),
        &transcript_tail(paths, src),
    );
    let now = now_ms();
    let run = store
        .reassign_run(&task_id, &to, &prompt, |snap| {
            start_check(snap, &cfg, now, &rec, &to)
        })
        .await;
    let run = match run {
        Ok(r) => r,
        Err(StoreError::Refused(why)) => bail!("cannot start now: {why}; try again later"),
        Err(StoreError::InvalidTask(_)) => {
            bail!("{task_id} already has a run on {to}; choose another profile")
        }
        Err(StoreError::TaskState { state, .. }) => {
            bail!("cannot reassign {task_id} in state {state}")
        }
        Err(e) => return Err(e.into()),
    };
    let mut runs = [run];
    spawn_runs(paths, &store, &mut runs).await;
    let [run] = runs;
    // The store already dropped pr_url: say so even if the start failed.
    let note = dropped_pr
        .map(|url| crate::merge::open_pr_note(&url))
        .unwrap_or_default();
    if matches!(run.state, RunState::Failed(_)) {
        print!("{note}");
        bail!("could not start {}", run.id);
    }
    let mut out = started_line(&run);
    out.push_str(&note);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_on_char_boundary() {
        assert_eq!(truncate("abc", 3), "abc");
        // "é" is two bytes: a cut at byte 2 falls inside it.
        assert_eq!(truncate("aé", 2), "a\n[truncated]");
        assert_eq!(truncate("ab\ncd", 3), "ab\n[truncated]");
    }

    #[test]
    fn prompt_follows_template() {
        let p = build_prompt(
            "do it",
            &ProfileId::parse("claude-a").unwrap(),
            "failed:quota-exhausted",
            "+x\n",
            "one\ntwo",
        );
        assert_eq!(
            p,
            "do it\n\n[herd] An earlier attempt at this task by the agent \"claude-a\" ended as \
             failed:quota-exhausted. Continue its work rather than starting over. Its uncommitted \
             and committed changes, as a diff against the main branch at the time:\n\n```diff\n+x\n\
             ```\n\nThe last lines of its transcript:\n\none\ntwo"
        );
    }

    #[test]
    fn long_tail_is_cut() {
        // Many long lines: the newest ones (the result line last) survive.
        let mut lines: Vec<String> = (0..40)
            .map(|i| format!("line-{i:02} {}", "y".repeat(500)))
            .collect();
        lines.push("final result: quota exceeded".into());
        let tail = lines.join("\n");
        let p = build_prompt("p", &ProfileId::parse("a").unwrap(), "aborted", "d", &tail);
        let (_, t) = p
            .split_once("The last lines of its transcript:\n\n")
            .unwrap();
        assert!(t.starts_with("[truncated]\nline-"), "{t}");
        assert!(t.ends_with("\nfinal result: quota exceeded"));
        assert!(!t.contains("line-00 "));
        assert!(t.len() <= TAIL_LIMIT + "[truncated]\n".len());
    }

    #[test]
    fn tail_cut_keeps_the_end() {
        assert_eq!(truncate_tail("abc", 3), "abc");
        // Starts at the first line boundary inside the window.
        assert_eq!(truncate_tail("aaaa\nbb\ncc", 4), "[truncated]\ncc");
        assert_eq!(truncate_tail("aaaa\nbb\ncc", 6), "[truncated]\nbb\ncc");
        // The window already starts a line.
        assert_eq!(truncate_tail("aaaa\nbb\ncc", 5), "[truncated]\nbb\ncc");
        assert_eq!(truncate_tail("aa\nbbbb", 4), "[truncated]\nbbbb");
        // One line longer than the limit: char boundary ("é" is two bytes).
        assert_eq!(truncate_tail("xxéyz", 3), "[truncated]\nyz");
        assert_eq!(truncate_tail("xxxyé", 3), "[truncated]\nyé");
    }
}
