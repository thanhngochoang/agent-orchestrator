use herd_core::ids::{ProfileId, RunId, TaskId};
use herd_core::request::{Ask, ProfileStatus, RequestKind, RequestState};
use herd_core::state::{FailureKind, RunState, TaskState};
use herd_store::{Store, StoreError};
use tempfile::TempDir;

async fn open_tmp() -> (TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(&d.path().join("herd.db")).await.unwrap();
    (d, s)
}

fn pid(s: &str) -> ProfileId {
    ProfileId::parse(s).unwrap()
}

#[tokio::test]
async fn task_and_run_roundtrip() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task("Export CSV", "add csv export", &["src/export/".into()])
        .await
        .unwrap();
    assert_eq!(t.as_str(), "task-1");
    let r = s.create_run(&t, &pid("codex-plus")).await.unwrap();
    assert_eq!(r.id.as_str(), "task-1-codex-plus");
    assert_eq!(r.state, RunState::Starting);
    assert_eq!(
        s.list_tasks().await.unwrap()[0].scope,
        vec!["src/export/".to_string()]
    );
}

#[tokio::test]
async fn invalid_transition_is_rejected_and_task_becomes_ready() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    assert!(matches!(
        s.set_run_state(&r.id, &RunState::Verifying).await,
        Err(StoreError::InvalidTransition { .. })
    ));
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    assert_eq!(s.list_tasks().await.unwrap()[0].state, TaskState::Running);
    let failed = RunState::Failed(FailureKind::QuotaExhausted {
        retry_after_secs: Some(60),
    });
    s.set_run_state(&r.id, &failed).await.unwrap();
    let got = s.get_run(&r.id).await.unwrap().unwrap();
    assert_eq!(got.state, failed);
    assert!(got.ended_ms.is_some());
    assert_eq!(s.list_tasks().await.unwrap()[0].state, TaskState::Ready);
}

#[tokio::test]
async fn count_active_runs_per_profile() {
    // 2 runs on profile "a" (one of them Aborted), 1 run on "b" -> a=1, b=1, total=2.
    let (_d, s) = open_tmp().await;
    let t1 = s.create_task("t1", "p", &[]).await.unwrap();
    let t2 = s.create_task("t2", "p", &[]).await.unwrap();
    let a1 = s.create_run(&t1, &pid("a")).await.unwrap();
    let _a2 = s.create_run(&t2, &pid("a")).await.unwrap();
    let _b = s.create_run(&t1, &pid("b")).await.unwrap();
    s.set_run_state(&a1.id, &RunState::Aborted).await.unwrap();
    assert_eq!(s.count_active_runs(Some(&pid("a"))).await.unwrap(), 1);
    assert_eq!(s.count_active_runs(Some(&pid("b"))).await.unwrap(), 1);
    assert_eq!(s.count_active_runs(None).await.unwrap(), 2);
}

