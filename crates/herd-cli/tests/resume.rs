//! `herd __supervise` of a run restarted by `Store::resume_run` (resumes > 0):
//! same worktree, same CLI session, transcript appended.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::TestEnv;
use herd_adapters::claude;
use herd_cli::resume::RESUME_PROMPT;
use herd_core::ids::RunId;
use herd_core::state::{FailureKind, RunState};
use serde_json::{Value, json};

const DONE_NO_VERIFY: RunState = RunState::Done {
    verify_passed: None,
};

const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"sess-1"}"#;
const RESULT_OK: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"sess-1"}"#;

/// First claude run: reports its session, reads initialize + user, leaves an
/// uncommitted `a.txt` in the worktree, then hangs (its supervisor dies).
fn first_claude() -> String {
    format!("emit {INIT}\nread\nread\nsh echo first > a.txt\nsleep 60\n")
}

/// Second claude run: reads initialize + user, writes `b.txt`, ends the turn.
fn second_claude() -> String {
    format!("read\nread\nemit {INIT}\nsh echo second > b.txt\nemit {RESULT_OK}\nwait-eof\n")
}

fn herd_exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_herd"))
}

fn group_gone(pgid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// SIGKILLs the run's supervisor and agent group; waits (≤ 10 s) until the
/// group is gone.
async fn kill_run(env: &TestEnv, run: &RunId) {
    let r = env.store().await.get_run(run).await.unwrap().unwrap();
    let (sup, pgid) = (r.supervisor_pid.unwrap(), r.agent_pgid.unwrap());
    // SAFETY: plain signals to processes this test started.
    unsafe {
        libc::kill(sup, libc::SIGKILL);
        libc::kill(-pgid, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !group_gone(pgid) {
        assert!(Instant::now() < deadline, "agent group {pgid} survived");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Kills the run's supervisor and agent group (a lost supervisor), marks the
/// run `Failed(SupervisorLost)`, restarts it with `Store::resume_run`, swaps
/// the fake CLI's scenario and spawns a new supervisor.
async fn lose_and_resume(env: &TestEnv, run: &RunId, profile: &str, scenario: &str) {
    kill_run(env, run).await;
    let store = env.store().await;
    store
        .set_run_state(run, &RunState::Failed(FailureKind::SupervisorLost))
        .await
        .unwrap();
    std::fs::write(env.cli_dir(profile).join("scenario"), scenario).unwrap();
    let rec = store.resume_run(run, |_| Ok(())).await.unwrap();
    assert_eq!(rec.resumes, 1);
    assert_eq!(rec.state, RunState::Starting);
    herd_cli::supervisor::spawn_supervisor_with_exe(herd_exe(), &env.paths, run).unwrap();
}

/// Starts a claude run on `first_claude` and waits until it has a session and
/// its uncommitted `a.txt`.
async fn first_claude_run(env: &TestEnv) -> RunId {
    let run = env.start_run("c").await;
    let r = env
        .wait_until(&run, |r| {
            r.session_id.is_some()
                && r.agent_pgid.is_some()
                && r.worktree
                    .as_ref()
                    .is_some_and(|w| w.join("a.txt").exists())
        })
        .await;
    assert_eq!(r.session_id.as_deref(), Some("sess-1"));
    run
}

#[tokio::test]
async fn resume_passes_session_to_claude() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = first_claude_run(&env).await;
    let before = env.claude_received("c").len();
    assert_eq!(before, 2);
    let old_sup = env
        .store()
        .await
        .get_run(&run)
        .await
        .unwrap()
        .unwrap()
        .supervisor_pid;
    lose_and_resume(&env, &run, "c", &second_claude()).await;

    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    assert_eq!(r.resumes, 1);
    // The new supervisor registered itself (pid and boot id rewritten).
    assert!(r.supervisor_pid.is_some() && r.supervisor_pid != old_sup);
    assert_eq!(r.boot_id.as_deref(), herd_cli::boot::current_boot_id());

    let argv = std::fs::read_to_string(env.claude_dir("c").join("argv.txt")).unwrap();
    let argv: Vec<&str> = argv.lines().collect();
    assert_eq!(argv, claude::argv(None, Some("sess-1")));
    assert!(argv.windows(2).any(|w| w == ["--resume", "sess-1"]));

    let got = env.claude_received("c");
    assert_eq!(got.len(), before + 2, "{got:?}");
    assert_eq!(got[before]["request"]["subtype"], "initialize");
    let content = got[before + 1]["message"]["content"].as_str().unwrap();
    assert_eq!(content, format!("{RESUME_PROMPT}{}", claude::PROMPT_SUFFIX));

    let log = env.supervisor_log(&run);
    assert!(log.contains("resuming session sess-1 (resume 1)"), "{log}");
}

#[tokio::test]
async fn resume_appends_transcript() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = first_claude_run(&env).await;
    let first = env.transcript(&run);
    assert!(!first.is_empty());
    lose_and_resume(&env, &run, "c", &second_claude()).await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));

    let all = env.transcript(&run);
    assert_eq!(&all[..first.len()], &first[..], "earlier lines kept");
    let marker = all
        .iter()
        .position(|l| l["stream"] == "herd" && l["line"] == "resumed (session sess-1, resume 1)")
        .unwrap_or_else(|| panic!("no resume line: {all:?}"));
    assert!(marker >= first.len());
    let after = &all[marker + 1..];
    assert!(
        after
            .iter()
            .any(|l| l["stream"] == "stdin" && l["line"].as_str().unwrap().contains("initialize")),
        "{after:?}"
    );
    assert!(
        after
            .iter()
            .any(|l| l["stream"] == "stdout" && l["line"] == RESULT_OK),
        "{after:?}"
    );
}

#[tokio::test]
async fn resume_keeps_uncommitted_changes() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = first_claude_run(&env).await;
    lose_and_resume(&env, &run, "c", &second_claude()).await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));

    let branch = r.branch.unwrap();
    let base = r.base_commit.unwrap();
    // One end-of-run commit on top of the base, holding both runs' work.
    assert_eq!(
        env.git_stdout(&["rev-list", "--count", &format!("{base}..{branch}")]),
        "1"
    );
    let files = env.git_stdout(&["show", "--name-only", "--format=", &branch]);
    let files: Vec<&str> = files.lines().collect();
    assert_eq!(files, ["a.txt", "b.txt"]);
    assert_eq!(
        env.git_stdout(&["show", &format!("{branch}:a.txt")]),
        "first"
    );
    assert!(env.diff(&run).contains("a.txt"));
}

