//! Read-only data for the TUI: one consistent view of status rows and pending
//! requests, plus transcript and diff readers. Nothing here writes state or reaps.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

use anyhow::{Context, Result};
use herd_core::ids::RunId;
use herd_core::request::{RequestKind, RequestState};
use herd_store::Store;

use crate::inbox::{format_request, format_request_orphan, sanitise};
use crate::paths::HerdPaths;
use crate::task::{StatusView, status_view};

/// How much of the end of a transcript the TUI reads.
const TAIL_WINDOW: u64 = 256 * 1024;

pub struct RequestLine {
    pub id: i64,
    pub run: RunId,
    pub kind: RequestKind,
    /// `inbox::format_request` (already sanitised).
    pub line: String,
}

pub struct Snapshot {
    pub view: StatusView,
    pub requests: Vec<RequestLine>,
}

impl Snapshot {
    /// Reads the current state. Read-only: it does not reap lost supervisors.
    pub async fn load(paths: &HerdPaths, store: &Store) -> Result<Snapshot> {
        let view = status_view(paths, store).await?;
        let mut requests = Vec::new();
        for r in store.list_requests(Some(RequestState::Pending), 0).await? {
            // A request whose run is gone is still pending work for the user.
            let line = match store.get_run(&r.run).await? {
                Some(run) => format_request(&r, &run.task, &run.profile),
                None => format_request_orphan(&r),
            };
            requests.push(RequestLine {
                id: r.id,
                line,
                run: r.run,
                kind: r.kind,
            });
        }
        Ok(Snapshot { view, requests })
    }
}

/// Replaces each tab with spaces up to the next multiple of 8 columns
/// (`sanitise` would turn a tab into U+FFFD).
pub fn expand_tabs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut col = 0usize;
    for c in s.chars() {
        match c {
            '\t' => {
                let n = 8 - col % 8;
                out.extend(std::iter::repeat_n(' ', n));
                col += n;
            }
            '\n' => {
                out.push(c);
                col = 0;
            }
            c => {
                out.push(c);
                col += 1;
            }
        }
    }
    out
}

/// The last `max_lines` lines of the run's transcript as `"{stream}: {line}"`
/// (sanitised); empty when there is no transcript yet.
pub fn transcript_tail(paths: &HerdPaths, run: &RunId, max_lines: usize) -> Result<Vec<String>> {
    let path = paths.runs.join(run.as_str()).join("transcript.jsonl");
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    // Only the last TAIL_WINDOW bytes: seek from the end and drop the first
    // line when it is cut.
    let len = file
        .metadata()
        .with_context(|| format!("cannot read {}", path.display()))?
        .len();
    let start = len.saturating_sub(TAIL_WINDOW);
    file.seek(SeekFrom::Start(start))
        .with_context(|| format!("cannot read {}", path.display()))?;
    let mut reader = BufReader::new(file);
    if start > 0 {
        let mut cut = Vec::new();
        reader
            .read_until(b'\n', &mut cut)
            .with_context(|| format!("cannot read {}", path.display()))?;
    }
    let mut tail: VecDeque<String> = VecDeque::new();
    for raw in reader.split(b'\n') {
        let raw = raw.with_context(|| format!("cannot read {}", path.display()))?;
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            continue; // partial or foreign line
        };
        let stream = v["stream"].as_str().unwrap_or("stdout");
        let line = v["line"].as_str().unwrap_or("");
        if max_lines == 0 {
            continue;
        }
        if tail.len() == max_lines {
            tail.pop_front();
        }
        tail.push_back(sanitise(&expand_tabs(&format!("{stream}: {line}"))));
    }
    if tail.is_empty() && start > 0 && max_lines > 0 {
        return Ok(vec![sanitise(
            "herd: the last transcript line is longer than 256 KiB; see herd logs",
        )]);
    }
    Ok(tail.into())
}

/// The run's `diff.patch` (lossy UTF-8, every line sanitised); `None` until the
/// run has written one.
pub fn run_diff(paths: &HerdPaths, run: &RunId) -> Result<Option<String>> {
    let path = paths.runs.join(run.as_str()).join("diff.patch");
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<String> = text.lines().map(|l| sanitise(&expand_tabs(l))).collect();
    Ok(Some(lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::expand_tabs;

    #[test]
    fn tabs_expand_to_stops_of_8() {
        assert_eq!(expand_tabs("a\tb"), "a       b");
        assert_eq!(expand_tabs("\tx"), "        x");
        assert_eq!(expand_tabs("12345678\tx"), "12345678        x");
        assert_eq!(expand_tabs("plain"), "plain");
    }
}
