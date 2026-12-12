//! The `antigravity` adapter (`agy acp`) against a fake agy.

mod common;

use common::TestEnv;
use herd_cli::inbox::{Verdict, decide};
use herd_core::request::{RequestKind, RequestState};
use herd_core::state::RunState;
use serde_json::{Value, json};

const DONE_NO_VERIFY: RunState = RunState::Done {
    verify_passed: None,
};

/// `read`/`emit` lines for the handshake: initialize, session/new, session/prompt.
fn handshake() -> String {
    format!(
        "read\nemit {}\nread\nemit {}\nread\n",
        json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}),
        json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}),
    )
}

fn chunk(text: &str) -> String {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{
        "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}})
    .to_string()
}

fn end_turn(id: u64) -> String {
    json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}).to_string()
}

fn execute_request() -> String {
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/m1/fixtures/antigravity/acp_request_permission_execute.json"
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    v.to_string()
}

/// Handshake, one `run_command` permission request, its answer read, a chunk,
/// and the end of the turn.
fn execute_scenario() -> String {
    format!(
        "{}emit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        execute_request(),
        chunk("done"),
        end_turn(3)
    )
}

#[tokio::test]
async fn agy_run_with_home_passes_flags() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::with_fake_cli("ag", "antigravity", &execute_scenario(), "");
    let home = env.root().join("agyhome");
    for d in [home.clone(), home.join("app-data"), home.join("gemini")] {
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let toml = std::fs::read_to_string(&env.paths.config).unwrap();
    let toml = toml.replacen(
        "kind = \"antigravity\"\n",
        &format!("kind = \"antigravity\"\nhome = \"{}\"\n", home.display()),
        1,
    );
    std::fs::write(&env.paths.config, toml).unwrap();
    let run = env.start_run("ag").await;
    let reqs = env.wait_requests(&run, 1).await;
    let store = env.store().await;
    decide(&store, reqs[0].id, Verdict::Approve, common::now_ms())
        .await
        .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let argv = std::fs::read_to_string(env.cli_dir("ag").join("argv.txt")).unwrap();
    assert_eq!(
        argv,
        format!(
            "acp\n--app-data-dir\n{h}/app-data\n--gemini-dir\n{h}/gemini\n",
            h = home.display()
        )
    );
}

#[tokio::test]
async fn acp_run_done() {
    let env = TestEnv::with_fake_cli("ag", "antigravity", &execute_scenario(), "");
    let run = env.start_run("ag").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Command);
    assert_eq!(reqs[0].summary, "echo herd-probe > probe.txt");
    let store = env.store().await;
    decide(&store, reqs[0].id, Verdict::Approve, common::now_ms())
        .await
        .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));

    let argv = std::fs::read_to_string(env.cli_dir("ag").join("argv.txt")).unwrap();
    assert_eq!(argv, "acp\n");
    let cwd = std::fs::read_to_string(env.cli_dir("ag").join("cwd.txt")).unwrap();
    assert_eq!(cwd.trim(), r.worktree.unwrap().to_str().unwrap());

    let got = env.received("ag");
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(got[0]["method"], "initialize");
    assert_eq!(got[1]["method"], "session/new");
    let server = &got[1]["params"]["mcpServers"][0];
    let name = server["name"].as_str().unwrap();
    assert!(
        name.len() == 13
            && name.starts_with("herd-")
            && name[5..].bytes().all(|b| b.is_ascii_hexdigit()),
        "{name}"
    );
    let exe = std::path::Path::new(env!("CARGO_BIN_EXE_herd"));
    assert_eq!(server["command"], exe.to_str().unwrap());
    assert_eq!(
        server["args"],
        json!([
            "__mcp",
            "--run",
            run.as_str(),
            "--repo",
            env.repo.to_str().unwrap()
        ])
    );
    assert_eq!(got[2]["method"], "session/prompt");
    assert_eq!(got[2]["params"]["sessionId"], "s1");
    let prompt = got[2]["params"]["prompt"][0]["text"].as_str().unwrap();
    assert!(
        prompt.starts_with("the test prompt")
            && prompt.ends_with("call the ask_user tool instead of guessing."),
        "{prompt}"
    );
    assert_eq!(
        got[3],
        json!({"jsonrpc":"2.0","id":"1","result":{"outcome":{"outcome":"selected","optionId":"allow"}}})
    );
}

#[tokio::test]
async fn acp_end_of_turn_question() {
    let scenario = format!(
        "{}emit {}\nemit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        chunk("Which separator should I use?"),
        end_turn(3),
        chunk("done"),
        end_turn(4)
    );
    let env = TestEnv::with_fake_cli("ag", "antigravity", &scenario, "");
    let run = env.start_run("ag").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Question);
    assert_eq!(reqs[0].summary, "Which separator should I use?");
    let store = env.store().await;
    decide(
        &store,
        reqs[0].id,
        Verdict::Answer("use ;".into()),
        common::now_ms(),
    )
    .await
    .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.received("ag");
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(
        got[3],
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"use ;"}]}})
    );
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].state, RequestState::Answered);
}