#[tokio::test]
async fn resume_with_unknown_session_fails_cleanly() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = first_claude_run(&env).await;
    // An error result for `--resume <unknown id>`, and a CLI that does not
    // exit on its own: herd itself must end the run after that one turn.
    let missing = json!({"type":"result","subtype":"error_during_execution","is_error":true,
        "result":"No conversation found with session ID: sess-1"});
    lose_and_resume(&env, &run, "c", &format!("emit {missing}\nwait-eof\n")).await;
    let started = Instant::now();
    let r = env.wait_terminal(&run).await;
    let log = env.supervisor_log(&run);
    // claude's classifier has no rule for this message: Unknown, not
    // ProfileUnavailable / AuthExpired / QuotaExhausted.
    assert_eq!(r.state, RunState::Failed(FailureKind::Unknown), "{log}");
    // The fake exits only on stdin EOF: herd ended the turn and closed it.
    assert!(log.contains("agent exited with code Some(0)"), "{log}");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(r.agent_pgid.is_none() || group_gone(r.agent_pgid.unwrap()));
    // A failed resume suggests continuing the task elsewhere.
    env.herd(["status"])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!(
            "herd reassign {} --to",
            r.task
        )));
    // It was the resumed agent that failed, not anything before it.
    assert_eq!(log.matches("agent started").count(), 2, "{log}");
    assert!(
        !log.contains("run failed before the agent started"),
        "{log}"
    );
    let argv = std::fs::read_to_string(env.claude_dir("c").join("argv.txt")).unwrap();
    assert!(
        argv.lines()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|w| w == ["--resume", "sess-1"]),
        "{argv}"
    );
    let t = env.transcript(&run);
    assert!(
        t.iter().any(|l| l["stream"] == "stdout"
            && l["line"]
                .as_str()
                .unwrap()
                .contains("No conversation found")),
        "{t:?}"
    );
}

