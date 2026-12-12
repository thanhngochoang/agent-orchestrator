mod common;

use std::time::{Duration, Instant};

use common::{TestEnv, now_ms, pid};
use herd_adapters::claude;
use herd_core::request::{ProfileStatus, RequestKind, RequestState};
use herd_core::state::{FailureKind, RunState};
use predicates::str::contains;
use serde_json::{Value, json};

const RESULT_OK: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1"}"#;

fn can_use_tool(tool: &str, input: Value) -> String {
    json!({
        "type": "control_request",
        "request_id": "req-1",
        "request": {"subtype": "can_use_tool", "tool_name": tool, "input": input}
    })
    .to_string()
}

fn bash(cmd: &str) -> String {
    can_use_tool("Bash", json!({"command": cmd}))
}

/// initialize + user, one tool request, its answer, then a successful result.
fn one_request_scenario(request: &str) -> String {
    format!("read\nread\nemit {request}\nread\nemit {RESULT_OK}\nwait-eof\n")
}

const DONE_NO_VERIFY: RunState = RunState::Done {
    verify_passed: None,
};

fn group_gone(pgid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[tokio::test]
async fn argv_and_env_are_isolated() {
    let env = TestEnv::with_fake_claude(
        "c",
        &format!("read\nread\nemit {RESULT_OK}\nwait-eof\n"),
        "",
    );
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));

    let argv = std::fs::read_to_string(env.claude_dir("c").join("argv.txt")).unwrap();
    let argv: Vec<&str> = argv.lines().collect();
    assert_eq!(argv, claude::argv(None, None));

    let got = env.claude_received("c");
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0]["request"]["subtype"], "initialize");
    let content = got[1]["message"]["content"].as_str().unwrap();
    assert!(content.starts_with("the test prompt"), "{content:?}");
    assert!(content.ends_with(claude::PROMPT_SUFFIX));

    let t = env.transcript(&run);
    assert!(t.iter().any(|l| l["stream"] == "stdin"), "{t:?}");
    assert!(t.iter().any(|l| l["stream"] == "stdout"));
}

#[tokio::test]
async fn claude_gets_allow_listed_env_without_prompt() {
    let env = TestEnv::with_fake_claude(
        "c",
        &format!("read\nread\nemit {RESULT_OK}\nwait-eof\n"),
        "",
    );
    // Replace the fake with one that also dumps its env.
    let bin = env.root().join("fake-claude");
    let script = common::fake_claude_script().replacen(
        ": > \"$D/argv.txt\"",
        "env > \"$D/env.txt\"\n: > \"$D/argv.txt\"",
        1,
    );
    common::write_executable(&bin, &script);
    let run = env.new_run("c").await;
    env.herd(["__supervise", run.as_str()])
        .env("SECRET_TOKEN", "x")
        .assert()
        .success();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let vars = std::fs::read_to_string(env.claude_dir("c").join("env.txt")).unwrap();
    let dir = env.claude_dir("c");
    assert!(vars.contains(&format!("HERD_RUN_ID={run}")), "{vars}");
    assert!(vars.contains(&format!("CLAUDE_CONFIG_DIR={}", dir.display())));
    assert!(!vars.contains("HERD_PROMPT="));
    assert!(!vars.contains("SECRET_TOKEN="));
}

#[tokio::test]
async fn approval_round_trip() {
    let env = TestEnv::with_fake_claude("c", &one_request_scenario(&bash("make deploy")), "");
    let run = env.start_run("c").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Command);
    assert_eq!(reqs[0].summary, "make deploy");
    env.wait_state(&run, RunState::Waiting).await;
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("waiting (1 pending)"));

    let store = env.store().await;
    assert!(
        store
            .decide_request(reqs[0].id, RequestState::Approved, None, now_ms())
            .await
            .unwrap()
    );
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.claude_received("c");
    assert_eq!(got[2]["response"]["request_id"], "req-1");
    assert_eq!(got[2]["response"]["response"]["behavior"], "allow");
    assert_eq!(
        got[2]["response"]["response"]["updatedInput"]["command"],
        "make deploy"
    );
    let t = env.transcript(&run);
    assert!(
        t.iter()
            .any(|l| l["stream"] == "herd" && l["line"].as_str().unwrap().contains("make deploy")),
        "{t:?}"
    );
}

