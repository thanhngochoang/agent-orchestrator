mod common;

use std::path::Path;
use std::time::Duration;

use common::TestEnv;
use herd_cli::supervisor::spawn_supervisor_with_exe;
use herd_core::ids::RunId;
use herd_core::state::{FailureKind, RunState};

fn herd_exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_herd"))
}

fn spawn(env: &TestEnv, run: &RunId) -> u32 {
    spawn_supervisor_with_exe(herd_exe(), &env.paths, run).unwrap()
}

#[tokio::test]
async fn exec_run_produces_transcript_diff_and_done() {
    let env = TestEnv::with_exec_profile(
        "e",
        &["sh", "-c", "echo hello; echo oops >&2; echo data > out.txt"],
    );
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: None
        },
        "{}",
        env.supervisor_log(&run)
    );
    assert_eq!(r.exit_code, Some(0));
    // The agent group is dead and its pgid cleared, so nothing can signal a reused pgid.
    assert!(r.supervisor_pid.is_some() && r.agent_pgid.is_none());
    let wt = r.worktree.clone().unwrap();
    assert!(wt.ends_with(".herd/worktrees/task-1-e"), "{wt:?}");
    assert_eq!(r.branch.as_deref(), Some("herd/task-1/e"));
    let t = env.transcript(&run);
    assert!(
        t.iter()
            .any(|l| l["stream"] == "stdout" && l["line"] == "hello")
    );
    assert!(
        t.iter()
            .any(|l| l["stream"] == "stderr" && l["line"] == "oops")
    );
    assert!(t.iter().all(|l| l["t_ms"].is_i64()));
    assert!(env.diff(&run).contains("out.txt"));
    assert!(!env.repo.join("out.txt").exists());
}

#[tokio::test]
async fn nonzero_exit_is_task_failed() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "exit 3"]);
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::TaskFailed));
    assert_eq!(r.exit_code, Some(3));
}

#[tokio::test]
async fn signal_killed_agent_is_task_failed_without_exit_code() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "kill -9 $$"]);
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::TaskFailed));
    assert_eq!(r.exit_code, None);
}

#[tokio::test]
async fn agent_gets_only_allow_listed_env() {
    let env = TestEnv::with_exec_profile("e", &["env"]);
    let run = env.new_run("e").await;
    env.herd(["__supervise", run.as_str()])
        .env("SECRET_TOKEN", "x")
        .assert()
        .success();
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: None
        }
    );
    let lines: Vec<String> = env
        .transcript(&run)
        .iter()
        .map(|l| l["line"].as_str().unwrap().to_string())
        .collect();
    assert!(lines.contains(&format!("HERD_RUN_ID={run}")), "{lines:?}");
    assert!(lines.contains(&"HERD_PROMPT=the test prompt".to_string()));
    assert!(!lines.iter().any(|l| l.starts_with("SECRET_TOKEN=")));
    assert!(!lines.iter().any(|l| l.starts_with("HERD_HOME=")));
}

#[tokio::test]
async fn non_utf8_and_unterminated_output_is_recorded() {
    let env = TestEnv::with_exec_profile(
        "e",
        &[
            "sh",
            "-c",
            "printf '\\377\\376abc' >&2; head -c 1048576 /dev/zero | tr '\\0' x",
        ],
    );
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: None
        },
        "{}",
        env.supervisor_log(&run)
    );
    let t = env.transcript(&run);
    assert_eq!(t.len(), 2);
    let err = t.iter().find(|l| l["stream"] == "stderr").unwrap();
    let err = err["line"].as_str().unwrap();
    assert!(
        err.contains("abc") && err.starts_with('\u{FFFD}'),
        "{err:?}"
    );
    let out = t.iter().find(|l| l["stream"] == "stdout").unwrap();
    let out = out["line"].as_str().unwrap();
    assert_eq!(out.len(), 1024 * 1024);
    assert!(out.bytes().all(|b| b == b'x'));
}

#[tokio::test]
async fn heartbeat_advances_while_running() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "12"]);
    let run = env.new_run("e").await;
    spawn(&env, &run);
    env.wait_until(&run, |r| {
        r.state == RunState::Running && r.heartbeat_ms.is_some()
    })
    .await;
    let store = env.store().await;
    let mut seen = Vec::new();
    for _ in 0..22 {
        let r = store.get_run(&run).await.unwrap().unwrap();
        if let Some(hb) = r.heartbeat_ms
            && seen.last() != Some(&hb)
        {
            seen.push(hb);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(seen.len() >= 3, "heartbeats seen: {seen:?}");
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: None
        }
    );
}

#[tokio::test]
async fn missing_agent_binary_fails_cleanly() {
    let env = TestEnv::with_config(
        "[profiles.c]\nkind = \"codex\"\nhome = \"/nonexistent\"\nbinary = \"/nonexistent/codex\"\n",
    );
    let run = env.new_run("c").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    // Caught by the start-up check, before any worktree exists.
    assert_eq!(r.state, RunState::Failed(FailureKind::ProfileUnavailable));
    assert!(r.worktree.is_none());
    let log = env.supervisor_log(&run);
    assert!(
        log.contains("missing: binary not found: /nonexistent/codex"),
        "{log}"
    );
}

