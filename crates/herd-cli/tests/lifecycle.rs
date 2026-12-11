mod common;

use std::time::{Duration, Instant};

use common::{TestEnv, now_ms};
use herd_cli::lifecycle::reap_stale;
use herd_core::state::{FailureKind, RunState};
use predicates::prelude::*;
use predicates::str::contains;

fn group_gone(pgid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

async fn wait_group_gone(pgid: i32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !group_gone(pgid) {
        assert!(
            Instant::now() < deadline,
            "process group {pgid} still alive"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Kills the supervisor with SIGKILL and reaps the zombie.
///
/// The supervisor here was spawned by this test process, so it is our child:
/// without `waitpid` it would stay a zombie and `kill(pid, 0)` would still
/// succeed, making `reap_stale` think it is alive. In production the CLI that
/// spawns supervisors exits immediately, so this never applies.
fn kill_supervisor(pid: i32) {
    // SAFETY: plain signal + waitpid on our own child.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        let mut st = 0;
        libc::waitpid(pid, &mut st, 0);
    }
}

#[tokio::test]
async fn abort_stops_agent_and_keeps_worktree() {
    // Ignores SIGTERM, so abort must escalate to SIGKILL.
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "trap '' TERM; sleep 60"]);
    let run = env.start_run("e").await;
    let pgid = env
        .wait_until(&run, |r| {
            r.state == RunState::Running && r.agent_pgid.is_some()
        })
        .await
        .agent_pgid
        .unwrap();
    let t0 = Instant::now();
    env.herd(["abort", "task-1"]).assert().success();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Aborted, "{}", env.supervisor_log(&run));
    assert!(t0.elapsed() < Duration::from_secs(20), "{:?}", t0.elapsed());
    assert!(r.worktree.unwrap().exists());
    // The supervisor forgets the pgid once the group is dead.
    assert_eq!(r.agent_pgid, None);
    wait_group_gone(pgid).await;
}

#[tokio::test]
async fn abort_with_agent_filter_and_errors() {
    let env = TestEnv::with_exec_profiles(&[("a", "sleep 60"), ("b", "sleep 60")]);
    env.herd(["task", "add", "T", "--agents", "a,b"])
        .assert()
        .success();
    env.herd(["abort", "task-9"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("task-9"));
    env.herd(["abort", "task-1", "--agent", "zzz"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("zzz"));
    let store = env.store().await;
    let runs = store.list_runs(None).await.unwrap();
    let ra = runs
        .iter()
        .find(|r| r.profile.as_str() == "a")
        .unwrap()
        .id
        .clone();
    let rb = runs
        .iter()
        .find(|r| r.profile.as_str() == "b")
        .unwrap()
        .id
        .clone();
    env.wait_until(&ra, |r| r.state == RunState::Running).await;
    env.wait_until(&rb, |r| r.state == RunState::Running).await;
    env.herd(["abort", "task-1", "--agent", "a"])
        .assert()
        .success();
    assert_eq!(env.wait_terminal(&ra).await.state, RunState::Aborted);
    assert_eq!(
        store.get_run(&rb).await.unwrap().unwrap().state,
        RunState::Running
    );
    // Nothing active left for `a`.
    env.herd(["abort", "task-1", "--agent", "a"])
        .assert()
        .failure()
        .code(1);
}

#[tokio::test]
async fn abort_before_agent_starts_aborts_the_run() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "60"]);
    let run = env.new_run("e").await; // Starting, no supervisor yet
    let store = env.store().await;
    let id = store.get_run(&run).await.unwrap().unwrap().task;
    store.request_abort(&run).await.unwrap();
    herd_cli::supervisor::spawn_supervisor_with_exe(
        std::path::Path::new(env!("CARGO_BIN_EXE_herd")),
        &env.paths,
        &run,
    )
    .unwrap();
    env.herd(["abort", id.as_str()]).assert().success();
    assert_eq!(env.wait_terminal(&run).await.state, RunState::Aborted);
}

#[tokio::test]
async fn killed_supervisor_is_reaped_and_orphan_killed() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "300"]);
    let run = env.start_run("e").await;
    let r = env
        .wait_until(&run, |r| {
            r.state == RunState::Running && r.agent_pgid.is_some()
        })
        .await;
    let pgid = r.agent_pgid.unwrap();
    kill_supervisor(r.supervisor_pid.unwrap());
    let store = env.store().await;
    let now = now_ms();
    store.heartbeat(&run, now - 31_000).await.unwrap();
    let reaped = reap_stale(&store, now).await.unwrap();
    assert_eq!(reaped, vec![run.clone()]);
    let r = store.get_run(&run).await.unwrap().unwrap();
    assert_eq!(r.state, RunState::Failed(FailureKind::SupervisorLost));
    wait_group_gone(pgid).await;
    // Idempotent.
    assert!(reap_stale(&store, now_ms()).await.unwrap().is_empty());
}

