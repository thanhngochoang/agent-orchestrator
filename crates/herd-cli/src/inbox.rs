//! The approval inbox: `herd approvals`, `approve`, `deny`, `answer` and `watch`.

use std::io::BufRead;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use herd_core::ids::{ProfileId, TaskId};
use herd_core::request::{RequestKind, RequestState};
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

/// Makes agent-controlled text safe to print on the user's terminal: `\n` becomes
/// `⏎`, every other control character (`\r`, `\t`, ESC, ...) becomes U+FFFD so it
/// cannot move the cursor or hide text. Done before truncating.
pub(crate) fn sanitise(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' => '⏎',
            c if c.is_control() => '\u{FFFD}',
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