#[tokio::test]
async fn needs_login_status_survives_unavailable_run() {
    use herd_core::request::ProfileStatus;
    let env = TestEnv::with_config(
        "[profiles.c]\nkind = \"codex\"\nhome = \"/nonexistent\"\nbinary = \"/nonexistent/codex\"\n",
    );
    let store = env.store().await;
    store
        .set_profile_status(&common::pid("c"), &ProfileStatus::NeedsLogin, "expired", 0)
        .await
        .unwrap();
    let run = env.new_run("c").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::ProfileUnavailable));
    assert_eq!(
        store.get_profile_status(&common::pid("c")).await.unwrap().0,
        ProfileStatus::NeedsLogin
    );
}

#[tokio::test]
async fn missing_profile_fails_cleanly() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    let run = env.new_run("gone").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::Unknown));
    assert!(
        env.supervisor_log(&run).contains("profile \"gone\""),
        "{}",
        env.supervisor_log(&run)
    );
}

#[tokio::test]
async fn spawn_error_fails_cleanly() {
    let env = TestEnv::with_exec_profile("e", &["/nonexistent/agent-binary"]);
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::ProfileUnavailable));
    assert!(
        env.supervisor_log(&run)
            .contains("/nonexistent/agent-binary")
    );
}

#[tokio::test]
async fn background_grandchild_holding_output_does_not_hang_run() {
    // `sleep` inherits stdout and outlives `sh`; the supervisor must kill the
    // leftover process group after the drain grace period instead of hanging.
    // Runs in the foreground with a short (test-only) drain grace so the test
    // does not depend on the 10 s default fitting inside the wait timeout.
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "sleep 60 & echo started"]);
    let run = env.new_run("e").await;
    env.herd(["__supervise", run.as_str()])
        .env("HERD_TEST_DRAIN_GRACE_MS", "300")
        .timeout(Duration::from_secs(20))
        .assert()
        .success();
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: None
        }
    );
    assert!(env.transcript(&run).iter().any(|l| l["line"] == "started"));
    assert!(
        env.supervisor_log(&run)
            .contains("killing its process group")
    );
}

#[tokio::test]
async fn abort_requested_while_running_ends_aborted() {
    let env = TestEnv::with_exec_profile("e", &["sleep", "30"]);
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env
        .wait_until(&run, |r| {
            r.state == RunState::Running && r.agent_pgid.is_some()
        })
        .await;
    let store = env.store().await;
    store.request_abort(&run).await.unwrap();
    // SAFETY: plain syscall on the agent's own process group.
    unsafe {
        libc::killpg(r.agent_pgid.unwrap(), libc::SIGTERM);
    }
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Aborted, "{}", env.supervisor_log(&run));
    assert_eq!(r.exit_code, None);
}

#[tokio::test]
async fn abort_requested_before_spawn_never_starts_agent() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "echo ran"]);
    let run = env.new_run("e").await;
    env.store().await.request_abort(&run).await.unwrap();
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Aborted, "{}", env.supervisor_log(&run));
    assert_eq!(r.agent_pgid, None);
    assert!(!env.run_dir(&run).join("transcript.jsonl").exists());
}

#[tokio::test]
async fn detached_leftover_is_killed_before_diff() {
    // A grandchild with its stdio detached would otherwise keep writing to the
    // worktree after diff.patch is captured.
    let env = TestEnv::with_exec_profile(
        "e",
        &[
            "sh",
            "-c",
            "(sleep 1; echo late > late.txt) </dev/null >/dev/null 2>&1 & echo now > now.txt",
        ],
    );
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: None
        }
    );
    assert!(env.diff(&run).contains("now.txt"));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!r.worktree.unwrap().join("late.txt").exists());
}

#[tokio::test]
async fn diff_failure_leaves_marker() {
    // The worktree itself disappears: nothing to diff.
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "d=$PWD; cd / && rm -rf \"$d\""]);
    let run = env.new_run("e").await;
    spawn(&env, &run);
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: None
        },
        "{}",
        env.supervisor_log(&run)
    );
    let dir = env.run_dir(&run);
    let marker = std::fs::read_to_string(dir.join(herd_cli::supervisor::DIFF_ERROR)).unwrap();
    assert!(!marker.trim().is_empty());
    assert!(!dir.join("diff.patch").exists());
}

#[tokio::test]
async fn removed_dot_git_pointer_does_not_break_commit_or_diff() {
    // herd addresses the worktree through the git dir it recorded, not `.git`.
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "rm .git && echo x > new.txt"]);
    let run = env.new_run("e").await;
    spawn(&env, &run);
    env.wait_terminal(&run).await;
    assert!(
        env.diff(&run).contains("new.txt"),
        "{}",
        env.supervisor_log(&run)
    );
    assert!(
        !env.run_dir(&run)
            .join(herd_cli::supervisor::DIFF_ERROR)
            .exists()
    );
}

#[tokio::test]
async fn finished_supervisor_is_reaped() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "true"]);
    let run = env.new_run("e").await;
    let pid = spawn(&env, &run) as i32;
    env.wait_terminal(&run).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        // SAFETY: signal 0 only probes for existence; a zombie still succeeds.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "supervisor {pid} still exists (zombie?)"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
