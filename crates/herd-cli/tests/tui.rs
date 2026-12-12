mod common;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use common::{TestEnv, now_ms};
use herd_cli::paths::HerdPaths;
use herd_cli::tui::snapshot::Snapshot;
use herd_cli::tui::{EventSource, SnapshotLoader, StoreLoader, TuiEvent, run_loop, with_restore};
use herd_core::request::{Ask, RequestKind, RequestState};
use herd_core::state::RunState;
use herd_store::Store;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

struct Keys {
    q: VecDeque<KeyEvent>,
    calls: usize,
    /// Fake clock: each event arrives one second after the previous one, so
    /// two `y`s are deliberate presses, not a held key.
    start: Instant,
    step: Duration,
    /// (call index, hook) run just before that key is returned.
    hook: Option<(usize, Box<dyn FnMut() + Send>)>,
}

fn keys(s: &str) -> Keys {
    let q = s
        .split_whitespace()
        .map(|t| match t {
            "Tab" => KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            c => KeyEvent::new(KeyCode::Char(c.chars().next().unwrap()), KeyModifiers::NONE),
        })
        .collect();
    Keys {
        q,
        calls: 0,
        start: Instant::now(),
        step: Duration::from_secs(1),
        hook: None,
    }
}

impl EventSource for Keys {
    fn now(&mut self) -> Instant {
        self.start + self.step * u32::try_from(self.calls).unwrap()
    }

    fn next(&mut self, _t: Duration) -> Result<Option<TuiEvent>> {
        if let Some((at, h)) = &mut self.hook
            && *at == self.calls
        {
            h();
            self.hook = None;
        }
        self.calls += 1;
        Ok(self.q.pop_front().map(TuiEvent::Key))
    }
}

fn ask(kind: RequestKind) -> Ask {
    Ask {
        kind,
        summary: "cargo test".into(),
        detail: serde_json::json!({}),
        command: None,
        paths: vec![],
    }
}

fn screen(t: &Terminal<TestBackend>) -> String {
    t.backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect()
}

fn term() -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(140, 40)).unwrap()
}

/// A run in `Waiting` with one pending command request (#1).
async fn waiting_with_request(env: &TestEnv) -> (Store, herd_core::ids::RunId) {
    let run = env.new_run("claude").await;
    let store = env.store().await;
    store.set_run_state(&run, &RunState::Running).await.unwrap();
    store
        .create_request(&run, &ask(RequestKind::Command), now_ms())
        .await
        .unwrap();
    store.sync_waiting(&run).await.unwrap();
    (store, run)
}