#[tokio::test]
async fn resume_with_missing_worktree_fails() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = first_claude_run(&env).await;
    let wt = env
        .store()
        .await
        .get_run(&run)
        .await
        .unwrap()
        .unwrap()
        .worktree
        .unwrap();
    // Kill first so nothing writes into the directory while it is removed.
    kill_run(&env, &run).await;
    std::fs::remove_dir_all(&wt).unwrap();
    let store = env.store().await;
    store
        .set_run_state(&run, &RunState::Failed(FailureKind::SupervisorLost))
        .await
        .unwrap();
    store.resume_run(&run, |_| Ok(())).await.unwrap();
    herd_cli::supervisor::spawn_supervisor_with_exe(herd_exe(), &env.paths, &run).unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::Unknown));
    let log = env.supervisor_log(&run);
    assert!(
        log.contains(&format!("the worktree of {run} is gone")),
        "{log}"
    );
    assert!(!wt.exists(), "no worktree recreated");
}

fn agy_init(load: bool) -> String {
    json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,
        "agentCapabilities":{"loadSession":load}}})
    .to_string()
}

/// The `HERD_MCP_TOKEN` and server name of a `session/new|load` line.
fn mcp_of(line: &Value) -> (String, String) {
    let server = &line["params"]["mcpServers"][0];
    let token = server["env"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "HERD_MCP_TOKEN")
        .unwrap()["value"]
        .as_str()
        .unwrap()
        .to_string();
    (token, server["name"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn resume_agy_uses_session_load() {
    let first = format!(
        "read\nemit {}\nread\nemit {}\nread\nsleep 60\n",
        agy_init(true),
        json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}),
    );
    let env = TestEnv::with_fake_cli("ag", "antigravity", &first, "");
    let run = env.start_run("ag").await;
    env.wait_until(&run, |r| {
        r.session_id.as_deref() == Some("s1") && r.agent_pgid.is_some()
    })
    .await;
    // The prompt was read: the first run is mid-turn.
    let deadline = Instant::now() + Duration::from_secs(10);
    while env.received("ag").len() < 3 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let second = format!(
        "read\nemit {}\nread\nemit {}\nread\nemit {}\nwait-eof\n",
        agy_init(true),
        json!({"jsonrpc":"2.0","id":2,"result":null}),
        json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}),
    );
    lose_and_resume(&env, &run, "ag", &second).await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));

    let got = env.received("ag");
    assert_eq!(got.len(), 6, "{got:?}");
    assert_eq!(got[1]["method"], "session/new");
    assert_eq!(got[4]["method"], "session/load");
    assert_eq!(got[4]["params"]["sessionId"], "s1");
    assert_eq!(
        got[4]["params"]["cwd"],
        r.worktree.unwrap().to_str().unwrap()
    );
    let (old_token, old_name) = mcp_of(&got[1]);
    let (new_token, new_name) = mcp_of(&got[4]);
    assert_ne!(old_token, new_token);
    assert_ne!(old_name, new_name);
    assert_eq!(got[5]["method"], "session/prompt");
    let text = got[5]["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(text.starts_with(RESUME_PROMPT), "{text}");
    // Neither token reaches the transcript.
    let t = std::fs::read_to_string(env.run_dir(&run).join("transcript.jsonl")).unwrap();
    assert!(!t.contains(&old_token) && !t.contains(&new_token));
}

// ---- `herd resume` (the command) ----

