//! `herd tui`: draws the TUI, refreshes data and applies the user's inbox
//! decisions. It writes only what `herd approve|deny|answer` write, plus the
//! reaping `herd status` does.

pub mod app;
pub mod snapshot;
pub mod view;

use std::time::{Duration, Instant};

use anyhow::Result;
use herd_store::Store;
use ratatui::Terminal;
use ratatui::backend::Backend;
use ratatui::crossterm::event::{self, Event, KeyEvent, KeyEventKind};

use self::app::{Action, App, Detail};
use self::snapshot::{Snapshot, expand_tabs, run_diff, transcript_tail};
use crate::inbox::{self, Verdict, sanitise};
use crate::lifecycle::{self, now_ms};
use crate::paths::HerdPaths;
use crate::task::{NO_STATE, open_store};

const KEY_WAIT: Duration = Duration::from_millis(250);
const REFRESH_EVERY: Duration = Duration::from_secs(1);
const REAP_EVERY: Duration = Duration::from_secs(10);
const LOG_LINES: usize = 200;

/// Source of key presses for the loop.
pub trait EventSource {
    /// Waits up to `timeout` for a key press; `None` when there is none.
    fn next(&mut self, timeout: Duration) -> Result<Option<KeyEvent>>;
}

/// Only a key press counts: a held key (Repeat) must not confirm an approval,
/// and releases are never actions.
pub fn press_only(ev: Event) -> Option<KeyEvent> {
    match ev {
        Event::Key(k) if k.kind == KeyEventKind::Press => Some(k),
        _ => None,
    }
}

/// The real terminal's events.
pub struct CrosstermEvents;

impl EventSource for CrosstermEvents {
    fn next(&mut self, timeout: Duration) -> Result<Option<KeyEvent>> {
        if event::poll(timeout)? {
            Ok(press_only(event::read()?))
        } else {
            Ok(None)
        }
    }
}

/// Where the loop gets snapshots from.
#[allow(async_fn_in_trait)]
pub trait SnapshotLoader {
    async fn load(&mut self, paths: &HerdPaths, store: &Store) -> Result<Snapshot>;

    /// A non-fatal problem from the last load, to show in the status line.
    fn take_warning(&mut self) -> Option<String> {
        None
    }
}

/// `Snapshot::load`, optionally reaping lost supervisors every 10 s first.
pub struct StoreLoader {
    reap: bool,
    last_reap: Option<Instant>,
    warning: Option<String>,
}

impl StoreLoader {
    pub fn new(reap: bool) -> Self {
        Self {
            reap,
            last_reap: None,
            warning: None,
        }
    }
}

impl SnapshotLoader for StoreLoader {
    async fn load(&mut self, paths: &HerdPaths, store: &Store) -> Result<Snapshot> {
        if self.reap && self.last_reap.is_none_or(|t| t.elapsed() >= REAP_EVERY) {
            self.last_reap = Some(Instant::now());
            if let Err(e) = lifecycle::reap(paths, store, now_ms()).await {
                self.warning = Some(format!("reap failed: {}", sanitise(&format!("{e:#}"))));
            }
        }
        Snapshot::load(paths, store).await
    }

    fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }
}

/// Checks in the order the Global Constraints give, then runs the TUI.
pub async fn run(paths: &HerdPaths) -> Result<()> {
    if std::env::var_os("HERD_RUN_ID").is_some() {
        anyhow::bail!("refusing to start the TUI inside an agent run (HERD_RUN_ID is set)");
    }
    if !paths.has_state() {
        println!("{NO_STATE}");
        return Ok(());
    }
    // SAFETY: isatty has no preconditions.
    let tty = unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    if !tty {
        anyhow::bail!("herd tui needs a terminal");
    }
    let store = open_store(paths).await?;
    let mut terminal = ratatui::init();
    let result = run_loop(
        &mut terminal,
        paths,
        &store,
        &mut CrosstermEvents,
        &mut StoreLoader::new(true),
    )
    .await;
    with_restore(result, ratatui::restore)
}

/// Runs `restore` exactly once, whatever `result` is, and passes `result` on.
pub fn with_restore<T>(result: Result<T>, restore: impl FnOnce()) -> Result<T> {
    restore();
    result
}

