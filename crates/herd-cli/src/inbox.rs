//! The approval inbox: `herd approvals`, `show`, `approve`, `deny`, `answer` and `watch`.

use std::io::BufRead;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use herd_core::config::ProfileKind;
use herd_core::ids::{ProfileId, TaskId};
use herd_core::request::{RequestKind, RequestState};
use herd_core::state::RunState;
use herd_store::{RequestRecord, Store};

use crate::lifecycle::now_ms;
use crate::paths::HerdPaths;
use crate::task::open_existing_store;

const WATCH_POLL: Duration = Duration::from_millis(500);
const SUMMARY_MAX: usize = 120;

/// Refuses decisions made from inside an agent or without a human at a terminal.
pub fn guard(has_run_id: bool, stdin_is_tty: bool) -> Result<()> {
    if has_run_id {
        bail!("refusing to decide from inside an agent (HERD_RUN_ID is set)");
    }
    if !stdin_is_tty {
        bail!("this command needs a terminal; run it yourself");
    }
    Ok(())
}

/// `guard` with the real environment.
fn guard_from_env() -> Result<()> {
    // SAFETY: isatty has no preconditions.
    let tty = unsafe { libc::isatty(0) } == 1;
    guard(std::env::var_os("HERD_RUN_ID").is_some(), tty)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Approve,
    Deny(Option<String>),
    Answer(String),
}

pub async fn decide(store: &Store, id: i64, v: Verdict, now_ms: i64) -> Result<()> {
    let req = store
        .get_request(id)
        .await?
        .ok_or_else(|| anyhow!("no such request #{id}"))?;
    let is_question = req.kind == RequestKind::Question;
    match (&v, is_question) {
        (Verdict::Answer(_), false) => bail!(
            "request #{id} is a {}; use herd approve/deny",
            req.kind.as_str()
        ),
        (Verdict::Approve, true) => bail!("request #{id} is a question; use herd answer"),
        _ => {}
    }
    let (state, answer) = match &v {
        Verdict::Approve => (RequestState::Approved, None),
        Verdict::Deny(reason) => (RequestState::Denied, reason.as_deref()),
        Verdict::Answer(text) => (RequestState::Answered, Some(text.as_str())),
    };
    if !store.decide_request(id, state, answer, now_ms).await? {
        // Already decided (possibly just now by someone else): report the state that won.
        let now = store
            .get_request(id)
            .await?
            .map_or(RequestState::Pending, |r| r.state);
        bail!("request #{id} is already {}", now.as_str());
    }
    store.sync_waiting(&req.run).await?;
    Ok(())
}

/// What `herd answer --all` did besides answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnswerAllReport {
    /// Runs that were given a note.
    pub noted: usize,
    /// Unfinished runs of the plan whose agent cannot receive notes.
    pub skipped: usize,
}

impl AnswerAllReport {
    pub fn summary(&self) -> String {
        let mut s = format!("noted for {} run(s)", self.noted);
        if self.skipped > 0 {
            s.push_str(&format!(
                "; skipped {} run(s) that cannot receive notes",
                self.skipped
            ));
        }
        s
    }
}

/// `herd answer <id> <text> --all` (after the guard): the request must belong to a
/// task of a plan (checked before anything is decided); it is answered as usual,
/// then every unfinished `claude` run of the plan's other tasks and of the plan's
/// other runs gets a note with the question and the answer. Other kinds of
/// agent are counted as skipped.
pub async fn answer_all(
    paths: &HerdPaths,
    store: &Store,
    id: i64,
    text: &str,
    now_ms: i64,
) -> Result<AnswerAllReport> {
    let req = store
        .get_request(id)
        .await?
        .ok_or_else(|| anyhow!("no such request #{id}"))?;
    let asking = store
        .get_run(&req.run)
        .await?
        .ok_or_else(|| anyhow!("request #{id} refers to unknown run {}", req.run))?;
    let plan = store
        .get_task(&asking.task)
        .await?
        .and_then(|t| t.plan)
        .ok_or_else(|| anyhow!("request #{id} is not part of a plan; --all needs a plan"))?;
    let cfg = crate::dispatch::load_config(paths)?;
    let in_plan: std::collections::HashSet<TaskId> = store
        .list_tasks()
        .await?
        .into_iter()
        .filter(|t| t.plan.as_ref() == Some(&plan))
        .map(|t| t.id)
        .collect();
    // Recipients are chosen before deciding, so a failure here leaves the request pending.
    let mut recipients = Vec::new();
    let mut skipped = 0;
    for run in store.list_runs(None).await? {
        let live = matches!(
            run.state,
            RunState::Starting | RunState::Running | RunState::Waiting
        );
        if !live || run.id == asking.id || !in_plan.contains(&run.task) {
            continue;
        }
        let is_claude = cfg
            .profiles
            .get(run.profile.as_str())
            .is_some_and(|p| p.kind == ProfileKind::Claude);
        if is_claude {
            recipients.push(run.id);
        } else {
            skipped += 1;
        }
    }
    decide(store, id, Verdict::Answer(text.to_string()), now_ms).await?;
    let note = herd_adapters::claude::note_text(&req.summary, text);
    for run in &recipients {
        store
            .add_note(run, &note, now_ms)
            .await
            .map_err(|e| anyhow!("answered #{id}, but noting failed: {e}"))?;
    }
    let report = AnswerAllReport {
        noted: recipients.len(),
        skipped,
    };
    Ok(report)
}