#[tokio::test]
async fn auto_approve_skips_inbox() {
    let env = TestEnv::with_fake_claude(
        "c",
        &one_request_scenario(&bash("cargo test -p x")),
        "auto_approve = [\"cargo test\"]\n",
    );
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.claude_received("c");
    assert_eq!(got[2]["response"]["response"]["behavior"], "allow");
    let store = env.store().await;
    assert!(store.list_requests(None, 0).await.unwrap().is_empty());
    let t = env.transcript(&run);
    assert!(
        t.iter().any(|l| l["stream"] == "herd"
            && l["line"].as_str().unwrap().contains("auto-approved")),
        "{t:?}"
    );
}

#[tokio::test]
async fn question_answer() {
    let q = can_use_tool(
        "AskUserQuestion",
        json!({"questions": [{"question": "Which separator?", "header": "Sep",
               "options": [{"label": ",", "description": "comma"}], "multiSelect": false}]}),
    );
    let env = TestEnv::with_fake_claude("c", &one_request_scenario(&q), "");
    let run = env.start_run("c").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Question);
    let store = env.store().await;
    assert!(
        store
            .decide_request(reqs[0].id, RequestState::Answered, Some("dùng ;"), now_ms())
            .await
            .unwrap()
    );
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.claude_received("c");
    let resp = &got[2]["response"]["response"];
    assert_eq!(resp["behavior"], "allow");
    assert_eq!(
        resp["updatedInput"]["answers"]["Which separator?"],
        "dùng ;"
    );
}

#[tokio::test]
async fn approval_times_out() {
    let env = TestEnv::with_fake_claude(
        "c",
        &one_request_scenario(&bash("make deploy")),
        "[project]\napproval_timeout = \"1s\"\n",
    );
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.claude_received("c");
    assert_eq!(got[2]["response"]["response"]["behavior"], "deny");
    assert_eq!(
        got[2]["response"]["response"]["message"],
        "timed out waiting for the user"
    );
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].state, RequestState::Expired);
}

#[tokio::test]
async fn abort_while_waiting() {
    let env = TestEnv::with_fake_claude("c", &one_request_scenario(&bash("make deploy")), "");
    let run = env.start_run("c").await;
    env.wait_requests(&run, 1).await;
    let r = env.wait_state(&run, RunState::Waiting).await;
    let pgid = r.agent_pgid.unwrap();
    env.herd(["abort", "task-1"])
        .timeout(Duration::from_secs(30))
        .assert()
        .success();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Aborted, "{}", env.supervisor_log(&run));
    assert_eq!(r.agent_pgid, None);
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].state, RequestState::Expired);
    assert!(group_gone(pgid));
}

#[tokio::test]
async fn result_while_request_pending_expires_it() {
    // Claude gives up on the tool and finishes while the request is open.
    let scenario = format!(
        "read\nread\nemit {}\nsleep 1\nemit {RESULT_OK}\nwait-eof\n",
        bash("make deploy")
    );
    let env = TestEnv::with_fake_claude("c", &scenario, "");
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].state, RequestState::Expired);
}

#[tokio::test]
async fn auth_expired_marks_profile() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/m1/fixtures/claude/auth_expired_result.json"
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(fixture).unwrap()).unwrap();
    let env = TestEnv::with_fake_claude(
        "c",
        &format!("read\nread\nstderr not logged in\nemit {v}\n"),
        "",
    );
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Failed(FailureKind::AuthExpired),
        "{}",
        env.supervisor_log(&run)
    );
    let store = env.store().await;
    let (status, _) = store.get_profile_status(&pid("c")).await.unwrap();
    assert_eq!(status, ProfileStatus::NeedsLogin);
    assert!(env.supervisor_log(&run).contains("not logged in"));
}

