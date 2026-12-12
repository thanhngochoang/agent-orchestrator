use std::sync::{Arc, Mutex};
use std::time::Duration;

use herd_approvals::{Policy, StoreBroker};
use herd_core::ids::{ProfileId, RunId};
use herd_core::request::{Ask, Broker, Decision, EXPIRED_MESSAGE, RequestKind, RequestState};
use herd_core::state::RunState;
use herd_store::Store;
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    store: Store,
    run: RunId,
    notes: Arc<Mutex<Vec<String>>>,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("herd.db")).await.unwrap();
    let t = store.create_task("t", "p", &[]).await.unwrap();
    let r = store
        .create_run(&t, &ProfileId::parse("a").unwrap())
        .await
        .unwrap();
    store
        .set_run_state(&r.id, &RunState::Running)
        .await
        .unwrap();
    Fixture {
        _dir: dir,
        store,
        run: r.id,
        notes: Arc::new(Mutex::new(vec![])),
    }
}

impl Fixture {
    fn broker(&self, timeout: Duration) -> StoreBroker {
        let notes = self.notes.clone();
        StoreBroker::new(
            self.store.clone(),
            self.run.clone(),
            Policy {
                worktree: self._dir.path().to_path_buf(),
                auto_approve: vec!["cargo test".into()],
            },
            timeout,
            Arc::new(move |m: &str| notes.lock().unwrap().push(m.to_string())),
        )
        .with_poll(Duration::from_millis(20))
    }

    async fn run_state(&self) -> RunState {
        self.store.get_run(&self.run).await.unwrap().unwrap().state
    }

