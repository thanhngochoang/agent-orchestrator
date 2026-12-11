//! The `codex` and `local` adapters (`codex app-server`) against a fake codex.

mod common;

use common::TestEnv;
use herd_cli::inbox::{Verdict, decide};
use herd_core::request::RequestKind;
use herd_core::state::RunState;
use predicates::prelude::*;
use serde_json::{Value, json};

const DONE_NO_VERIFY: RunState = RunState::Done {
    verify_passed: None,
};

fn fixture(name: &str) -> Value {
    let p = format!(
        "{}/../../docs/m3/fixtures/codex/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    v["messages"][0].clone()
}

/// `read`/`emit` lines for the handshake: initialize, initialized +
/// thread/start, turn/start (and its response).
fn handshake() -> String {
    format!(
        "read\nemit {}\nread\nread\nemit {}\nread\nemit {}\n",
        json!({"id":1,"result":{"userAgent":"fake"}}),
        json!({"id":2,"result":{"thread":{"id":"thr_1"}}}),
        json!({"id":3,"result":{"turn":{"id":"turn_1","status":"inProgress"}}}),
    )
}

fn agent_message(text: &str) -> String {
    json!({"method":"item/completed","params":{"threadId":"thr_1","turnId":"turn_1",
        "item":{"type":"agentMessage","id":"msg_1","text":text}}})
    .to_string()
}

fn turn_completed() -> String {
    json!({"method":"turn/completed","params":{"threadId":"thr_1",
        "turn":{"id":"turn_1","items":[],"status":"completed","error":null}}})
    .to_string()
}

/// The command approval fixture run in `cwd`.
fn command_in(cwd: &str) -> Value {
    let mut v = fixture("command_approval.json");
    v["params"]["cwd"] = json!(cwd);
    v
}

/// Handshake, one command approval (cwd `.`, the worktree), its answer read,
/// a message, the turn end.
fn command_scenario() -> String {
    format!(
        "{}emit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        command_in("."),
        agent_message("done"),
        turn_completed()
    )
}

#[tokio::test]
async fn codex_run_done() {
    let env = TestEnv::with_fake_cli("cx", "codex", &command_scenario(), "");
    let run = env.start_run("cx").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Command);
    assert_eq!(reqs[0].summary, "Write the probe file");
    let store = env.store().await;
    decide(&store, reqs[0].id, Verdict::Approve, common::now_ms())
        .await
        .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));

    let argv = std::fs::read_to_string(env.cli_dir("cx").join("argv.txt")).unwrap();
    assert_eq!(argv, "app-server\n");
    let worktree = r.worktree.unwrap();
    let cwd = std::fs::read_to_string(env.cli_dir("cx").join("cwd.txt")).unwrap();
    assert_eq!(cwd.trim(), worktree.to_str().unwrap());

    let got = env.received("cx");
    assert_eq!(got.len(), 5, "{got:?}");
    assert_eq!(got[0]["method"], "initialize");
    assert_eq!(got[0]["params"]["clientInfo"]["name"], "herd");
    assert_eq!(got[1], json!({"method":"initialized","params":{}}));
    assert_eq!(
        got[2],
        json!({"id":2,"method":"thread/start","params":{
            "cwd": worktree.to_str().unwrap(),
            "approvalPolicy": "untrusted",
            "sandbox": "workspace-write",
        }})
    );
    assert_eq!(got[3]["method"], "turn/start");
    assert_eq!(got[3]["params"]["threadId"], "thr_1");
    let prompt = got[3]["params"]["input"][0]["text"].as_str().unwrap();
    assert!(
        prompt.starts_with("the test prompt")
            && prompt.ends_with("end your turn with one question to the user instead of guessing."),
        "{prompt}"
    );
    assert_eq!(got[4], json!({"id":0,"result":{"decision":"accept"}}));
}

#[tokio::test]
async fn codex_decline() {
    let env = TestEnv::with_fake_cli("cx", "codex", &command_scenario(), "");
    let run = env.start_run("cx").await;
    let reqs = env.wait_requests(&run, 1).await;
    let store = env.store().await;
    decide(
        &store,
        reqs[0].id,
        Verdict::Deny(Some("not that".into())),
        common::now_ms(),
    )
    .await
    .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.received("cx");
    assert_eq!(got[4], json!({"id":0,"result":{"decision":"decline"}}));
}