#[tokio::test]
async fn quota_exhausted_sets_cooldown() {
    let res = r#"{"type":"result","subtype":"success","is_error":true,"result":"Claude AI usage limit reached"}"#;
    let env = TestEnv::with_fake_claude("c", &format!("read\nread\nemit {res}\n"), "");
    let run = env.start_run("c").await;
    let before = now_ms();
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Failed(FailureKind::QuotaExhausted {
            retry_after_secs: None
        })
    );
    let (status, _) = env
        .store()
        .await
        .get_profile_status(&pid("c"))
        .await
        .unwrap();
    let ProfileStatus::Cooldown { until_ms } = status else {
        panic!("{status:?}");
    };
    assert!(until_ms >= before + 3_590_000 && until_ms <= now_ms() + 3_600_000);
}

#[tokio::test]
async fn no_result_nonzero_exit() {
    let env = TestEnv::with_fake_claude("c", "read\nread\nexit 3\n", "");
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::TaskFailed));
    assert_eq!(r.exit_code, Some(3));
}

#[tokio::test]
async fn no_result_zero_exit_is_unknown() {
    let env = TestEnv::with_fake_claude("c", "read\nread\nemit not json\n", "");
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::Unknown));
    assert!(
        env.transcript(&run)
            .iter()
            .any(|l| l["stream"] == "stdout" && l["line"] == "not json")
    );
}

#[tokio::test]
async fn unknown_control_request_gets_error_and_run_continues() {
    let ctl =
        r#"{"type":"control_request","request_id":"x1","request":{"subtype":"hook_callback"}}"#;
    let env = TestEnv::with_fake_claude(
        "c",
        &format!("read\nread\nemit {ctl}\nread\nemit {RESULT_OK}\nwait-eof\n"),
        "",
    );
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.claude_received("c");
    assert_eq!(got[2]["response"]["subtype"], "error");
    assert_eq!(got[2]["response"]["request_id"], "x1");
}

fn verify_env(agent_cmd: &str, verify: &[&str]) -> TestEnv {
    let mut cmds = toml_edit::Array::new();
    for c in verify {
        cmds.push(*c);
    }
    TestEnv::with_config(&TestEnv::exec_profiles_toml(
        &format!("[verify]\ncommands = {cmds}\n"),
        &[("p", agent_cmd)],
    ))
}

#[tokio::test]
async fn verify_runs_after_success() {
    let env = verify_env("touch done.txt", &["test -f done.txt"]);
    let run = env.start_run("p").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: Some(true)
        },
        "{}",
        env.supervisor_log(&run)
    );
    let dir = env.run_dir(&run);
    let report = herd_verify::read_report(&dir.join(herd_cli::supervisor::VERIFY_JSON)).unwrap();
    assert_eq!(report.passed, Some(true));
    assert!(dir.join("verify-1.log").exists());

    let env = verify_env("true", &["test -f done.txt"]);
    let run = env.start_run("p").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: Some(false)
        }
    );

    let env = verify_env("touch done.txt; exit 1", &["test -f done.txt"]);
    let run = env.start_run("p").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Failed(FailureKind::TaskFailed));
    assert!(!env.run_dir(&run).join("verify.json").exists());
}

#[tokio::test]
async fn agent_work_is_committed() {
    let env = verify_env("echo x > new.txt", &["touch artifact.txt"]);
    let run = env.start_run("p").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Done {
            verify_passed: Some(true)
        },
        "{}",
        env.supervisor_log(&run)
    );
    let base = r.base_commit.unwrap();
    assert_eq!(
        env.git_stdout(&["rev-list", "--count", &format!("{base}..herd/task-1/p")]),
        "1"
    );
    assert_eq!(
        env.git_stdout(&["log", "-1", "--format=%s", "herd/task-1/p"]),
        "herd: test task (task-1, p)"
    );
    let files = env.git_stdout(&["show", "--name-only", "--format=", "herd/task-1/p"]);
    assert!(files.lines().any(|f| f == "new.txt"), "{files}");
    assert!(!files.contains("artifact.txt"), "{files}");
    let diff = env.diff(&run);
    assert!(diff.contains("new.txt"));
    assert!(!diff.contains("artifact.txt"));
}