use common::pid;
use herd_core::ids::TaskId;
use predicates::prelude::*;
use predicates::str::contains;

/// A task with one run per profile, each already `Failed(SupervisorLost)`;
/// `sessions[i]` is the session id of run i. No processes, no worktrees.
async fn lost_runs(env: &TestEnv, profiles: &[(&str, Option<&str>)]) -> Vec<RunId> {
    let store = env.store().await;
    let task = store.create_task("lost task", "prompt", &[]).await.unwrap();
    let mut out = Vec::new();
    for (p, session) in profiles {
        let r = store.create_run(&task, &pid(p)).await.unwrap();
        if let Some(s) = session {
            store.set_session_id(&r.id, s).await.unwrap();
        }
        store
            .set_run_state(&r.id, &RunState::Failed(FailureKind::SupervisorLost))
            .await
            .unwrap();
        out.push(r.id);
    }
    out
}

/// First claude run of `c`, killed and marked lost, scenario swapped.
async fn really_lost(env: &TestEnv, scenario: &str) -> RunId {
    let run = first_claude_run(env).await;
    kill_run(env, &run).await;
    env.store()
        .await
        .set_run_state(&run, &RunState::Failed(FailureKind::SupervisorLost))
        .await
        .unwrap();
    std::fs::write(env.cli_dir("c").join("scenario"), scenario).unwrap();
    run
}

#[tokio::test]
async fn resume_refused_inside_agent_run() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    env.herd(["resume", "task-1"])
        .env("HERD_RUN_ID", "x")
        .assert()
        .failure()
        .stderr(contains("refusing to resume from inside an agent run"));
}

#[tokio::test]
async fn resume_unknown_task() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    lost_runs(&env, &[("c", Some("s"))]).await;
    env.herd(["resume", "task-9"])
        .assert()
        .failure()
        .stderr(contains("unknown task 'task-9'"));
}

#[tokio::test]
async fn resume_needs_agent_when_several_lost() {
    let env = TestEnv::with_fake_claudes(&[("a", ""), ("b", "")], "");
    lost_runs(&env, &[("a", Some("s1")), ("b", Some("s2"))]).await;
    env.herd(["resume", "task-1"])
        .assert()
        .failure()
        .stderr(contains(
            "task-1 has several runs whose supervisor was lost (a, b); pass --agent",
        ));
    env.herd(["resume", "task-1", "--agent", "zz"])
        .assert()
        .failure()
        .stderr(contains("task-1 has no run on zz"));
}

#[tokio::test]
async fn resume_with_no_lost_run() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = env.start_run("c").await;
    env.wait_state(&run, RunState::Running).await;
    env.herd(["resume", "task-1"])
        .assert()
        .failure()
        .stderr(contains("task-1 has no run whose supervisor was lost"));
}

#[tokio::test]
async fn resume_refuses_exec_profile() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    lost_runs(&env, &[("e", Some("s"))]).await;
    env.herd(["resume", "task-1"])
        .assert()
        .failure()
        .stderr(contains(
            "profile e is an exec profile; its runs cannot be resumed (use herd reassign)",
        ));
}

#[tokio::test]
async fn resume_refuses_without_session() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    lost_runs(&env, &[("c", None)]).await;
    env.herd(["resume", "task-1"])
        .assert()
        .failure()
        .stderr(contains(
            "no session id was recorded for task-1-c; it cannot be resumed (use herd reassign)",
        ));
}

#[tokio::test]
async fn resume_refuses_missing_worktree() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = first_claude_run(&env).await;
    let wt = env
        .store()
        .await
        .get_run(&run)
        .await
        .unwrap()
        .unwrap()
        .worktree
        .unwrap();
    kill_run(&env, &run).await;
    env.store()
        .await
        .set_run_state(&run, &RunState::Failed(FailureKind::SupervisorLost))
        .await
        .unwrap();
    std::fs::remove_dir_all(&wt).unwrap();
    env.herd(["resume", "task-1"])
        .assert()
        .failure()
        .stderr(contains(
            "the worktree of task-1-c is gone; it cannot be resumed (use herd reassign)",
        ));
    // Nothing changed.
    let r = env.store().await.get_run(&run).await.unwrap().unwrap();
    assert_eq!(r.state, RunState::Failed(FailureKind::SupervisorLost));
    assert_eq!(r.resumes, 0);
}

