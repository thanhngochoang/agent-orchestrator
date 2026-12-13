use herd_core::ids::{PlanId, ProfileId, RunId, TaskId};
use herd_core::request::{Ask, ProfileStatus, RequestKind, RequestState};
use herd_core::state::{FailureKind, PlanState, RunState, TaskKind, TaskState};
use herd_store::{NewTask, PlanAmendment, PlannedTask, Store, StoreError};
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
async fn failure_kind_sandbox_unavailable_roundtrip() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("p")).await.unwrap();
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    let st = RunState::Failed(FailureKind::SandboxUnavailable);
    s.set_run_state(&r.id, &st).await.unwrap();
    assert_eq!(s.get_run(&r.id).await.unwrap().unwrap().state, st);
}

#[tokio::test]
async fn failure_kind_profile_unavailable_roundtrip() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("p")).await.unwrap();
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    let st = RunState::Failed(FailureKind::ProfileUnavailable);
    s.set_run_state(&r.id, &st).await.unwrap();
    assert_eq!(s.get_run(&r.id).await.unwrap().unwrap().state, st);
    s.set_profile_status(&pid("p"), &ProfileStatus::Unavailable, "gone", 1)
        .await
        .unwrap();
    assert_eq!(
        s.get_profile_status(&pid("p")).await.unwrap(),
        (ProfileStatus::Unavailable, "gone".to_string())
    );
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

fn new_task(title: &str, agents: &[&str]) -> NewTask {
    NewTask {
        title: title.into(),
        prompt: format!("do {title}"),
        scope: vec![],
        agents: agents.iter().map(|a| pid(a)).collect(),
        verify: None,
        allow_overlap: false,
        kind: TaskKind::Work,
    }
}

fn planned(local: &str, deps: &[&str]) -> PlannedTask {
    PlannedTask {
        local_id: local.into(),
        task: new_task(local, &["a"]),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
    }
}

#[tokio::test]
async fn plan_lifecycle() {
    let (_d, s) = open_tmp().await;
    let p = s.create_plan("add export", 10).await.unwrap();
    assert_eq!(p.as_str(), "plan-1");
    let rec = s.get_plan(&p).await.unwrap().unwrap();
    assert_eq!(rec.state, PlanState::Drafting);
    assert_eq!(rec.goal, "add export");
    assert_eq!(rec.planner_task, None);
    assert_eq!(rec.decided_ms, None);
    s.set_plan_state(&p, &[PlanState::Drafting], PlanState::Draft, 20)
        .await
        .unwrap();
    assert!(matches!(
        s.set_plan_state(&p, &[PlanState::Drafting], PlanState::Draft, 30)
            .await,
        Err(StoreError::InvalidPlanState(PlanState::Draft))
    ));
    assert_eq!(s.get_plan(&p).await.unwrap().unwrap().decided_ms, None);
    s.set_plan_state(&p, &[PlanState::Draft], PlanState::Rejected, 40)
        .await
        .unwrap();
    let rec = s.get_plan(&p).await.unwrap().unwrap();
    assert_eq!(rec.state, PlanState::Rejected);
    assert_eq!(rec.decided_ms, Some(40));
    let t = s
        .create_task_queued(&new_task("planner", &[]), None)
        .await
        .unwrap();
    s.set_plan_planner(&p, &t).await.unwrap();
    assert_eq!(s.get_plan(&p).await.unwrap().unwrap().planner_task, Some(t));
    assert_eq!(s.list_plans().await.unwrap().len(), 1);
    assert!(s.get_plan(&PlanId::from_seq(9)).await.unwrap().is_none());
}

#[tokio::test]
async fn approve_plan_maps_dependencies() {
    let (_d, s) = open_tmp().await;
    let p = s.create_plan("g", 1).await.unwrap();
    s.set_plan_state(&p, &[PlanState::Drafting], PlanState::Draft, 2)
        .await
        .unwrap();
    let tasks = [planned("a", &[]), planned("b", &["a"]), planned("c", &[])];
    let ids = s.approve_plan(&p, &tasks, 5).await.unwrap();
    let want: Vec<(String, TaskId)> = vec![
        ("a".into(), TaskId::from_seq(1)),
        ("b".into(), TaskId::from_seq(2)),
        ("c".into(), TaskId::from_seq(3)),
    ];
    assert_eq!(ids, want);
    let t2 = s.get_task(&TaskId::from_seq(2)).await.unwrap().unwrap();
    assert_eq!(t2.depends_on, vec![TaskId::from_seq(1)]);
    assert_eq!(t2.state, TaskState::Blocked);
    assert_eq!(t2.plan, Some(p.clone()));
    assert_eq!(t2.plan_task.as_deref(), Some("b"));
    assert_eq!(t2.agents, vec![pid("a")]);
    for n in [1, 3] {
        let t = s.get_task(&TaskId::from_seq(n)).await.unwrap().unwrap();
        assert_eq!(t.state, TaskState::Pending);
        assert!(t.depends_on.is_empty());
    }
    let rec = s.get_plan(&p).await.unwrap().unwrap();
    assert_eq!(rec.state, PlanState::Approved);
    assert_eq!(rec.decided_ms, Some(5));
    assert!(matches!(
        s.approve_plan(&p, &tasks, 6).await,
        Err(StoreError::InvalidPlanState(PlanState::Approved))
    ));
    assert_eq!(s.list_tasks().await.unwrap().len(), 3);
}