#[tokio::test]
async fn concurrent_writers_never_see_locked() {
    // 8 separate Stores on the same file, each heartbeating 200 times in parallel.
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("herd.db");
    let first = Store::open(&path).await.unwrap();
    let t = first.create_task("x", "y", &[]).await.unwrap();
    let r = first.create_run(&t, &pid("a")).await.unwrap();
    let mut handles = Vec::new();
    for i in 0..8 {
        let path = path.clone();
        let id = r.id.clone();
        handles.push(tokio::spawn(async move {
            let s = Store::open(&path).await.unwrap();
            for n in 0..200 {
                s.heartbeat(&id, i * 1000 + n).await.unwrap();
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert!(
        first
            .get_run(&r.id)
            .await
            .unwrap()
            .unwrap()
            .heartbeat_ms
            .is_some()
    );
}

#[tokio::test]
async fn concurrent_create_task_ids_are_unique() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("herd.db");
    let mut handles = Vec::new();
    for _ in 0..4 {
        let path = path.clone();
        handles.push(tokio::spawn(async move {
            let s = Store::open(&path).await.unwrap();
            let mut ids: Vec<TaskId> = Vec::new();
            for _ in 0..10 {
                ids.push(s.create_task("t", "p", &[]).await.unwrap());
            }
            ids
        }));
    }
    let mut all = Vec::new();
    for h in handles {
        all.extend(h.await.unwrap());
    }
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 40);
}

#[tokio::test]
async fn misc_setters_and_not_found() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    s.set_worktree(&r.id, std::path::Path::new("/w/t"), "herd/task-1/a", "abc")
        .await
        .unwrap();
    s.set_supervisor(&r.id, 41, Some("boot-a")).await.unwrap();
    let g = s.get_run(&r.id).await.unwrap().unwrap();
    assert_eq!((g.supervisor_pid, g.agent_pgid), (Some(41), None));
    assert_eq!(g.boot_id.as_deref(), Some("boot-a"));
    s.set_processes(&r.id, 42, Some(43), Some("boot-b"))
        .await
        .unwrap();
    // Re-recording the supervisor never clears the agent group.
    s.set_supervisor(&r.id, 42, Some("boot-b")).await.unwrap();
    s.request_abort(&r.id).await.unwrap();
    s.set_exit_code(&r.id, Some(3)).await.unwrap();
    let g = s.get_run(&r.id).await.unwrap().unwrap();
    assert_eq!(g.worktree.as_deref(), Some(std::path::Path::new("/w/t")));
    assert_eq!(g.branch.as_deref(), Some("herd/task-1/a"));
    assert_eq!(g.base_commit.as_deref(), Some("abc"));
    assert_eq!((g.supervisor_pid, g.agent_pgid), (Some(42), Some(43)));
    assert_eq!(g.boot_id.as_deref(), Some("boot-b"));
    assert!(g.abort_requested);
    assert_eq!(g.exit_code, Some(3));
    assert_eq!(s.list_runs(Some(&t)).await.unwrap().len(), 1);
    let ghost = herd_core::ids::RunId::new(&t, &pid("zzz"));
    assert!(matches!(
        s.heartbeat(&ghost, 1).await,
        Err(StoreError::NotFound(_))
    ));
    assert!(s.get_run(&ghost).await.unwrap().is_none());
}

#[tokio::test]
async fn all_run_states_roundtrip() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let cases = [
        RunState::Done {
            verify_passed: Some(false),
        },
        RunState::Failed(FailureKind::SupervisorLost),
        RunState::Failed(FailureKind::AuthExpired),
        RunState::Failed(FailureKind::QuotaExhausted {
            retry_after_secs: None,
        }),
    ];
    for (i, st) in cases.iter().enumerate() {
        let r = s.create_run(&t, &pid(&format!("p{i}"))).await.unwrap();
        s.set_run_state(&r.id, &RunState::Running).await.unwrap();
        s.set_run_state(&r.id, st).await.unwrap();
        assert_eq!(&s.get_run(&r.id).await.unwrap().unwrap().state, st);
    }
}

#[tokio::test]
async fn get_task_returns_prompt_or_none() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("title", "the prompt", &[]).await.unwrap();
    assert_eq!(s.get_task(&t).await.unwrap().unwrap().prompt, "the prompt");
    assert!(s.get_task(&TaskId::from_seq(99)).await.unwrap().is_none());
}

fn ask(summary: &str) -> Ask {
    Ask {
        kind: RequestKind::Command,
        summary: summary.into(),
        detail: serde_json::json!({"command": "cargo test"}),
        command: Some("cargo test".into()),
        paths: vec![],
    }
}

async fn running_run(s: &Store, profile: &str) -> (TaskId, RunId) {
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let r = s.create_run(&t, &pid(profile)).await.unwrap();
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    (t, r.id)
}