#[tokio::test]
async fn herd_commit_skips_repo_hooks() {
    let env = verify_env("echo x > new.txt", &[]);
    let hooks = env.root().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    let marker = env.root().join("hook-ran");
    common::write_executable(
        &hooks.join("pre-commit"),
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );
    env.git_stdout(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
    // Sanity: the hook does fire for an ordinary commit.
    env.git_stdout(&["commit", "--allow-empty", "-q", "-m", "probe"]);
    assert!(marker.exists());
    std::fs::remove_file(&marker).unwrap();

    let run = env.start_run("p").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    assert_eq!(
        env.git_stdout(&["log", "-1", "--format=%s", "herd/task-1/p"]),
        "herd: test task (task-1, p)"
    );
    assert!(!marker.exists());
}

#[tokio::test]
async fn abort_during_verify() {
    let env = verify_env("true", &["sleep 30"]);
    let run = env.start_run("p").await;
    let r = env.wait_state(&run, RunState::Verifying).await;
    // Cleared before verify: abort works through abort_requested only.
    assert_eq!(r.agent_pgid, None);
    let t0 = Instant::now();
    env.herd(["abort", "task-1"])
        .timeout(Duration::from_secs(30))
        .assert()
        .success();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Aborted, "{}", env.supervisor_log(&run));
    assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", t0.elapsed());
}

#[tokio::test]
async fn parked_command_is_approved_in_next_turn() {
    let again = json!({
        "type": "control_request",
        "request_id": "req-2",
        "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "make deploy"}}
    });
    // Turn 1: ask, get the park answer, end the turn. Turn 2 (started by herd
    // with the decision): ask the same thing again, then finish.
    let scenario = format!(
        "read\nread\nemit {}\nread\nemit {RESULT_OK}\nread\nemit {again}\nread\nemit {RESULT_OK}\nwait-eof\n",
        bash("make deploy")
    );
    let env = TestEnv::with_fake_claude("c", &scenario, "blocking_approval = false\n");
    let run = env.start_run("c").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Command);
    assert_eq!(reqs[0].summary, "make deploy");
    env.wait_state(&run, RunState::Waiting).await;
    // The CLI was answered at once, before any decision.
    let deadline = Instant::now() + Duration::from_secs(20);
    let got = loop {
        let got = env.claude_received("c");
        if got.len() >= 3 || Instant::now() > deadline {
            break got;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(got.len(), 3, "{got:?}");
    let resp = &got[2]["response"]["response"];
    assert_eq!(resp["behavior"], "deny");
    assert_eq!(resp["message"], herd_adapters::session::PARK_MESSAGE);

    // `herd approve` needs a terminal; decide through the store like the other tests.
    let store = env.store().await;
    assert!(
        store
            .decide_request(reqs[0].id, RequestState::Approved, None, now_ms())
            .await
            .unwrap()
    );
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.claude_received("c");
    assert_eq!(got.len(), 5, "{got:?}");
    assert_eq!(got[3]["type"], "user");
    let text = got[3]["message"]["content"].as_str().unwrap();
    assert_eq!(
        text,
        "herd: decisions on your earlier requests:\n- make deploy: approved. Do it now; the same request will be allowed once."
    );
    assert_eq!(got[4]["response"]["request_id"], "req-2");
    assert_eq!(got[4]["response"]["response"]["behavior"], "allow");
    // The re-ask used the one-shot grant: no second request.
    let all = env.wait_requests(&run, 1).await;
    assert_eq!(all[0].state, RequestState::Approved);
}