#[tokio::test]
async fn status_reaps_dead_supervisor() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "300"]);
    let run = env.start_run("e").await;
    let r = env
        .wait_until(&run, |r| {
            r.state == RunState::Running && r.agent_pgid.is_some()
        })
        .await;
    kill_supervisor(r.supervisor_pid.unwrap());
    env.store()
        .await
        .heartbeat(&run, now_ms() - 31_000)
        .await
        .unwrap();
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("Failed").and(contains("SupervisorLost")));
    wait_group_gone(r.agent_pgid.unwrap()).await;
}

#[tokio::test]
async fn logs_follow_does_not_wait_forever_on_dead_run() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "echo hi; sleep 300"]);
    let run = env.start_run("e").await;
    let r = env
        .wait_until(&run, |r| {
            r.state == RunState::Running && r.agent_pgid.is_some()
        })
        .await;
    kill_supervisor(r.supervisor_pid.unwrap());
    env.store()
        .await
        .heartbeat(&run, now_ms() - 31_000)
        .await
        .unwrap();
    env.herd(["logs", "task-1", "-f"])
        .timeout(Duration::from_secs(20))
        .assert()
        .success();
    assert_eq!(
        env.store()
            .await
            .get_run(&run)
            .await
            .unwrap()
            .unwrap()
            .state,
        RunState::Failed(FailureKind::SupervisorLost)
    );
}

#[tokio::test]
async fn live_run_with_old_heartbeat_but_alive_supervisor_is_not_reaped() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "300"]);
    let run = env.start_run("e").await;
    env.wait_until(&run, |r| {
        r.state == RunState::Running && r.agent_pgid.is_some()
    })
    .await;
    let store = env.store().await;
    // Pretend a minute has passed: the heartbeat is stale, the supervisor is alive.
    let reaped = reap_stale(&store, now_ms() + 60_000).await.unwrap();
    assert!(reaped.is_empty());
    assert_eq!(
        store.get_run(&run).await.unwrap().unwrap().state,
        RunState::Running
    );
}

#[tokio::test]
async fn run_whose_supervisor_never_registered_is_reaped_after_30s() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    let run = env.new_run("e").await; // Starting, supervisor_pid None
    let store = env.store().await;
    let started = store.get_run(&run).await.unwrap().unwrap().started_ms;
    assert!(
        reap_stale(&store, started + 5_000)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        reap_stale(&store, started + 31_000).await.unwrap(),
        vec![run.clone()]
    );
    assert_eq!(
        store.get_run(&run).await.unwrap().unwrap().state,
        RunState::Failed(FailureKind::SupervisorLost)
    );
}

#[tokio::test]
async fn clean_removes_aborted_worktrees_only() {
    let env = TestEnv::with_exec_profiles(&[("s", "sleep 60"), ("d", "echo done")]);
    // Disjoint scopes: both run at once (empty scopes would overlap).
    env.herd(["task", "add", "Slow", "--agents", "s", "--scope", "slow"])
        .assert()
        .success();
    env.herd(["task", "add", "Quick", "--agents", "d", "--scope", "quick"])
        .assert()
        .success();
    env.wait_task_ready("task-2").await;
    let store = env.store().await;
    let runs = store.list_runs(None).await.unwrap();
    let slow = runs
        .iter()
        .find(|r| r.profile.as_str() == "s")
        .unwrap()
        .id
        .clone();
    env.wait_until(&slow, |r| r.state == RunState::Running)
        .await;
    env.herd(["abort", "task-1"]).assert().success();
    env.wait_terminal(&slow).await;
    let runs = store.list_runs(None).await.unwrap();
    let wt_of = |p: &str| {
        runs.iter()
            .find(|r| r.profile.as_str() == p)
            .unwrap()
            .worktree
            .clone()
            .unwrap()
    };
    let (aborted_wt, done_wt) = (wt_of("s"), wt_of("d"));
    assert!(aborted_wt.exists() && done_wt.exists());

    env.herd(["clean"])
        .assert()
        .success()
        .stdout(contains("removed 1 worktree"));
    assert!(!aborted_wt.exists());
    assert!(done_wt.exists());
    let branches = std::process::Command::new("git")
        .arg("-C")
        .arg(&env.repo)
        .args(["branch", "--list", "herd/*"])
        .output()
        .unwrap();
    let branches = String::from_utf8_lossy(&branches.stdout);
    assert!(branches.contains("herd/task-1/s"), "{branches}");
    // Second clean: nothing left to remove.
    env.herd(["clean"])
        .assert()
        .success()
        .stdout(contains("removed 0 worktree"));
}

/// An unrelated process in its own group, standing in for whatever reused a
/// recorded pid/pgid after a reboot. Killed on drop.
struct Bystander(std::process::Child);