#[tokio::test]
async fn auto_approve_ignored_outside_worktree() {
    // `echo` is auto-approved, but this one runs in the main repo: it asks.
    let env = TestEnv::with_fake_cli("cx", "codex", "", "auto_approve = [\"echo\"]");
    let scenario = format!(
        "{}emit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        command_in(env.repo.to_str().unwrap()),
        agent_message("done"),
        turn_completed()
    );
    std::fs::write(env.cli_dir("cx").join("scenario"), scenario).unwrap();
    let run = env.start_run("cx").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Permission);
    assert_eq!(reqs[0].state, herd_core::request::RequestState::Pending);
    let store = env.store().await;
    decide(&store, reqs[0].id, Verdict::Deny(None), common::now_ms())
        .await
        .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    assert_eq!(
        env.received("cx")[4],
        json!({"id":0,"result":{"decision":"decline"}})
    );
}

#[tokio::test]
async fn auth_refresh_refused_and_redacted() {
    let scenario = format!(
        "{}emit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        fixture("auth_refresh.json"),
        agent_message("done"),
        turn_completed()
    );
    let env = TestEnv::with_fake_cli("cx", "codex", &scenario, "");
    let run = env.start_run("cx").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.received("cx");
    assert_eq!(
        got[4],
        json!({"id":3,"error":{"code":-32601,"message":"not supported by herd"}})
    );
    // No request reached the inbox, and the params never reached the transcript.
    assert!(env.wait_requests(&run, 0).await.is_empty());
    let transcript = std::fs::read_to_string(env.run_dir(&run).join("transcript.jsonl")).unwrap();
    assert!(!transcript.contains("SECRET"), "{transcript}");
    assert!(!transcript.contains("previousAccountId"), "{transcript}");
    let t = env.transcript(&run);
    assert!(
        t.iter().any(|l| l["stream"] == "stdout"
            && serde_json::from_str::<Value>(l["line"].as_str().unwrap()).ok()
                == Some(
                    json!({"method":"account/chatgptAuthTokens/refresh","params":"<redacted>"})
                )),
        "{t:?}"
    );
}

#[tokio::test]
async fn codex_end_of_turn_question() {
    let scenario = format!(
        "{}emit {}\nemit {}\nread\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        agent_message("Which separator should I use?"),
        turn_completed(),
        agent_message("done"),
        turn_completed()
    );
    let env = TestEnv::with_fake_cli("cx", "codex", &scenario, "");
    let run = env.start_run("cx").await;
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
    let got = env.received("cx");
    assert_eq!(
        got[4],
        json!({"id":4,"method":"turn/start","params":{"threadId":"thr_1","input":[{"type":"text","text":"use ;"}]}})
    );
}

#[tokio::test]
async fn codex_home_env_passed() {
    for kind in ["codex", "local"] {
        let scenario = format!(
            "sh printf '%s\\n%s\\n' \"$CODEX_HOME\" \"$HERD_RUN_ID\" > \"$CODEX_HOME/env.txt\"\n{}emit {}\nemit {}\nwait-eof\n",
            handshake(),
            agent_message("done"),
            turn_completed()
        );
        let env = TestEnv::with_fake_cli("cx", kind, &scenario, "");
        let run = env.start_run("cx").await;
        let r = env.wait_terminal(&run).await;
        assert_eq!(
            r.state,
            DONE_NO_VERIFY,
            "{kind}: {}",
            env.supervisor_log(&run)
        );
        let got = std::fs::read_to_string(env.cli_dir("cx").join("env.txt")).unwrap();
        assert_eq!(
            got,
            format!("{}\n{}\n", env.cli_dir("cx").display(), run.as_str()),
            "{kind}"
        );
        let thread = &env.received("cx")[2];
        let model = (kind == "local").then_some("fake-model");
        assert_eq!(
            thread["params"]["model"].as_str(),
            model,
            "{kind}: {thread}"
        );
    }
}