#[tokio::test]
async fn approve_plan_rejects_forward_or_unknown_dependency() {
    let (_d, s) = open_tmp().await;
    let p = s.create_plan("g", 1).await.unwrap();
    s.set_plan_state(&p, &[PlanState::Drafting], PlanState::Draft, 2)
        .await
        .unwrap();
    let r = s
        .approve_plan(&p, &[planned("b", &["a"]), planned("a", &[])], 5)
        .await;
    assert!(matches!(r, Err(StoreError::InvalidPlan(_))), "{r:?}");
    assert!(s.list_tasks().await.unwrap().is_empty());
    assert_eq!(
        s.get_plan(&p).await.unwrap().unwrap().state,
        PlanState::Draft
    );
}

#[tokio::test]
async fn approve_plan_requires_draft() {
    let (_d, s) = open_tmp().await;
    let p = s.create_plan("g", 1).await.unwrap();
    assert!(matches!(
        s.approve_plan(&p, &[planned("a", &[])], 5).await,
        Err(StoreError::InvalidPlanState(PlanState::Drafting))
    ));
}

#[tokio::test]
async fn queued_task_has_no_runs() {
    let (_d, s) = open_tmp().await;
    let mut nt = new_task("t", &["a", "b"]);
    nt.verify = Some(vec!["cargo test".into()]);
    nt.allow_overlap = true;
    let t = s.create_task_queued(&nt, None).await.unwrap();
    let rec = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!(rec.state, TaskState::Pending);
    assert!(s.list_runs(Some(&t)).await.unwrap().is_empty());
    assert_eq!(rec.agents, vec![pid("a"), pid("b")]);
    assert_eq!(rec.verify, Some(vec!["cargo test".to_string()]));
    assert!(rec.allow_overlap);
    assert_eq!(rec.kind, TaskKind::Work);
    assert_eq!(rec.plan, None);
}

#[tokio::test]
async fn create_task_keeps_legacy_defaults() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let rec = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!(rec.kind, TaskKind::Work);
    assert!(rec.agents.is_empty() && rec.depends_on.is_empty());
    assert_eq!(rec.verify, None);
    assert!(!rec.allow_overlap);
}

#[tokio::test]
async fn claim_creates_runs_once() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a", "b"]), None)
        .await
        .unwrap();
    let pick = |t: TaskId| {
        move |snap: &herd_store::Snapshot| {
            assert!(snap.waiting.iter().any(|w| w.id == t) || !snap.active.is_empty());
            vec![t.clone()]
        }
    };
    let (r1, r2) = tokio::join!(s.claim(pick(t.clone())), s.claim(pick(t.clone())));
    let (r1, r2) = (r1.unwrap(), r2.unwrap());
    assert_eq!(r1.len() + r2.len(), 2);
    let runs = s.list_runs(Some(&t)).await.unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|r| r.state == RunState::Starting));
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Running
    );
}

#[tokio::test]
async fn claim_unblocks_when_parent_merged() {
    let (_d, s) = open_tmp().await;
    let p = s.create_plan("g", 1).await.unwrap();
    s.set_plan_state(&p, &[PlanState::Drafting], PlanState::Draft, 2)
        .await
        .unwrap();
    s.approve_plan(&p, &[planned("a", &[]), planned("b", &["a"])], 3)
        .await
        .unwrap();
    let a = TaskId::from_seq(1);
    let b = TaskId::from_seq(2);
    // Parent not merged: nothing changes.
    assert!(s.claim(|_| vec![]).await.unwrap().is_empty());
    assert_eq!(
        s.get_task(&b).await.unwrap().unwrap().state,
        TaskState::Blocked
    );
    let r = s.create_run(&a, &pid("a")).await.unwrap();
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    s.set_run_state(
        &r.id,
        &RunState::Done {
            verify_passed: None,
        },
    )
    .await
    .unwrap();
    s.set_task_picked(&a, Some(&r.id)).await.unwrap();
    s.set_task_merged(&a).await.unwrap();
    let mut seen_merged = false;
    let runs = s
        .claim(|snap| {
            seen_merged = snap.merged.contains(&a);
            vec![]
        })
        .await
        .unwrap();
    assert!(runs.is_empty());
    assert!(seen_merged);
    assert_eq!(
        s.get_task(&b).await.unwrap().unwrap().state,
        TaskState::Pending
    );
}

#[tokio::test]
async fn claim_skips_task_no_longer_waiting() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a"]), None)
        .await
        .unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    let runs = s.claim(|_| vec![t.clone()]).await.unwrap();
    assert!(runs.is_empty());
    assert_eq!(s.list_runs(Some(&t)).await.unwrap().len(), 1);
}