#[tokio::test]
async fn token_never_in_transcript() {
    let env = TestEnv::with_fake_cli("ag", "antigravity", "", "");
    let dir = env.cli_dir("ag");
    // After the handshake the fake also prints the token it got to stdout and stderr.
    let scenario = format!(
        "{}sh grep -o 'HERD_MCP_TOKEN\",\"value\":\"[0-9a-f]*' '{}/received.jsonl' | tee /dev/stderr\nemit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        dir.display(),
        execute_request(),
        chunk("done"),
        end_turn(3)
    );
    std::fs::write(dir.join("scenario"), scenario).unwrap();

    let run = env.start_run("ag").await;
    let reqs = env.wait_requests(&run, 1).await;
    let got = env.received("ag");
    let token = got[1]["params"]["mcpServers"][0]["env"][0]["value"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        got[1]["params"]["mcpServers"][0]["env"][0]["name"],
        "HERD_MCP_TOKEN"
    );
    assert_eq!(token.len(), 64);
    let store = env.store().await;
    // It is the run's token as stored.
    assert!(store.check_mcp_token(&run, &token).await.unwrap());
    decide(&store, reqs[0].id, Verdict::Approve, common::now_ms())
        .await
        .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));

    let transcript = std::fs::read_to_string(env.run_dir(&run).join("transcript.jsonl")).unwrap();
    let log = env.supervisor_log(&run);
    assert!(!transcript.contains(&token), "{transcript}");
    assert!(!log.contains(&token), "{log}");
    assert!(transcript.contains("<redacted>"), "{transcript}");
    // The echoed token on stdout and stderr was recorded, redacted.
    let t = env.transcript(&run);
    for stream in ["stdout", "stderr"] {
        assert!(
            t.iter()
                .any(|l| l["stream"] == stream
                    && l["line"].as_str().unwrap().contains("HERD_MCP_TOKEN")),
            "{stream}: {t:?}"
        );
    }
    let logs = env.herd(["logs", r.task.as_str()]).assert().success();
    let out = String::from_utf8_lossy(&logs.get_output().stdout).into_owned();
    assert!(!out.contains(&token));
    let show = env
        .herd(["show", &reqs[0].id.to_string()])
        .assert()
        .success();
    assert!(!String::from_utf8_lossy(&show.get_output().stdout).contains(&token));
}

#[tokio::test]
async fn fan_out_mixed_kinds() {
    let claude = format!(
        "read\nread\nemit {}\nwait-eof\n",
        json!({"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1"})
    );
    let agy = format!(
        "{}emit {}\nemit {}\nwait-eof\n",
        handshake(),
        chunk("done"),
        end_turn(3)
    );
    let env = TestEnv::with_fake_clis(
        &[("ag", "antigravity", &agy), ("cl", "claude", &claude)],
        "",
    );
    env.herd([
        "task", "add", "Mixed", "--agents", "ag,cl", "--prompt", "do it",
    ])
    .assert()
    .success();
    let store = env.store().await;
    let runs = store.list_runs(None).await.unwrap();
    assert_eq!(runs.len(), 2);
    for r in &runs {
        let r = env.wait_terminal(&r.id).await;
        assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&r.id));
    }
    env.wait_task_ready("task-1").await;
    assert_eq!(env.received("ag").len(), 3);
    assert_eq!(env.received("cl").len(), 2);
}

/// Adds a note to `run` and waits until the supervisor took it into its channel.
async fn deliver_note(env: &TestEnv, run: &herd_core::ids::RunId, text: &str) {
    let store = env.store().await;
    store.add_note(run, text, common::now_ms()).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !store.undelivered_notes(run).await.unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "note not picked up");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn note_during_question_sent_with_answer() {
    // One turn in flight at a time: the note waits for the answer and both go
    // in ONE session/prompt.
    let scenario = format!(
        "{}emit {}\nemit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        chunk("Which separator should I use?"),
        end_turn(3),
        chunk("done"),
        end_turn(4)
    );
    let env = TestEnv::with_fake_cli("ag", "antigravity", &scenario, "");
    let run = env.start_run("ag").await;
    let reqs = env.wait_requests(&run, 1).await;
    env.wait_state(&run, RunState::Waiting).await;
    let note = herd_adapters::session::note_text("Tabs or spaces?", "tabs");
    deliver_note(&env, &run, &note).await;
    let store = env.store().await;
    decide(
        &store,
        reqs[0].id,
        Verdict::Answer("use ;".into()),
        common::now_ms(),
    )
    .await
    .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.received("ag");
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(
        got[3],
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s1",
            "prompt":[{"type":"text","text":format!("use ;\n\n{note}")}]}})
    );
}

#[tokio::test]
async fn protocol_error_scrubbed_in_supervisor_log() {
    let env = TestEnv::with_fake_cli("ag", "antigravity", "", "");
    let dir = env.cli_dir("ag");
    // session/new is refused with an error message that echoes the token.
    let scenario = format!(
        "read\nemit {}\nread\nsh printf '{{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{{\"code\":1,\"message\":\"bad token %s\"}}}}\\n' \"$(grep -o '[0-9a-f]\\{{64\\}}' '{}/received.jsonl' | head -1)\"\nwait-eof\n",
        json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}),
        dir.display(),
    );
    std::fs::write(dir.join("scenario"), scenario).unwrap();
    let run = env.start_run("ag").await;
    env.wait_terminal(&run).await;
    let token = env.received("ag")[1]["params"]["mcpServers"][0]["env"][0]["value"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(token.len(), 64);
    let log = env.supervisor_log(&run);
    assert!(
        log.contains("agent protocol error: session/new: bad token <redacted>"),
        "{log}"
    );
    assert!(!log.contains(&token), "{log}");
}

#[test]
fn agy_login_without_home_is_bare() {
    let env = TestEnv::with_fake_cli("ag", "antigravity", "exit 0\n", "");
    env.herd(["profile", "login", "ag"]).assert().success();
    let argv = std::fs::read_to_string(env.cli_dir("ag").join("argv.txt")).unwrap();
    assert_eq!(argv, "");
}