#[tokio::test]
async fn run_loop_quits_on_q() {
    let env = TestEnv::new();
    let store = env.store().await;
    let mut t = term();
    run_loop(
        &mut t,
        &env.paths,
        &store,
        &mut keys("q"),
        &mut StoreLoader::new(false),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn approve_flow_decides_request() {
    let env = TestEnv::new();
    let (store, run) = waiting_with_request(&env).await;
    assert_eq!(
        store.get_run(&run).await.unwrap().unwrap().state,
        RunState::Waiting
    );
    let mut t = term();
    run_loop(
        &mut t,
        &env.paths,
        &store,
        &mut keys("Tab Tab y y q"),
        &mut StoreLoader::new(false),
    )
    .await
    .unwrap();
    assert_eq!(
        store.get_request(1).await.unwrap().unwrap().state,
        RequestState::Approved
    );
    assert_ne!(
        store.get_run(&run).await.unwrap().unwrap().state,
        RunState::Waiting
    );
    assert!(screen(&t).contains("request #1 approved"));
}

#[tokio::test]
async fn held_y_does_not_approve() {
    let env = TestEnv::new();
    let (store, _run) = waiting_with_request(&env).await;
    let mut t = term();
    let mut ev = keys("Tab Tab y y y x q");
    ev.step = Duration::from_millis(50);
    run_loop(
        &mut t,
        &env.paths,
        &store,
        &mut ev,
        &mut StoreLoader::new(false),
    )
    .await
    .unwrap();
    assert_eq!(
        store.get_request(1).await.unwrap().unwrap().state,
        RequestState::Pending
    );
}

#[tokio::test]
async fn decision_on_decided_request_shows_error() {
    let env = TestEnv::new();
    let (store, _run) = waiting_with_request(&env).await;
    let db = env.paths.db.clone();
    let mut ev = keys("Tab Tab y y q");
    let first: std::sync::Arc<std::sync::Mutex<Option<herd_store::RequestRecord>>> =
        Default::default();
    let first_w = first.clone();
    // Another `herd approve` lands while the confirm bar is open (after `y`).
    ev.hook = Some((
        3,
        Box::new(move || {
            let db = db.clone();
            let first_w = first_w.clone();
            std::thread::spawn(move || {
                tokio::runtime::Runtime::new().unwrap().block_on(async {
                    let other = Store::open(&db).await.unwrap();
                    herd_cli::inbox::decide(&other, 1, herd_cli::inbox::Verdict::Approve, now_ms())
                        .await
                        .unwrap();
                    *first_w.lock().unwrap() = other.get_request(1).await.unwrap();
                })
            })
            .join()
            .unwrap();
        }),
    ));
    let mut t = term();
    run_loop(
        &mut t,
        &env.paths,
        &store,
        &mut ev,
        &mut StoreLoader::new(false),
    )
    .await
    .unwrap();
    let s = screen(&t);
    assert!(s.contains("already approved"), "{s}");
    let first = first.lock().unwrap().clone().unwrap();
    let after = store.get_request(1).await.unwrap().unwrap();
    assert_eq!(after.state, RequestState::Approved);
    assert_eq!(after.decided_ms, first.decided_ms);
    assert_eq!(after.answer, first.answer);
}

struct FailSecond(usize);

impl SnapshotLoader for FailSecond {
    async fn load(&mut self, paths: &HerdPaths, store: &Store) -> Result<Snapshot> {
        self.0 += 1;
        if self.0 >= 2 {
            anyhow::bail!("database is locked");
        }
        Snapshot::load(paths, store).await
    }
}

#[tokio::test]
async fn refresh_error_keeps_previous_snapshot() {
    let env = TestEnv::new();
    let (store, _run) = waiting_with_request(&env).await;
    let mut t = term();
    run_loop(
        &mut t,
        &env.paths,
        &store,
        &mut keys("r q"),
        &mut FailSecond(0),
    )
    .await
    .unwrap();
    let s = screen(&t);
    assert!(s.contains("refresh failed"), "{s}");
    assert!(s.contains("cargo test"), "previous snapshot kept: {s}");
}

#[tokio::test]
async fn restore_runs_after_loop_error() {
    let env = TestEnv::new();
    let store = env.store().await;
    let mut t = term();
    // The first load fails, so run_loop returns an error.
    let result = run_loop(
        &mut t,
        &env.paths,
        &store,
        &mut keys("q"),
        &mut FailSecond(1),
    )
    .await;
    assert!(result.is_err());
    let mut n = 0;
    let r = with_restore(result, || n += 1);
    assert!(r.is_err());
    assert_eq!(n, 1);
}

#[test]
fn tui_refused_inside_agent() {
    let env = TestEnv::new();
    let out = env.herd(["tui"]).env("HERD_RUN_ID", "x").output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("refusing to start the TUI inside an agent run"),
        "{err}"
    );
}

#[tokio::test]
async fn tui_needs_terminal() {
    let env = TestEnv::new();
    drop(env.store().await);
    let out = env.herd(["tui"]).write_stdin("").output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("herd tui needs a terminal"), "{err}");
}

#[test]
fn tui_without_state_prints_no_state() {
    let env = TestEnv::new();
    let out = env.herd(["tui"]).write_stdin("").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("no herd state in this repo"));
    assert!(!env.paths.has_state());
}

#[tokio::test]
async fn tui_without_terminal_leaves_db_untouched() {
    let env = TestEnv::new();
    drop(env.store().await); // checkpoints and closes: no other holder
    let db = env.paths.db.clone();
    let wal = db.with_extension("db-wal");
    let shm = db.with_extension("db-shm");
    let before = std::fs::metadata(&db).unwrap();
    let (wal_before, shm_before) = (wal.exists(), shm.exists());
    let out = env.herd(["tui"]).write_stdin("").output().unwrap();
    assert!(!out.status.success());
    let after = std::fs::metadata(&db).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert_eq!((wal.exists(), shm.exists()), (wal_before, shm_before));
}