#[tokio::test]
async fn snapshot_reports_waiting_active_statuses() {
    let (_d, s) = open_tmp().await;
    let t1 = s
        .create_task_queued(&new_task("one", &["a"]), None)
        .await
        .unwrap();
    let t2 = s
        .create_task_queued(&new_task("two", &["a"]), None)
        .await
        .unwrap();
    s.claim(|_| vec![t1.clone()]).await.unwrap();
    s.set_profile_status(&pid("a"), &ProfileStatus::NeedsLogin, "why", 1)
        .await
        .unwrap();
    let snap = s.snapshot().await.unwrap();
    assert_eq!(snap.waiting.len(), 1);
    assert_eq!(snap.waiting[0].id, t2);
    assert_eq!(snap.active.len(), 1);
    assert_eq!(snap.active[0].0.task, t1);
    assert_eq!(snap.active[0].1.id, t1);
    assert!(snap.merged.is_empty());
    assert_eq!(snap.statuses.len(), 1);
    assert_eq!(
        snap.statuses[&pid("a")],
        (ProfileStatus::NeedsLogin, "why".to_string())
    );
}

#[tokio::test]
async fn notes_roundtrip() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    let n1 = s.add_note(&r.id, "first", 1).await.unwrap();
    let n2 = s.add_note(&r.id, "second", 2).await.unwrap();
    assert!(n2 > n1);
    assert_eq!(
        s.undelivered_notes(&r.id).await.unwrap(),
        vec![(n1, "first".to_string()), (n2, "second".to_string())]
    );
    s.mark_note_delivered(n1, 3).await.unwrap();
    assert_eq!(
        s.undelivered_notes(&r.id).await.unwrap(),
        vec![(n2, "second".to_string())]
    );
}

#[tokio::test]
async fn migration_upgrades_m1_database() {
    let d = tempfile::tempdir().unwrap();
    let mdir = d.path().join("m1");
    std::fs::create_dir(&mdir).unwrap();
    for (name, sql) in [
        ("0001_init.sql", include_str!("../migrations/0001_init.sql")),
        (
            "0002_boot_id.sql",
            include_str!("../migrations/0002_boot_id.sql"),
        ),
        (
            "0003_requests.sql",
            include_str!("../migrations/0003_requests.sql"),
        ),
    ] {
        std::fs::write(mdir.join(name), sql).unwrap();
    }
    let db = d.path().join("herd.db");
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::migrate::Migrator::new(mdir.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tasks (seq, title, prompt, scope, state, created_ms) \
             VALUES (1, 'old', 'p', '[]', 'ready', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }
    let s = Store::open(&db).await.unwrap();
    let t = s.get_task(&TaskId::from_seq(1)).await.unwrap().unwrap();
    assert_eq!(t.kind, TaskKind::Work);
    assert!(t.agents.is_empty() && t.depends_on.is_empty());
    assert_eq!(t.state, TaskState::Ready);
}

#[tokio::test]
async fn claim_skips_task_that_already_has_a_run() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a", "b"]), None)
        .await
        .unwrap();
    // A run exists but the task is still Pending (nothing moved it yet).
    s.create_run(&t, &pid("a")).await.unwrap();
    let runs = s.claim(|_| vec![t.clone()]).await.unwrap();
    assert!(runs.is_empty());
    assert_eq!(s.list_runs(Some(&t)).await.unwrap().len(), 1);
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Pending
    );
}

#[tokio::test]
async fn claim_skips_task_with_unmerged_parent() {
    let (_d, s) = open_tmp().await;
    let p = s.create_plan("g", 1).await.unwrap();
    s.set_plan_state(&p, &[PlanState::Drafting], PlanState::Draft, 2)
        .await
        .unwrap();
    s.approve_plan(&p, &[planned("a", &[]), planned("b", &["a"])], 3)
        .await
        .unwrap();
    let b = TaskId::from_seq(2);
    let runs = s.claim(|_| vec![b.clone()]).await.unwrap();
    assert!(runs.is_empty());
    assert!(s.list_runs(Some(&b)).await.unwrap().is_empty());
    assert_eq!(
        s.get_task(&b).await.unwrap().unwrap().state,
        TaskState::Blocked
    );
}

#[tokio::test]
async fn create_task_queued_rejects_duplicate_agents() {
    let (_d, s) = open_tmp().await;
    let r = s
        .create_task_queued(&new_task("t", &["a", "b", "a"]), None)
        .await;
    assert!(matches!(r, Err(StoreError::InvalidTask(_))), "{r:?}");
    assert!(s.list_tasks().await.unwrap().is_empty());
}

const TOKEN_A: &str = "aa00000000000000000000000000000000000000000000000000000000000001";
const TOKEN_B: &str = "bb00000000000000000000000000000000000000000000000000000000000002";