#[tokio::test]
async fn resume_refuses_running_run() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = first_claude_run(&env).await;
    env.wait_state(&run, RunState::Running).await;
    env.herd(["resume", "task-1", "--agent", "c"])
        .assert()
        .failure()
        .stderr(contains(
            "the run of task-1 on c is running, not supervisor-lost",
        ));
}

#[tokio::test]
async fn resume_refused_by_queue() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "\n[project]\nmax_parallel = 1\n");
    let lost = really_lost(&env, &second_claude()).await;
    // Another task holds the only slot.
    let store = env.store().await;
    let t2 = store.create_task("busy", "p", &[]).await.unwrap();
    let busy = store.create_run(&t2, &pid("c")).await.unwrap();
    env.herd(["resume", "task-1"])
        .assert()
        .failure()
        .stderr(contains("cannot start now: ").and(contains("; try again later")));
    // Nothing written.
    let r = store.get_run(&lost).await.unwrap().unwrap();
    assert_eq!(r.state, RunState::Failed(FailureKind::SupervisorLost));
    assert_eq!(r.resumes, 0);
    assert_eq!(
        store.get_run(&busy.id).await.unwrap().unwrap().state,
        RunState::Starting
    );
}

#[tokio::test]
async fn resume_refuses_while_old_agent_alive() {
    use std::os::unix::process::CommandExt;
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = really_lost(&env, &second_claude()).await;
    let mut sleeper = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let pg = sleeper.id() as i32;
    let store = env.store().await;
    let r = store.get_run(&run).await.unwrap().unwrap();
    store
        .set_processes(
            &run,
            r.supervisor_pid.unwrap(),
            Some(pg),
            r.boot_id.as_deref(),
        )
        .await
        .unwrap();
    let out = env.herd(["resume", "task-1"]).output().unwrap();
    // The reaper never signals it, so it must still be alive here.
    let alive = !group_gone(pg);
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    assert!(!out.status.success());
    assert!(alive);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!(
            "the agent of task-1-c is still running (process group {pg}); try again later"
        )),
        "{err}"
    );
    let r = store.get_run(&run).await.unwrap().unwrap();
    assert_eq!(r.resumes, 0);
}

#[tokio::test]
async fn resume_happy_path_prints_resumed() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = really_lost(&env, &second_claude()).await;
    env.herd(["resume", "task-1"])
        .assert()
        .success()
        .stdout("resumed task-1-c (task-1, c)\n");
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    assert_eq!(r.resumes, 1);
}

#[tokio::test]
async fn resume_twice_only_one_starts() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    // The resumed agent stays alive, so the run is starting/running for good.
    let hang = format!("read\nread\nemit {INIT}\nsleep 60\n");
    let run = really_lost(&env, &hang).await;
    let spawn = |env: &TestEnv| {
        let mut c = env.herd(["resume", "task-1", "--agent", "c"]);
        std::thread::spawn(move || c.output().unwrap())
    };
    let (a, b) = (spawn(&env), spawn(&env));
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    let (ok, bad) = match (a.status.success(), b.status.success()) {
        (true, false) => (a, b),
        (false, true) => (b, a),
        other => panic!("{other:?}: {a:?} {b:?}"),
    };
    assert_eq!(
        String::from_utf8_lossy(&ok.stdout),
        "resumed task-1-c (task-1, c)\n"
    );
    let err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        err.contains("is starting, not supervisor-lost")
            || err.contains("is running, not supervisor-lost"),
        "{err}"
    );
    let r = env
        .wait_until(&run, |r| r.state == RunState::Running && r.resumes == 1)
        .await;
    assert_eq!(r.resumes, 1);
    // The original supervisor and exactly one new one started an agent.
    let log = env.supervisor_log(&run);
    assert_eq!(log.matches("agent started").count(), 2, "{log}");
}