/// Unicode format characters (general category Cf: bidi overrides and
/// isolates, zero-width characters, BOM, tags, ...) that can reorder or hide
/// text on a terminal, plus the line and paragraph separators.
const INVISIBLE: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),
    ('\u{0600}', '\u{0605}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{06DD}', '\u{06DD}'),
    ('\u{070F}', '\u{070F}'),
    ('\u{0890}', '\u{0891}'),
    ('\u{08E2}', '\u{08E2}'),
    ('\u{180E}', '\u{180E}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{2028}', '\u{202E}'),
    ('\u{2060}', '\u{2064}'),
    ('\u{2066}', '\u{206F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFF9}', '\u{FFFB}'),
    ('\u{110BD}', '\u{110BD}'),
    ('\u{110CD}', '\u{110CD}'),
    ('\u{13430}', '\u{1343F}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0001}', '\u{E0001}'),
    ('\u{E0020}', '\u{E007F}'),
];

fn is_invisible(c: char) -> bool {
    INVISIBLE.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))
}

/// Makes agent-controlled text safe to print on the user's terminal: `\n` becomes
/// `⏎`, every other control character (`\r`, `\t`, ESC, ...) and every
/// [`INVISIBLE`] character becomes U+FFFD so it cannot move the cursor, reorder
/// or hide text. Done before truncating.
pub(crate) fn sanitise(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' => '⏎',
            c if c.is_control() || is_invisible(c) => '\u{FFFD}',
            c => c,
        })
        .collect()
}

pub fn format_request(r: &RequestRecord, task: &TaskId, profile: &ProfileId) -> String {
    let flat = sanitise(&r.summary);
    let mut summary: String = flat.chars().take(SUMMARY_MAX).collect();
    if flat.chars().count() > SUMMARY_MAX {
        summary.push('…');
    }
    format!(
        "#{}  {}  {}  {}  {}",
        r.id,
        task,
        profile,
        r.kind.label(),
        summary
    )
}

/// The full sanitised summary when [`format_request`] had to cut it, else `None`.
pub fn untruncated_summary(r: &RequestRecord) -> Option<String> {
    let flat = sanitise(&r.summary);
    (flat.chars().count() > SUMMARY_MAX).then_some(flat)
}