#[tokio::test]
async fn mcp_token_roundtrip() {
    let (_d, s) = open_tmp().await;
    let (_t, r1) = running_run(&s, "agy").await;
    let (_t, r2) = running_run(&s, "agy2").await;
    // No token stored yet: nothing matches.
    assert!(!s.check_mcp_token(&r1, TOKEN_A).await.unwrap());
    assert!(!s.check_mcp_token(&r1, "").await.unwrap());
    s.set_mcp_token(&r1, TOKEN_A).await.unwrap();
    s.set_mcp_token(&r2, TOKEN_B).await.unwrap();
    assert!(s.check_mcp_token(&r1, TOKEN_A).await.unwrap());
    assert!(s.check_mcp_token(&r2, TOKEN_B).await.unwrap());
    // Another run's token, a prefix, a longer string, an unknown run.
    assert!(!s.check_mcp_token(&r1, TOKEN_B).await.unwrap());
    assert!(!s.check_mcp_token(&r1, &TOKEN_A[..63]).await.unwrap());
    assert!(
        !s.check_mcp_token(&r1, &format!("{TOKEN_A}0"))
            .await
            .unwrap()
    );
    assert!(!s.check_mcp_token(&r1, "").await.unwrap());
    let ghost = RunId::parse("task-99-agy").unwrap();
    assert!(!s.check_mcp_token(&ghost, TOKEN_A).await.unwrap());
    assert!(matches!(
        s.set_mcp_token(&ghost, TOKEN_A).await,
        Err(StoreError::NotFound(_))
    ));
    // A new run has no per-run prompt.
    assert_eq!(s.get_run(&r1).await.unwrap().unwrap().prompt, None);
}

#[tokio::test]
async fn token_rejected_for_finished_run() {
    for end in [
        RunState::Done {
            verify_passed: Some(true),
        },
        RunState::Failed(FailureKind::TaskFailed),
        RunState::Aborted,
    ] {
        let (_d, s) = open_tmp().await;
        let (_t, r) = running_run(&s, "agy").await;
        s.set_mcp_token(&r, TOKEN_A).await.unwrap();
        assert!(s.check_mcp_token(&r, TOKEN_A).await.unwrap());
        if matches!(end, RunState::Done { .. }) {
            s.set_run_state(&r, &RunState::Verifying).await.unwrap();
        }
        s.set_run_state(&r, &end).await.unwrap();
        assert!(!s.check_mcp_token(&r, TOKEN_A).await.unwrap(), "{end:?}");
    }
}

#[tokio::test]
async fn migration_upgrades_m2_database() {
    let d = tempfile::tempdir().unwrap();
    let mdir = d.path().join("m2");
    std::fs::create_dir(&mdir).unwrap();
    for (name, sql) in [
        ("0001_init.sql", include_str!("../migrations/0001_init.sql")),
        (
            "0002_boot_id.sql",
            include_str!("../migrations/0002_boot_id.sql"),
        ),
        (
            "0003_requests.sql",
            include_str!("../migrations/0003_requests.sql"),
        ),
        (
            "0004_plans.sql",
            include_str!("../migrations/0004_plans.sql"),
        ),
    ] {
        std::fs::write(mdir.join(name), sql).unwrap();
    }
    let db = d.path().join("herd.db");
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::migrate::Migrator::new(mdir.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tasks (seq, title, prompt, scope, state, created_ms) \
             VALUES (1, 'old', 'p', '[]', 'running', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, task_seq, profile, state, started_ms) \
             VALUES ('task-1-c', 1, 'c', 'running', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }
    let s = Store::open(&db).await.unwrap();
    let r = RunId::parse("task-1-c").unwrap();
    let rec = s.get_run(&r).await.unwrap().unwrap();
    assert_eq!(rec.prompt, None);
    assert_eq!(rec.state, RunState::Running);
    assert!(!s.check_mcp_token(&r, TOKEN_A).await.unwrap());
    s.set_mcp_token(&r, TOKEN_A).await.unwrap();
    assert!(s.check_mcp_token(&r, TOKEN_A).await.unwrap());
}

/// A claimed task whose only run (on "a") has failed: task Ready.
async fn failed_task(s: &Store) -> (TaskId, RunId) {
    let t = s
        .create_task_queued(&new_task("t", &["a"]), None)
        .await
        .unwrap();
    let runs = s.claim(|_| vec![t.clone()]).await.unwrap();
    let r = runs[0].id.clone();
    s.set_run_state(&r, &RunState::Running).await.unwrap();
    s.set_run_state(&r, &RunState::Failed(FailureKind::TaskFailed))
        .await
        .unwrap();
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Ready
    );
    (t, r)
}

