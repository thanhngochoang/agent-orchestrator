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