/// Sanitises every string (keys included) of a JSON value.
fn sanitise_json(v: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::String(s) => Value::String(sanitise(s)),
        Value::Array(a) => Value::Array(a.iter().map(sanitise_json).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (sanitise(k), sanitise_json(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `herd show <id>`: one request in full (sanitised). Creates no state.
pub async fn show(paths: &HerdPaths, id: i64) -> Result<String> {
    let no_such = || anyhow!("no such request #{id}");
    let store = open_existing_store(paths).await?.ok_or_else(no_such)?;
    let r = store.get_request(id).await?.ok_or_else(no_such)?;
    let detail = serde_json::to_string_pretty(&sanitise_json(&r.detail))?;
    let mut out = format!(
        "request #{}\nkind:    {}\nrun:     {}\nstate:   {}\nsummary: {}\n",
        r.id,
        r.kind.label(),
        r.run,
        r.state.as_str(),
        sanitise(&r.summary)
    );
    if let Some(a) = &r.answer {
        out.push_str(&format!("answer:  {}\n", sanitise(a)));
    }
    out.push_str(&format!("detail:\n{detail}\n"));
    Ok(out)
}

async fn line_for(store: &Store, r: &RequestRecord) -> Result<String> {
    let run = store
        .get_run(&r.run)
        .await?
        .ok_or_else(|| anyhow!("request #{} refers to unknown run {}", r.id, r.run))?;
    Ok(format_request(r, &run.task, &run.profile))
}

/// `herd approvals`: pending requests, or `no pending requests`. Creates no state.
pub async fn approvals(paths: &HerdPaths) -> Result<String> {
    let Some(store) = open_existing_store(paths).await? else {
        return Ok("no pending requests\n".into());
    };
    let pending = store.list_requests(Some(RequestState::Pending), 0).await?;
    if pending.is_empty() {
        return Ok("no pending requests\n".into());
    }
    let mut out = String::new();
    for r in &pending {
        out.push_str(&line_for(&store, r).await?);
        out.push('\n');
    }
    Ok(out)
}

/// `herd approve|deny|answer`: guard, then decide.
pub async fn decide_command(paths: &HerdPaths, id: i64, v: Verdict) -> Result<()> {
    guard_from_env()?;
    let store = open_existing_store(paths)
        .await?
        .ok_or_else(|| anyhow!("no such request #{id}"))?;
    decide(&store, id, v, now_ms()).await
}

/// `herd answer --all`: guard, then [`answer_all`].
pub async fn answer_all_command(paths: &HerdPaths, id: i64, text: &str) -> Result<AnswerAllReport> {
    guard_from_env()?;
    let store = open_existing_store(paths)
        .await?
        .ok_or_else(|| anyhow!("no such request #{id}"))?;
    answer_all(paths, &store, id, text, now_ms()).await
}

/// Reads one line from stdin without blocking the runtime; `None` on EOF.
async fn read_line() -> Result<Option<String>> {
    tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        let n = std::io::stdin().lock().read_line(&mut s)?;
        Ok(if n == 0 {
            None
        } else {
            Some(s.trim_end_matches(['\n', '\r']).to_string())
        })
    })
    .await?
}

fn verdict_for(kind: RequestKind, input: &str) -> Option<Verdict> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if kind == RequestKind::Question {
        return Some(Verdict::Answer(input.to_string()));
    }
    match input.split_once(char::is_whitespace) {
        None if input == "y" => Some(Verdict::Approve),
        None if input == "n" => Some(Verdict::Deny(None)),
        Some(("n", reason)) => Some(Verdict::Deny(Some(reason.trim().to_string()))),
        _ => None,
    }
}

/// `herd watch`: print pending requests, then new ones as they arrive. Runs until killed.
pub async fn watch(paths: &HerdPaths, no_prompt: bool) -> Result<()> {
    let prompt = !no_prompt;
    if prompt {
        guard_from_env()?;
    }
    let mut last_id = 0i64;
    let mut store: Option<Store> = None;
    loop {
        if store.is_none() {
            store = open_existing_store(paths).await?;
        }
        if let Some(store) = &store {
            for r in store.list_requests(None, last_id).await? {
                last_id = r.id;
                if r.state != RequestState::Pending {
                    continue;
                }
                match line_for(store, &r).await {
                    Ok(line) => println!("{line}"),
                    Err(e) => {
                        eprintln!("herd: cannot show request #{}: {e:#}", r.id);
                        continue;
                    }
                }
                if !prompt {
                    continue;
                }
                if let Some(full) = untruncated_summary(&r) {
                    println!("  full: {full}");
                }
                let hint = if r.kind == RequestKind::Question {
                    "answer (empty = skip)"
                } else {
                    "y = approve, n [reason] = deny, empty = skip"
                };
                eprint!("  {hint}> ");
                let Some(input) = read_line().await? else {
                    return Ok(());
                };
                match verdict_for(r.kind, &input) {
                    Some(v) => {
                        if let Err(e) = decide(store, r.id, v, now_ms()).await {
                            eprintln!("herd: {e}");
                        }
                    }
                    None if input.trim().is_empty() => {}
                    None => eprintln!("unrecognised input; request #{} left pending", r.id),
                }
            }
        }
        tokio::time::sleep(WATCH_POLL).await;
    }
}