    /// Waits for the first request to appear (pending), returns its id.
    async fn wait_pending(&self) -> i64 {
        for _ in 0..500 {
            let v = self
                .store
                .list_requests(Some(RequestState::Pending), 0)
                .await
                .unwrap();
            if let Some(r) = v.first() {
                return r.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no pending request appeared");
    }
}

fn ask(kind: RequestKind, summary: &str, command: Option<&str>) -> Ask {
    Ask {
        kind,
        summary: summary.into(),
        detail: serde_json::Value::Null,
        command: command.map(String::from),
        paths: vec![],
    }
}

#[tokio::test]
async fn auto_allowed_creates_no_request() {
    let f = fixture().await;
    let b = f.broker(Duration::from_secs(5));
    let d = b
        .decide(ask(RequestKind::Command, "cargo test", Some("cargo test")))
        .await;
    assert_eq!(d, Decision::Allow);
    assert!(f.store.list_requests(None, 0).await.unwrap().is_empty());
    assert_eq!(
        *f.notes.lock().unwrap(),
        vec!["auto-approved command: cargo test".to_string()]
    );
}

#[tokio::test]
async fn auto_matches_policy_and_creates_nothing() {
    let f = fixture().await;
    let b = f.broker(Duration::from_secs(5));
    let yes = ask(RequestKind::Command, "cargo test", Some("cargo test"));
    assert_eq!(b.auto(&yes), Some(Decision::Allow));
    for no in [
        ask(RequestKind::Command, "make deploy", Some("make deploy")),
        ask(
            RequestKind::Command,
            "cargo test; rm -rf x",
            Some("cargo test; rm -rf x"),
        ),
        ask(RequestKind::Question, "which?", None),
        ask(RequestKind::Permission, "mcp", None),
    ] {
        assert_eq!(b.auto(&no), None, "{no:?}");
    }
    assert!(f.store.list_requests(None, 0).await.unwrap().is_empty());
    assert_eq!(
        *f.notes.lock().unwrap(),
        vec!["auto-approved command: cargo test".to_string()]
    );
}

#[tokio::test]
async fn approve_unblocks() {
    let f = fixture().await;
    let b = Arc::new(f.broker(Duration::from_secs(30)));
    let b2 = b.clone();
    let h = tokio::spawn(async move {
        b2.decide(ask(RequestKind::Command, "rm x", Some("rm x")))
            .await
    });
    let id = f.wait_pending().await;
    assert_eq!(f.run_state().await, RunState::Waiting);
    assert!(
        f.store
            .decide_request(id, RequestState::Approved, None, 1)
            .await
            .unwrap()
    );
    assert_eq!(h.await.unwrap(), Decision::Allow);
    assert_eq!(f.run_state().await, RunState::Running);
    assert_eq!(
        f.notes.lock().unwrap()[0],
        format!("request #{id} command: rm x")
    );
}

#[tokio::test]
async fn deny_carries_reason() {
    let f = fixture().await;
    let b = Arc::new(f.broker(Duration::from_secs(30)));
    let b2 = b.clone();
    let h = tokio::spawn(async move { b2.decide(ask(RequestKind::Permission, "net", None)).await });
    let id = f.wait_pending().await;
    f.store
        .decide_request(id, RequestState::Denied, Some("no"), 1)
        .await
        .unwrap();
    assert_eq!(
        h.await.unwrap(),
        Decision::Deny {
            message: "no".into()
        }
    );
}

#[tokio::test]
async fn deny_without_reason_has_default_message() {
    let f = fixture().await;
    let b = Arc::new(f.broker(Duration::from_secs(30)));
    let b2 = b.clone();
    let h = tokio::spawn(async move { b2.decide(ask(RequestKind::Permission, "net", None)).await });
    let id = f.wait_pending().await;
    f.store
        .decide_request(id, RequestState::Denied, None, 1)
        .await
        .unwrap();
    assert_eq!(
        h.await.unwrap(),
        Decision::Deny {
            message: "denied by the user".into()
        }
    );
}

#[tokio::test]
async fn answer_returns_text() {
    let f = fixture().await;
    let b = Arc::new(f.broker(Duration::from_secs(30)));
    let b2 = b.clone();
    let h =
        tokio::spawn(async move { b2.decide(ask(RequestKind::Question, "which?", None)).await });
    let id = f.wait_pending().await;
    f.store
        .decide_request(id, RequestState::Answered, Some("blue"), 1)
        .await
        .unwrap();
    assert_eq!(
        h.await.unwrap(),
        Decision::Answer {
            text: "blue".into()
        }
    );
}

#[tokio::test]
async fn times_out_to_expired() {
    let f = fixture().await;
    let b = f.broker(Duration::from_millis(100));
    let d = b.decide(ask(RequestKind::Question, "q", None)).await;
    assert_eq!(
        d,
        Decision::Deny {
            message: EXPIRED_MESSAGE.into()
        }
    );
    let r = f.store.list_requests(None, 0).await.unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].state, RequestState::Expired);
    assert_eq!(f.run_state().await, RunState::Running);
}

#[tokio::test]
async fn store_error_fails_closed() {
    let f = fixture().await;
    // A run that does not exist: the store errors out -> deny.
    let b = StoreBroker::new(
        f.store.clone(),
        RunId::parse("task-99-a").unwrap(),
        Policy {
            worktree: f._dir.path().to_path_buf(),
            auto_approve: vec![],
        },
        Duration::from_secs(1),
        Arc::new(|_| {}),
    )
    .with_poll(Duration::from_millis(20));
    match b.decide(ask(RequestKind::Question, "q", None)).await {
        Decision::Deny { message } => {
            assert!(message.starts_with("herd internal error:"), "{message}")
        }
        d => panic!("{d:?}"),
    }
    let pending = f
        .store
        .list_requests(Some(RequestState::Pending), 0)
        .await
        .unwrap();
    assert!(pending.is_empty(), "orphaned pending request: {pending:?}");
}

#[tokio::test]
async fn store_broker_records_session() {
    let f = fixture().await;
    let b = f.broker(Duration::from_secs(5));
    b.record_session("sess-1").await;
    let rec = f.store.get_run(&f.run).await.unwrap().unwrap();
    assert_eq!(rec.session_id.as_deref(), Some("sess-1"));
    b.record_session("sess-2").await;
    let rec = f.store.get_run(&f.run).await.unwrap().unwrap();
    assert_eq!(rec.session_id.as_deref(), Some("sess-2"));
}