impl Bystander {
    fn spawn() -> Self {
        use std::os::unix::process::CommandExt;
        Self(
            std::process::Command::new("sleep")
                .arg("60")
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }
    fn pgid(&self) -> i32 {
        self.0.id() as i32
    }
    fn alive(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Bystander {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Records a run as if its supervisor and agent ran in an earlier boot whose
/// pid and pgid now belong to live, unrelated processes.
async fn record_previous_boot(env: &TestEnv, run: &herd_core::ids::RunId, pgid: i32) {
    let store = env.store().await;
    store
        .set_processes(
            run,
            std::process::id() as i32,
            Some(pgid),
            Some("boot-that-is-not-this-one"),
        )
        .await
        .unwrap();
    // Fresh heartbeat and a live supervisor pid: only the boot id says it is dead.
    store.heartbeat(run, now_ms()).await.unwrap();
}

#[tokio::test]
async fn run_from_previous_boot_is_reaped_without_signalling() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "60"]);
    let run = env.new_run("e").await;
    let mut bystander = Bystander::spawn();
    record_previous_boot(&env, &run, bystander.pgid()).await;
    let store = env.store().await;
    assert_eq!(
        reap_stale(&store, now_ms()).await.unwrap(),
        vec![run.clone()]
    );
    assert_eq!(
        store.get_run(&run).await.unwrap().unwrap().state,
        RunState::Failed(FailureKind::SupervisorLost)
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        bystander.alive(),
        "a reused pgid from a previous boot was signalled"
    );
}

#[tokio::test]
async fn abort_of_run_from_previous_boot_marks_aborted_without_signalling() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "60"]);
    let run = env.new_run("e").await;
    let mut bystander = Bystander::spawn();
    record_previous_boot(&env, &run, bystander.pgid()).await;
    let t0 = Instant::now();
    env.herd(["abort", "task-1"]).assert().success();
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(
        env.store()
            .await
            .get_run(&run)
            .await
            .unwrap()
            .unwrap()
            .state,
        RunState::Aborted
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        bystander.alive(),
        "a reused pgid from a previous boot was signalled"
    );
}

#[tokio::test]
async fn reap_expires_pending_requests() {
    use herd_core::request::{Ask, RequestKind, RequestState};
    let env = TestEnv::with_exec_profile("e", &["sleep", "300"]);
    let run = env.start_run("e").await;
    let r = env
        .wait_until(&run, |r| {
            r.state == RunState::Running && r.agent_pgid.is_some()
        })
        .await;
    let store = env.store().await;
    let ask = Ask {
        kind: RequestKind::Question,
        summary: "which db?".into(),
        detail: serde_json::json!({}),
        command: None,
        paths: vec![],
    };
    let req = store.create_request(&run, &ask, now_ms()).await.unwrap();
    kill_supervisor(r.supervisor_pid.unwrap());
    store.heartbeat(&run, now_ms() - 31_000).await.unwrap();
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("SupervisorLost"));
    let r = store.get_run(&run).await.unwrap().unwrap();
    assert_eq!(r.state, RunState::Failed(FailureKind::SupervisorLost));
    let q = store.get_request(req).await.unwrap().unwrap();
    assert_eq!(q.state, RequestState::Expired);
    wait_group_gone(r.agent_pgid.unwrap()).await;
}

#[tokio::test]
async fn status_expires_pending_requests_of_terminal_runs() {
    use herd_core::request::{Ask, RequestKind, RequestState};
    let env = TestEnv::with_exec_profile("e", &["sleep", "300"]);
    let run = env.new_run("e").await;
    let store = env.store().await;
    store.set_run_state(&run, &RunState::Running).await.unwrap();
    let ask = Ask {
        kind: RequestKind::Command,
        summary: "x".into(),
        detail: serde_json::json!({}),
        command: Some("x".into()),
        paths: vec![],
    };
    let req = store.create_request(&run, &ask, now_ms()).await.unwrap();
    store.set_run_state(&run, &RunState::Aborted).await.unwrap();
    assert_eq!(
        store.get_request(req).await.unwrap().unwrap().state,
        RequestState::Pending
    );
    env.herd(["status"]).assert().success();
    assert_eq!(
        store.get_request(req).await.unwrap().unwrap().state,
        RequestState::Expired
    );
}

#[tokio::test]
async fn clean_removes_unpicked_worktrees() {
    let env = TestEnv::with_exec_profiles(&[("a", "echo 1 > x"), ("b", "echo 2 > y")]);
    env.herd(["task", "add", "T", "--agents", "a,b"])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;
    let (wt_a, wt_b) = (
        env.repo.join(".herd/worktrees/task-1-a"),
        env.repo.join(".herd/worktrees/task-1-b"),
    );
    assert!(wt_a.exists() && wt_b.exists());
    // Ready, nothing picked yet: nothing to clean.
    env.herd(["clean"])
        .assert()
        .success()
        .stdout(contains("removed 0 worktree"));
    env.herd(["pick", "task-1", "a"]).assert().success();
    env.herd(["clean"])
        .assert()
        .success()
        .stdout(contains("removed 1 worktree"));
    assert!(wt_a.exists());
    assert!(!wt_b.exists());
    assert!(
        !env.git_stdout(&["branch", "--list", "herd/task-1/b"])
            .is_empty()
    );
}