#[tokio::test]
async fn reassign_creates_run_with_prompt() {
    let (_d, s) = open_tmp().await;
    let (t, old) = failed_task(&s).await;
    let mut seen = false;
    let run = s
        .reassign_run(&t, &pid("b"), "carry on", |snap| {
            seen = snap.active.is_empty();
            Ok(())
        })
        .await
        .unwrap();
    assert!(seen, "pick sees the snapshot without the finished run");
    assert_eq!(run.id.as_str(), "task-1-b");
    assert_eq!(run.state, RunState::Starting);
    assert_eq!(run.prompt.as_deref(), Some("carry on"));
    assert_eq!(
        s.get_run(&run.id).await.unwrap().unwrap().prompt.as_deref(),
        Some("carry on")
    );
    assert_eq!(s.get_run(&old).await.unwrap().unwrap().prompt, None);
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Running
    );
    // A second run on the same profile is refused.
    assert!(matches!(
        s.reassign_run(&t, &pid("b"), "again", |_| Ok(())).await,
        Err(StoreError::InvalidTask(_))
    ));
}

#[tokio::test]
async fn reassign_clears_conflict_pick() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a"]), None)
        .await
        .unwrap();
    let r = s.claim(|_| vec![t.clone()]).await.unwrap()[0].id.clone();
    s.set_run_state(&r, &RunState::Running).await.unwrap();
    s.set_run_state(
        &r,
        &RunState::Done {
            verify_passed: Some(true),
        },
    )
    .await
    .unwrap();
    s.set_task_picked(&t, Some(&r)).await.unwrap();
    // Picked without a conflict cannot be reassigned.
    assert!(matches!(
        s.reassign_run(&t, &pid("b"), "p", |_| Ok(())).await,
        Err(StoreError::TaskState { .. })
    ));
    s.set_task_conflict(&t, true).await.unwrap();
    let run = s
        .reassign_run(&t, &pid("b"), "p", |_| Ok(()))
        .await
        .unwrap();
    let task = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Running);
    assert_eq!(task.picked_run, None);
    assert!(!task.conflict);
    // Once the new run ends the task is Ready again.
    s.set_run_state(&run.id, &RunState::Aborted).await.unwrap();
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Ready
    );
}

#[tokio::test]
async fn reassign_refused_by_pick() {
    let (_d, s) = open_tmp().await;
    let (t, _) = failed_task(&s).await;
    let err = s
        .reassign_run(&t, &pid("b"), "p", |_| Err("max_parallel reached".into()))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, StoreError::Refused(why) if why == "max_parallel reached"),
        "{err:?}"
    );
    assert_eq!(s.list_runs(Some(&t)).await.unwrap().len(), 1);
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Ready
    );
}

#[tokio::test]
async fn task_pr_url_roundtrip() {
    let (_d, s) = open_tmp().await;
    let (t, _run) = running_run(&s, "a").await;
    assert_eq!(s.get_task(&t).await.unwrap().unwrap().pr_url, None);
    s.set_task_pr_url(&t, Some("https://example.invalid/pr/1"))
        .await
        .unwrap();
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().pr_url.as_deref(),
        Some("https://example.invalid/pr/1")
    );
    s.set_task_pr_url(&t, None).await.unwrap();
    assert_eq!(s.get_task(&t).await.unwrap().unwrap().pr_url, None);
}

#[tokio::test]
async fn pr_url_cleared_when_picked_run_changes() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a", "b"]), None)
        .await
        .unwrap();
    let runs: Vec<RunId> = s
        .claim(|_| vec![t.clone()])
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for r in &runs {
        s.set_run_state(r, &RunState::Running).await.unwrap();
        s.set_run_state(
            r,
            &RunState::Done {
                verify_passed: Some(true),
            },
        )
        .await
        .unwrap();
    }
    let url = || Some("https://example.invalid/pr/1");
    let get = || async { s.get_task(&t).await.unwrap().unwrap().pr_url };
    s.set_task_picked(&t, Some(&runs[0])).await.unwrap();
    s.set_task_pr_url(&t, url()).await.unwrap();
    // Re-picking the same run keeps the pull request.
    s.set_task_picked(&t, Some(&runs[0])).await.unwrap();
    assert_eq!(get().await.as_deref(), url());
    // Another run: the pull request belonged to the first one.
    s.set_task_picked(&t, Some(&runs[1])).await.unwrap();
    assert_eq!(get().await, None);
    // Unpicking clears it too.
    s.set_task_pr_url(&t, url()).await.unwrap();
    s.set_task_picked(&t, None).await.unwrap();
    assert_eq!(get().await, None);
    // The reassign reset clears it.
    s.set_task_picked(&t, Some(&runs[0])).await.unwrap();
    s.set_task_pr_url(&t, url()).await.unwrap();
    s.set_task_conflict(&t, true).await.unwrap();
    s.reassign_run(&t, &pid("c"), "p", |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(get().await, None);
}