#[tokio::test]
async fn usage_limit_cools_profile_down() {
    // The fixture's turn, renamed to the turn the fake's turn/start named.
    let mut limit = fixture("turn_completed_usage_limit.json");
    limit["params"]["turn"]["id"] = json!("turn_1");
    let scenario = format!("{}emit {}\nwait-eof\n", handshake(), limit);
    let env = TestEnv::with_fake_cli("cx", "codex", &scenario, "");
    let run = env.start_run("cx").await;
    let r = env.wait_terminal(&run).await;
    assert!(
        matches!(
            r.state,
            RunState::Failed(herd_core::state::FailureKind::QuotaExhausted { .. })
        ),
        "{:?}\n{}",
        r.state,
        env.supervisor_log(&run)
    );
    env.herd(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("cooldown until"));
}

const LOCAL_CONFIG: &str = "model = \"qwen3-coder\"
model_provider = \"herd-local\"

[model_providers.herd-local]
name = \"herd local\"
base_url = \"http://localhost:11434/v1\"
wire_api = \"responses\"
";

#[test]
fn local_profile_add_writes_config() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let add = || {
        env.herd([
            "profile",
            "add",
            "lo",
            "--kind",
            "local",
            "--endpoint",
            "http://localhost:11434/v1",
            "--model",
            "qwen3-coder",
        ])
        .assert()
        .success()
    };
    let home = env.herd_home.join("profiles/lo");
    let path = home.join("config.toml");
    let out = add();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(
        stdout.contains(&format!("wrote {}", path.display())),
        "{stdout}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), LOCAL_CONFIG);
    assert_eq!(
        std::fs::metadata(&home).unwrap().permissions().mode() & 0o777,
        0o700
    );

    // The user edits the file; a new profile with the same home keeps it.
    std::fs::write(&path, "model = \"mine\"\n").unwrap();
    std::fs::write(&env.paths.config, "").unwrap();
    let out = add();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(
        stdout.contains(&format!("kept existing {}", path.display())),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "model = \"mine\"\n"
    );

    // codex profiles get no config.toml.
    env.herd(["profile", "add", "cx", "--kind", "codex"])
        .assert()
        .success()
        .stdout(predicates::str::contains("config.toml").not());
    assert!(!env.herd_home.join("profiles/cx/config.toml").exists());
}

#[test]
fn local_config_values_are_toml_escaped() {
    let env = TestEnv::new();
    env.herd([
        "profile",
        "add",
        "lo",
        "--kind",
        "local",
        "--endpoint",
        "http://h/\"x\"",
        "--model",
        "a\\b",
    ])
    .assert()
    .success();
    let text = std::fs::read_to_string(env.herd_home.join("profiles/lo/config.toml")).unwrap();
    let v: toml_edit::DocumentMut = text.parse().unwrap();
    assert_eq!(v["model"].as_str(), Some("a\\b"));
    assert_eq!(
        v["model_providers"]["herd-local"]["base_url"].as_str(),
        Some("http://h/\"x\"")
    );
}

#[tokio::test]
async fn note_during_question_sent_with_answer() {
    // One turn in flight at a time: the note waits for the answer and both go
    // in ONE turn/start.
    let scenario = format!(
        "{}emit {}\nemit {}\nread\nemit {}\nemit {}\nemit {}\nwait-eof\n",
        handshake(),
        agent_message("Which separator should I use?"),
        turn_completed(),
        json!({"id":4,"result":{"turn":{"id":"turn_2","status":"inProgress"}}}),
        agent_message("done"),
        json!({"method":"turn/completed","params":{"threadId":"thr_1",
            "turn":{"id":"turn_2","items":[],"status":"completed","error":null}}}),
    );
    let env = TestEnv::with_fake_cli("cx", "codex", &scenario, "");
    let run = env.start_run("cx").await;
    let reqs = env.wait_requests(&run, 1).await;
    env.wait_state(&run, RunState::Waiting).await;
    let store = env.store().await;
    let note = herd_adapters::session::note_text("Tabs or spaces?", "tabs");
    store.add_note(&run, &note, common::now_ms()).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !store.undelivered_notes(&run).await.unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "note not picked up");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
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
    let got = env.received("cx");
    assert_eq!(got.len(), 5, "{got:?}");
    assert_eq!(
        got[4],
        json!({"id":4,"method":"turn/start","params":{"threadId":"thr_1",
            "input":[{"type":"text","text":format!("use ;\n\n{note}")}]}})
    );
}