#[tokio::test]
async fn status_suggests_resume() {
    let env = TestEnv::with_fake_claudes(
        &[("a", ""), ("b", "")],
        "\n[profiles.e]\nkind = \"exec\"\ncommand = [\"true\"]\n",
    );
    lost_runs(&env, &[("a", Some("s1")), ("b", None), ("e", Some("s3"))]).await;
    env.herd(["status"]).assert().success().stdout(
        contains("herd resume task-1 --agent a")
            .and(contains("--agent b").not())
            .and(contains("--agent e").not()),
    );
}

#[tokio::test]
async fn resumed_run_is_not_reaped_before_supervisor_registers() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = lost_runs(&env, &[("c", Some("s"))]).await.remove(0);
    // An old run from another boot, as after a reboot.
    let db = env.paths.db.clone();
    exec_sql(
        &db,
        &format!(
            "UPDATE runs SET started_ms = started_ms - 1000000, \
             heartbeat_ms = started_ms - 1000000, supervisor_pid = 999999, \
             agent_pgid = NULL, boot_id = 'foreign-boot' WHERE id = '{run}'"
        ),
    )
    .await;
    let store = env.store().await;
    store.resume_run(&run, |_| Ok(())).await.unwrap();
    // No supervisor registered yet: a reap must leave it alone.
    let reaped = herd_cli::lifecycle::reap(&env.paths, &store, common::now_ms())
        .await
        .unwrap();
    assert!(reaped.is_empty(), "{reaped:?}");
    let r = store.get_run(&run).await.unwrap().unwrap();
    assert_eq!(r.state, RunState::Starting);
    env.herd(["resume", "task-1", "--agent", "c"])
        .assert()
        .failure()
        .stderr(contains("is starting, not supervisor-lost"));
    assert_eq!(
        store.get_run(&run).await.unwrap().unwrap().resumes,
        1,
        "no second resume"
    );
}

#[tokio::test]
async fn status_no_resume_hint_for_picked_task() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = lost_runs(&env, &[("c", Some("s"))]).await.remove(0);
    let store = env.store().await;
    store
        .set_task_picked(&TaskId::parse("task-1").unwrap(), Some(&run))
        .await
        .unwrap();
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("herd resume").not());
}

/// Runs one statement straight on the database file (no sqlite3 CLI).
async fn exec_sql(db: &Path, sql: &str) {
    use sqlx::Connection;
    let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    sqlx::query(sql).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}

/// Like `task add`: a `sandbox = true` profile whose sandbox cannot be set
/// up (no Landlock here, or on Linux the temp repo beneath /tmp) is refused
/// before the run is claimed.
#[tokio::test]
async fn resume_refuses_unavailable_sandbox() {
    let env = TestEnv::with_fake_claude("c", &first_claude(), "");
    let run = really_lost(&env, &second_claude()).await;
    let mut toml = std::fs::read_to_string(&env.paths.config).unwrap();
    toml.push_str("sandbox = true\n");
    std::fs::write(&env.paths.config, toml).unwrap();
    let out = env.herd(["resume", "task-1"]).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stderr.contains("profile \"c\" has sandbox = true, but "),
        "{stderr}"
    );
    if !cfg!(target_os = "linux") {
        assert!(
            stderr.contains(&format!(
                "profile \"c\" has sandbox = true, but the sandbox needs Linux (Landlock); this system is {}",
                std::env::consts::OS
            )),
            "{stderr}"
        );
    }
    // Nothing claimed.
    let r = env.store().await.get_run(&run).await.unwrap().unwrap();
    assert_eq!(r.state, RunState::Failed(FailureKind::SupervisorLost));
    assert_eq!(r.resumes, 0);
}