#[tokio::test]
async fn cancel_queued_task_discards() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a"]), None)
        .await
        .unwrap();
    s.cancel_queued_task(&t).await.unwrap();
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Discarded
    );
    // A second cancel reports the state it found.
    match s.cancel_queued_task(&t).await {
        Err(StoreError::TaskState { state, .. }) => assert_eq!(state, "discarded"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn cancel_refuses_task_with_run() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a"]), None)
        .await
        .unwrap();
    let runs = s.claim(|_| vec![t.clone()]).await.unwrap();
    assert_eq!(runs.len(), 1);
    match s.cancel_queued_task(&t).await {
        Err(StoreError::TaskState { task, state }) => {
            assert_eq!(task, "task-1");
            assert_eq!(state, "running");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        s.get_task(&t).await.unwrap().unwrap().state,
        TaskState::Running
    );
    // Pending but with a run row (state not yet recomputed): "started".
    let t2 = s
        .create_task_queued(&new_task("u", &["a"]), None)
        .await
        .unwrap();
    s.create_run(&t2, &pid("a")).await.unwrap();
    match s.cancel_queued_task(&t2).await {
        Err(StoreError::TaskState { state, .. }) => assert_eq!(state, "started"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn edit_queued_task_updates_fields() {
    let (_d, s) = open_tmp().await;
    let mut nt = new_task("old", &["a"]);
    nt.scope = vec!["src".into()];
    let t = s.create_task_queued(&nt, None).await.unwrap();
    s.edit_queued_task(
        &t,
        &herd_store::TaskEdit {
            title: Some("new".into()),
            agents: Some(vec![pid("b"), pid("c")]),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let r = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!(r.title, "new");
    assert_eq!(r.prompt, "do old", "prompt untouched");
    assert_eq!(r.scope, vec!["src".to_string()]);
    assert_eq!(r.agents, vec![pid("b"), pid("c")]);
    assert!(!r.allow_overlap);
    s.edit_queued_task(
        &t,
        &herd_store::TaskEdit {
            prompt: Some("p".into()),
            scope: Some(vec![]),
            allow_overlap: Some(true),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let r = s.get_task(&t).await.unwrap().unwrap();
    assert_eq!((r.title.as_str(), r.prompt.as_str()), ("new", "p"));
    assert!(r.scope.is_empty() && r.allow_overlap);
    assert_eq!(r.agents, vec![pid("b"), pid("c")]);
    // Duplicate agents are refused, nothing changes.
    let e = s
        .edit_queued_task(
            &t,
            &herd_store::TaskEdit {
                agents: Some(vec![pid("a"), pid("a")]),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(e, Err(StoreError::InvalidTask(_))), "{e:?}");
    assert_eq!(s.get_task(&t).await.unwrap().unwrap().agents.len(), 2);
}

#[tokio::test]
async fn edit_refuses_running_task() {
    let (_d, s) = open_tmp().await;
    let t = s
        .create_task_queued(&new_task("t", &["a"]), None)
        .await
        .unwrap();
    s.claim(|_| vec![t.clone()]).await.unwrap();
    let e = s
        .edit_queued_task(
            &t,
            &herd_store::TaskEdit {
                title: Some("x".into()),
                ..Default::default()
            },
        )
        .await;
    match e {
        Err(StoreError::TaskState { state, .. }) => assert_eq!(state, "running"),
        other => panic!("{other:?}"),
    }
    assert_eq!(s.get_task(&t).await.unwrap().unwrap().title, "t");
}

async fn approved_plan(s: &Store, tasks: &[PlannedTask]) -> PlanId {
    let p = s.create_plan("g", 1).await.unwrap();
    s.set_plan_state(&p, &[PlanState::Drafting], PlanState::Draft, 2)
        .await
        .unwrap();
    s.approve_plan(&p, tasks, 3).await.unwrap();
    p
}

#[tokio::test]
async fn amend_plan_inserts_with_deps_on_existing() {
    let (_d, s) = open_tmp().await;
    let p = approved_plan(&s, &[planned("a", &[])]).await;
    let a = TaskId::from_seq(1);
    let r = s.create_run(&a, &pid("a")).await.unwrap();
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    s.set_run_state(
        &r.id,
        &RunState::Done {
            verify_passed: None,
        },
    )
    .await
    .unwrap();
    s.set_task_picked(&a, Some(&r.id)).await.unwrap();
    s.set_task_merged(&a).await.unwrap();
    let amend = PlanAmendment {
        add: vec![planned("n", &["a"])],
        ..Default::default()
    };
    let ids = s.amend_plan(&p, &amend, 9).await.unwrap();
    assert_eq!(ids, vec![("n".to_string(), TaskId::from_seq(2))]);
    let n = s.get_task(&ids[0].1).await.unwrap().unwrap();
    assert_eq!(n.state, TaskState::Blocked);
    assert_eq!(n.depends_on, vec![a]);
    assert_eq!(n.plan, Some(p));
    assert_eq!(n.plan_task.as_deref(), Some("n"));
    s.claim(|_| vec![]).await.unwrap();
    assert_eq!(
        s.get_task(&ids[0].1).await.unwrap().unwrap().state,
        TaskState::Pending
    );
}

#[tokio::test]
async fn amend_plan_updates_and_cancels() {
    let (_d, s) = open_tmp().await;
    let p = approved_plan(&s, &[planned("a", &[]), planned("b", &["a"])]).await;
    let mut changed = planned("a", &[]);
    changed.task.title = "new title".into();
    let amend = PlanAmendment {
        update: vec![(TaskId::from_seq(1), changed)],
        cancel: vec![TaskId::from_seq(2)],
        ..Default::default()
    };
    s.amend_plan(&p, &amend, 9).await.unwrap();
    let a = s.get_task(&TaskId::from_seq(1)).await.unwrap().unwrap();
    assert_eq!(a.title, "new title");
    assert_eq!(a.state, TaskState::Pending);
    assert_eq!(
        s.get_task(&TaskId::from_seq(2))
            .await
            .unwrap()
            .unwrap()
            .state,
        TaskState::Discarded
    );
}

#[tokio::test]
async fn amend_plan_refuses_foreign_task() {
    let (_d, s) = open_tmp().await;
    let p = approved_plan(&s, &[planned("a", &[])]).await;
    let loose = s.create_task("loose", "p", &[]).await.unwrap();
    let amend = PlanAmendment {
        add: vec![planned("n", &[])],
        cancel: vec![loose.clone()],
        ..Default::default()
    };
    let e = s.amend_plan(&p, &amend, 9).await.unwrap_err();
    assert!(e.to_string().contains("does not belong to plan"), "{e}");
    assert!(e.to_string().contains(loose.as_str()), "{e}");
    assert_eq!(s.list_tasks().await.unwrap().len(), 2);
    assert_eq!(
        s.get_task(&loose).await.unwrap().unwrap().state,
        TaskState::Pending
    );
}

#[tokio::test]
async fn amend_is_atomic_when_a_task_started_meanwhile() {
    let (_d, s) = open_tmp().await;
    let p = approved_plan(&s, &[planned("a", &[])]).await;
    let a = TaskId::from_seq(1);
    s.claim(|_| vec![a.clone()]).await.unwrap();
    let mut changed = planned("a", &[]);
    changed.task.title = "new".into();
    let amend = PlanAmendment {
        add: vec![planned("n", &[])],
        update: vec![(a.clone(), changed)],
        cancel: vec![],
    };
    match s.amend_plan(&p, &amend, 9).await {
        Err(StoreError::TaskState { task, .. }) => assert_eq!(task, "task-1"),
        other => panic!("{other:?}"),
    }
    assert_eq!(s.list_tasks().await.unwrap().len(), 1);
    assert_ne!(s.get_task(&a).await.unwrap().unwrap().title, "new");
}

#[tokio::test]
async fn amend_plan_requires_approved() {
    let (_d, s) = open_tmp().await;
    let p = s.create_plan("g", 1).await.unwrap();
    assert!(matches!(
        s.amend_plan(&p, &PlanAmendment::default(), 1).await,
        Err(StoreError::InvalidPlanState(PlanState::Drafting))
    ));
}

#[tokio::test]
async fn set_profile_status_if_guards_transitions() {
    let (_d, s) = open_tmp().await;
    let a = pid("a");
    let un = ProfileStatus::Unavailable;
    let ok = ProfileStatus::Ok;
    // No row counts as ok: marking inserts, recovery does not.
    assert!(!s.set_profile_status_if(&a, true, &ok, "", 1).await.unwrap());
    assert!(
        s.set_profile_status_if(&a, false, &un, "gone", 2)
            .await
            .unwrap()
    );
    assert_eq!(s.get_profile_status(&a).await.unwrap(), (un, "gone".into()));
    // Marking again is allowed; recovery only from unavailable.
    assert!(
        s.set_profile_status_if(&a, false, &un, "still", 3)
            .await
            .unwrap()
    );
    assert!(s.set_profile_status_if(&a, true, &ok, "", 4).await.unwrap());
    assert_eq!(s.get_profile_status(&a).await.unwrap().0, ok);
    assert!(!s.set_profile_status_if(&a, true, &ok, "", 5).await.unwrap());
    // Protected statuses are kept.
    for keep in [
        ProfileStatus::NeedsLogin,
        ProfileStatus::UnsafeAutoApprove,
        ProfileStatus::Cooldown { until_ms: 100 },
    ] {
        s.set_profile_status(&a, &keep, "x", 10).await.unwrap();
        assert!(
            !s.set_profile_status_if(&a, false, &un, "no", 50)
                .await
                .unwrap()
        );
        assert!(
            !s.set_profile_status_if(&a, true, &ok, "", 50)
                .await
                .unwrap()
        );
        assert_eq!(s.get_profile_status(&a).await.unwrap().0, keep);
    }
    // An expired cooldown may be marked.
    assert!(
        s.set_profile_status_if(&a, false, &un, "late", 100)
            .await
            .unwrap()
    );
    assert_eq!(s.get_profile_status(&a).await.unwrap().0, un);
}

async fn lost_run(s: &Store) -> herd_core::ids::RunId {
    let t = s.create_task("t", "p", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    s.set_run_state(&r.id, &RunState::Failed(FailureKind::SupervisorLost))
        .await
        .unwrap();
    r.id
}

#[tokio::test]
async fn session_id_round_trips() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("t", "p", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    assert_eq!(r.session_id, None);
    s.set_session_id(&r.id, "s1").await.unwrap();
    let got = s.get_run(&r.id).await.unwrap().unwrap();
    assert_eq!(got.session_id.as_deref(), Some("s1"));
    assert_eq!(got.resumes, 0);
    s.set_session_id(&r.id, "s2").await.unwrap();
    let got = s.get_run(&r.id).await.unwrap().unwrap();
    assert_eq!(got.session_id.as_deref(), Some("s2"));
}

#[tokio::test]
async fn resume_run_restarts_lost_run() {
    let (_d, s) = open_tmp().await;
    let id = lost_run(&s).await;
    s.set_session_id(&id, "s1").await.unwrap();
    let r = s.resume_run(&id, |_| Ok(())).await.unwrap();
    assert_eq!(r.state, RunState::Starting);
    assert_eq!(r.resumes, 1);
    assert_eq!(r.ended_ms, None);
    assert_eq!(r.session_id.as_deref(), Some("s1"));
    // Fresh heartbeat and no boot id: the run must not look lost before the
    // new supervisor registers.
    assert!(r.heartbeat_ms.is_some());
    assert_eq!(r.boot_id, None);
    assert_eq!(s.get_run(&id).await.unwrap().unwrap(), r);
    assert_eq!(s.list_tasks().await.unwrap()[0].state, TaskState::Running);
}

#[tokio::test]
async fn resume_run_refuses_other_states() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("t", "p", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    s.set_session_id(&r.id, "s1").await.unwrap();
    match s.resume_run(&r.id, |_| Ok(())).await {
        Err(StoreError::RunState { state, .. }) => assert_eq!(state, "starting"),
        other => panic!("{other:?}"),
    }
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    s.set_run_state(&r.id, &RunState::Verifying).await.unwrap();
    s.set_run_state(
        &r.id,
        &RunState::Done {
            verify_passed: Some(true),
        },
    )
    .await
    .unwrap();
    match s.resume_run(&r.id, |_| Ok(())).await {
        Err(StoreError::RunState { state, .. }) => assert_eq!(state, "done"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn resume_run_refuses_unknown_run() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("t", "p", &[]).await.unwrap();
    let missing = herd_core::ids::RunId::new(&t, &pid("nobody"));
    assert!(matches!(
        s.resume_run(&missing, |_| Ok(())).await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn resume_run_refuses_wrong_task_state() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("t", "p", &[]).await.unwrap();
    let done = s.create_run(&t, &pid("a")).await.unwrap();
    let lost = s.create_run(&t, &pid("b")).await.unwrap();
    s.set_session_id(&lost.id, "s1").await.unwrap();
    s.set_run_state(&lost.id, &RunState::Failed(FailureKind::SupervisorLost))
        .await
        .unwrap();
    s.set_run_state(&done.id, &RunState::Running).await.unwrap();
    s.set_run_state(&done.id, &RunState::Verifying)
        .await
        .unwrap();
    s.set_run_state(
        &done.id,
        &RunState::Done {
            verify_passed: Some(true),
        },
    )
    .await
    .unwrap();
    s.set_task_picked(&t, Some(&done.id)).await.unwrap();
    s.set_task_merged(&t).await.unwrap();
    assert!(matches!(
        s.resume_run(&lost.id, |_| Ok(())).await,
        Err(StoreError::TaskState { .. })
    ));
}

#[tokio::test]
async fn resume_run_needs_session() {
    let (_d, s) = open_tmp().await;
    let id = lost_run(&s).await;
    assert!(matches!(
        s.resume_run(&id, |_| Ok(())).await,
        Err(StoreError::InvalidTask(_))
    ));
    assert_eq!(
        s.get_run(&id).await.unwrap().unwrap().state,
        RunState::Failed(FailureKind::SupervisorLost)
    );
}

#[tokio::test]
async fn resume_run_refused_by_pick() {
    let (_d, s) = open_tmp().await;
    let id = lost_run(&s).await;
    s.set_session_id(&id, "s1").await.unwrap();
    match s
        .resume_run(&id, |_| Err("max_parallel reached".into()))
        .await
    {
        Err(StoreError::Refused(m)) => assert_eq!(m, "max_parallel reached"),
        other => panic!("{other:?}"),
    }
    let got = s.get_run(&id).await.unwrap().unwrap();
    assert_eq!(got.state, RunState::Failed(FailureKind::SupervisorLost));
    assert_eq!(got.resumes, 0);
}

#[tokio::test]
async fn find_profile_status_none_without_row() {
    let (_d, s) = open_tmp().await;
    assert_eq!(s.find_profile_status(&pid("a")).await.unwrap(), None);
    s.set_profile_status(&pid("a"), &ProfileStatus::Ok, "", 1)
        .await
        .unwrap();
    assert_eq!(
        s.find_profile_status(&pid("a")).await.unwrap(),
        Some((ProfileStatus::Ok, String::new()))
    );
}