#[tokio::test]
async fn request_lifecycle() {
    let (_d, s) = open_tmp().await;
    let (_t, run) = running_run(&s, "a").await;
    let id = s.create_request(&run, &ask("run tests"), 10).await.unwrap();
    let pending = s
        .list_requests(Some(RequestState::Pending), 0)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, id);
    assert_eq!(pending[0].run, run);
    assert_eq!(pending[0].kind, RequestKind::Command);
    assert_eq!(pending[0].detail["command"], "cargo test");
    assert_eq!(pending[0].created_ms, 10);
    assert!(
        s.list_requests(Some(RequestState::Pending), id)
            .await
            .unwrap()
            .is_empty()
    );

    assert!(
        s.decide_request(id, RequestState::Approved, None, 20)
            .await
            .unwrap()
    );
    assert!(
        !s.decide_request(id, RequestState::Denied, None, 30)
            .await
            .unwrap()
    );
    let got = s.get_request(id).await.unwrap().unwrap();
    assert_eq!(got.state, RequestState::Approved);
    assert_eq!(got.decided_ms, Some(20));
    assert_eq!(got.answer, None);
    assert!(
        s.list_requests(Some(RequestState::Pending), 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(s.list_requests(None, 0).await.unwrap().len(), 1);
    assert!(s.get_request(999).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_decisions_one_winner() {
    // Two separate handles on one file, like two processes.
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("herd.db");
    let s1 = Store::open(&path).await.unwrap();
    let s2 = Store::open(&path).await.unwrap();
    let (_t, run) = running_run(&s1, "a").await;
    for i in 0..50 {
        let id = s1.create_request(&run, &ask("x"), i).await.unwrap();
        let (c1, c2) = (s1.clone(), s2.clone());
        let a = tokio::spawn(async move {
            c1.decide_request(id, RequestState::Approved, None, 2)
                .await
                .unwrap()
        });
        let b = tokio::spawn(async move {
            c2.decide_request(id, RequestState::Denied, Some("no"), 3)
                .await
                .unwrap()
        });
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        assert!(a ^ b, "request {id}: exactly one winner, got {a} {b}");
    }
}

#[tokio::test]
async fn decide_after_expiry_is_rejected_and_pending_is_not_a_decision() {
    let (_d, s) = open_tmp().await;
    let (_t, run) = running_run(&s, "a").await;
    let id = s.create_request(&run, &ask("x"), 1).await.unwrap();
    assert!(matches!(
        s.decide_request(id, RequestState::Pending, None, 2).await,
        Err(StoreError::InvalidDecision(_))
    ));
    assert_eq!(
        s.get_request(id).await.unwrap().unwrap().state,
        RequestState::Pending
    );
    assert_eq!(s.expire_pending_for_run(&run, 5).await.unwrap(), 1);
    assert!(
        !s.decide_request(id, RequestState::Approved, None, 6)
            .await
            .unwrap()
    );
    let g = s.get_request(id).await.unwrap().unwrap();
    assert_eq!((g.state, g.decided_ms), (RequestState::Expired, Some(5)));
}

#[tokio::test]
async fn sync_waiting_toggles() {
    let (_d, s) = open_tmp().await;
    let (_t, run) = running_run(&s, "a").await;
    s.sync_waiting(&run).await.unwrap();
    assert_eq!(
        s.get_run(&run).await.unwrap().unwrap().state,
        RunState::Running
    );
    let id = s.create_request(&run, &ask("x"), 1).await.unwrap();
    s.sync_waiting(&run).await.unwrap();
    assert_eq!(
        s.get_run(&run).await.unwrap().unwrap().state,
        RunState::Waiting
    );
    s.decide_request(id, RequestState::Approved, None, 2)
        .await
        .unwrap();
    s.sync_waiting(&run).await.unwrap();
    assert_eq!(
        s.get_run(&run).await.unwrap().unwrap().state,
        RunState::Running
    );

    let (_t2, run2) = running_run(&s, "b").await;
    s.create_request(&run2, &ask("y"), 1).await.unwrap();
    s.set_run_state(&run2, &RunState::Verifying).await.unwrap();
    s.sync_waiting(&run2).await.unwrap();
    assert_eq!(
        s.get_run(&run2).await.unwrap().unwrap().state,
        RunState::Verifying
    );
}

#[tokio::test]
async fn expire_pending_for_run_only_touches_that_run() {
    let (_d, s) = open_tmp().await;
    let (_t1, r1) = running_run(&s, "a").await;
    let (_t2, r2) = running_run(&s, "b").await;
    let a1 = s.create_request(&r1, &ask("1"), 1).await.unwrap();
    let a2 = s.create_request(&r1, &ask("2"), 1).await.unwrap();
    let b1 = s.create_request(&r2, &ask("3"), 1).await.unwrap();
    s.decide_request(a2, RequestState::Denied, None, 2)
        .await
        .unwrap();
    assert_eq!(s.expire_pending_for_run(&r1, 5).await.unwrap(), 1);
    let g = s.get_request(a1).await.unwrap().unwrap();
    assert_eq!((g.state, g.decided_ms), (RequestState::Expired, Some(5)));
    assert_eq!(
        s.get_request(a2).await.unwrap().unwrap().state,
        RequestState::Denied
    );
    assert_eq!(
        s.get_request(b1).await.unwrap().unwrap().state,
        RequestState::Pending
    );
}

#[tokio::test]
async fn profile_status_default_and_set() {
    let (_d, s) = open_tmp().await;
    assert_eq!(
        s.get_profile_status(&pid("a")).await.unwrap(),
        (ProfileStatus::Ok, String::new())
    );
    s.set_profile_status(
        &pid("a"),
        &ProfileStatus::Cooldown { until_ms: 500 },
        "quota",
        1,
    )
    .await
    .unwrap();
    assert_eq!(
        s.get_profile_status(&pid("a")).await.unwrap(),
        (
            ProfileStatus::Cooldown { until_ms: 500 },
            "quota".to_string()
        )
    );
    s.set_profile_status(&pid("a"), &ProfileStatus::UnsafeAutoApprove, "probe", 2)
        .await
        .unwrap();
    assert_eq!(
        s.get_profile_status(&pid("a")).await.unwrap(),
        (ProfileStatus::UnsafeAutoApprove, "probe".to_string())
    );
    s.set_profile_status(&pid("a"), &ProfileStatus::NeedsLogin, "login", 3)
        .await
        .unwrap();
    assert_eq!(
        s.get_profile_status(&pid("a")).await.unwrap().0,
        ProfileStatus::NeedsLogin
    );
    assert_eq!(
        s.get_profile_status(&pid("b")).await.unwrap().0,
        ProfileStatus::Ok
    );
}

#[tokio::test]
async fn task_pick_and_merge() {
    let (_d, s) = open_tmp().await;
    let (t, run) = running_run(&s, "a").await;
    s.set_run_state(
        &run,
        &RunState::Done {
            verify_passed: Some(true),
        },
    )
    .await
    .unwrap();
    let g = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!(
        (g.state, g.picked_run.clone(), g.conflict),
        (TaskState::Ready, None, false)
    );
    s.set_task_picked(&t, Some(&run)).await.unwrap();
    let g = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!(
        (g.state, g.picked_run),
        (TaskState::Picked, Some(run.clone()))
    );
    s.set_task_conflict(&t, true).await.unwrap();
    assert!(s.get_task(&t).await.unwrap().unwrap().conflict);
    s.set_task_picked(&t, None).await.unwrap();
    let g = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!((g.state, g.picked_run), (TaskState::Ready, None));
    s.set_task_picked(&t, Some(&run)).await.unwrap();
    s.set_task_merged(&t).await.unwrap();
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Merged
    );
    let ghost = TaskId::from_seq(77);
    assert!(matches!(
        s.set_task_merged(&ghost).await,
        Err(StoreError::NotFound(_))
    ));
    // Guards: merged only from Picked, picked only from Ready|Picked.
    let err = s.set_task_merged(&t).await.unwrap_err();
    assert_eq!(err.to_string(), format!("task {t} is merged"));
    let err = s.set_task_picked(&t, Some(&run)).await.unwrap_err();
    assert_eq!(err.to_string(), format!("task {t} is merged"));
    assert!(s.set_task_picked(&t, None).await.is_err());
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Merged
    );
}