pub async fn run_loop<B: Backend, L: SnapshotLoader>(
    terminal: &mut Terminal<B>,
    paths: &HerdPaths,
    store: &Store,
    events: &mut dyn EventSource,
    loader: &mut L,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let mut app = App::new(loader.load(paths, store).await?);
    let mut last_load = Instant::now();
    loop {
        terminal.draw(|f| view::render(f, &app))?;
        let mut decided = false;
        let mut reload = last_load.elapsed() >= REFRESH_EVERY;
        if let Some(key) = events.next(KEY_WAIT)? {
            let action = app.on_key(key);
            let decision = matches!(action, Action::Decide { .. } | Action::AnswerAll { .. });
            reload |= decision || matches!(action, Action::Refresh);
            decided = decision;
            if !apply(&mut app, action, paths, store).await? {
                return Ok(());
            }
        }
        if reload {
            last_load = Instant::now();
            match loader.load(paths, store).await {
                Ok(s) => {
                    app.set_snapshot(s);
                    refresh_detail(&mut app, paths);
                    if let Some(w) = loader.take_warning() {
                        app.status = w;
                    }
                }
                Err(e) => {
                    let msg = format!("refresh failed: {}", sanitise(&format!("{e:#}")));
                    app.status = if decided {
                        format!("{}; {msg}", app.status)
                    } else {
                        msg
                    };
                }
            }
        }
    }
}

/// Re-reads an open log pane so it follows the run.
fn refresh_detail(app: &mut App, paths: &HerdPaths) {
    if let Detail::Log(run) = app.detail.clone()
        && let Ok(lines) = transcript_tail(paths, &run, LOG_LINES)
    {
        app.detail_lines = lines;
    }
}

/// Applies one action; `false` means quit. The caller reloads after decisions.
pub async fn apply(
    app: &mut App,
    action: Action,
    paths: &HerdPaths,
    store: &Store,
) -> Result<bool> {
    match action {
        Action::None | Action::Refresh => {}
        Action::Quit => return Ok(false),
        Action::Decide { id, verdict } => {
            let word = match &verdict {
                Verdict::Approve => "approved",
                Verdict::Deny(_) => "denied",
                Verdict::Answer(_) => "answered",
            };
            app.status = match inbox::decide(store, id, verdict, now_ms()).await {
                Ok(()) => format!("request #{id} {word}"),
                Err(e) => sanitise(&format!("{e:#}")),
            };
        }
        Action::AnswerAll { id, text } => {
            app.status = match inbox::answer_all(paths, store, id, &text, now_ms()).await {
                Ok(report) => format!("answered #{id}; {}", report.summary()),
                Err(e) => sanitise(&format!("{e:#}")),
            };
        }
        Action::OpenLog(run) => {
            match transcript_tail(paths, &run, LOG_LINES) {
                Ok(lines) => app.detail_lines = lines,
                Err(e) => app.detail_lines = vec![sanitise(&format!("{e:#}"))],
            }
            app.detail = Detail::Log(run);
        }
        Action::OpenDiff(run) => {
            app.detail_lines = match run_diff(paths, &run) {
                Ok(Some(d)) => d.lines().map(str::to_string).collect(),
                Ok(None) => vec!["no diff yet".to_string()],
                Err(e) => vec![sanitise(&format!("{e:#}"))],
            };
            app.detail = Detail::Diff(run);
        }
        Action::OpenRequest(id) => {
            app.detail_lines = match inbox::show(paths, id).await {
                Ok(text) => text.lines().map(|l| sanitise(&expand_tabs(l))).collect(),
                Err(e) => vec![sanitise(&format!("{e:#}"))],
            };
            app.detail = Detail::Request(id);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEventState, KeyModifiers};

    fn k(kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent {
            code: KeyCode::Char('y'),
            modifiers: KeyModifiers::NONE,
            kind,
            state: KeyEventState::NONE,
        })
    }

    #[test]
    fn only_presses_are_key_events() {
        assert!(press_only(k(KeyEventKind::Press)).is_some());
        assert!(press_only(k(KeyEventKind::Repeat)).is_none());
        assert!(press_only(k(KeyEventKind::Release)).is_none());
        assert!(press_only(Event::FocusGained).is_none());
        assert!(press_only(Event::Resize(1, 1)).is_none());
    }

    #[test]
    fn restore_runs_once_on_error_and_on_ok() {
        let n = std::cell::Cell::new(0);
        let r: Result<()> = with_restore(Err(anyhow::anyhow!("boom")), || n.set(n.get() + 1));
        assert!(r.is_err());
        assert_eq!(n.get(), 1);
        let r = with_restore(Ok(3), || n.set(n.get() + 1));
        assert_eq!(r.unwrap(), 3);
        assert_eq!(n.get(), 2);
    }
}
