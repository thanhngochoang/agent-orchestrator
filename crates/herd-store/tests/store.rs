use herd_core::ids::{ProfileId, TaskId};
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
