//! `herd __mcp`: the stdio MCP server exposing `ask_user` to one run.

mod common;

use std::process::Stdio;
use std::time::Duration;

use common::{TestEnv, now_ms};
use herd_cli::inbox::{self, Verdict};
use herd_core::ids::RunId;
use herd_core::request::{RequestKind, RequestState};
use herd_core::state::RunState;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const NOT_AUTHORIZED: &str = "herd: not authorized for this run";

struct Server {
    child: Child,
    stdin: ChildStdin,
    out: Lines<BufReader<ChildStdout>>,
}

impl Server {
    fn start(env: &TestEnv, run: &RunId, token: Option<&str>) -> Server {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_herd"));
        cmd.args(["__mcp", "--run", run.as_str(), "--repo"])
            .arg(&env.repo)
            // Not the repo: `--repo` alone must locate `.herd/`.
            .current_dir(env.herd_home.as_path())
            .env("HERD_HOME", &env.herd_home)
            .env_remove("HERD_MCP_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(t) = token {
            cmd.env("HERD_MCP_TOKEN", t);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap()).lines();
        Server { child, stdin, out }
    }

    async fn send(&mut self, msg: Value) {
        let mut line = serde_json::to_string(&msg).unwrap();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(20), self.out.next_line())
            .await
            .expect("no reply from herd __mcp within 20 s")
            .unwrap()
            .expect("herd __mcp closed stdout");
        serde_json::from_str(&line).unwrap()
    }

    async fn call(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let reply = self.recv().await;
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], id);
        reply
    }

    async fn ask(&mut self, id: i64, question: &str) -> Value {
        self.call(
            id,
            "tools/call",
            json!({"name":"ask_user","arguments":{"question":question}}),
        )
        .await
    }

    /// Closes stdin and checks the server exits 0 with an empty stderr.
    async fn finish(mut self) {
        drop(self.stdin);
        let status = tokio::time::timeout(Duration::from_secs(20), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        let mut err = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            tokio::io::AsyncReadExt::read_to_string(&mut e, &mut err)
                .await
                .unwrap();
        }
        assert!(status.success(), "exit {status:?}, stderr: {err}");
        assert_eq!(err, "");
    }
}

fn env() -> TestEnv {
    TestEnv::with_exec_profiles(&[("agy", "true"), ("other", "true")])
}

/// A `Running` run of `profile` with `token` stored.
async fn running_run(env: &TestEnv, profile: &str, token: &str) -> RunId {
    let run = env.new_run(profile).await;
    let store = env.store().await;
    store.set_run_state(&run, &RunState::Running).await.unwrap();
    store.set_mcp_token(&run, token).await.unwrap();
    run
}

async fn request_count(env: &TestEnv) -> usize {
    env.store()
        .await
        .list_requests(None, 0)
        .await
        .unwrap()
        .len()
}

async fn wait_pending(env: &TestEnv) -> i64 {
    let store = env.store().await;
    for _ in 0..200 {
        let pending = store
            .list_requests(Some(RequestState::Pending), 0)
            .await
            .unwrap();
        if let Some(r) = pending.first() {
            return r.id;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no pending request appeared");
}

fn text_result(reply: &Value) -> (&str, bool) {
    let r = &reply["result"];
    assert_eq!(r["content"].as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(r["content"][0]["type"], "text");
    (
        r["content"][0]["text"].as_str().unwrap(),
        r["isError"].as_bool().unwrap_or(false),
    )
}

#[tokio::test]
async fn lists_only_ask_user() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    let init = s
        .call(
            1,
            "initialize",
            json!({"protocolVersion":"2025-03-26","capabilities":{},
                   "clientInfo":{"name":"t","version":"0"}}),
        )
        .await;
    assert_eq!(
        init["result"],
        json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},
               "serverInfo":{"name":"herd","version":env!("CARGO_PKG_VERSION")}})
    );
    // A notification gets no reply: the next line answers id 2.
    s.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await;
    let list = s.call(2, "tools/list", json!({})).await;
    assert_eq!(
        list["result"],
        json!({"tools":[{
            "name":"ask_user",
            "description":"Ask the human user a clarifying question and wait for the answer. Use it whenever information is missing instead of guessing.",
            "inputSchema":{"type":"object","properties":{"question":{"type":"string"}},"required":["question"]}
        }]})
    );
    s.finish().await;
}

#[tokio::test]
async fn initialize_defaults_protocol_version() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    let init = s.call(1, "initialize", json!({})).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    s.finish().await;
}

#[tokio::test]
async fn ask_user_creates_question_and_returns_answer() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    let long = format!("Which colour?{}", "x".repeat(3000));
    s.send(json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
                  "params":{"name":"ask_user","arguments":{"question":long}}}))
        .await;
    let id = wait_pending(&env).await;
    let store = env.store().await;
    let req = store.get_request(id).await.unwrap().unwrap();
    assert_eq!(req.run, run);
    assert_eq!(req.kind, RequestKind::Question);
    assert_eq!(req.summary.chars().count(), 2000);
    assert!(req.summary.starts_with("Which colour?"));
    assert_eq!(req.detail, json!({"source":"ask_user"}));
    inbox::decide(&store, id, Verdict::Answer("blue".into()), now_ms())
        .await
        .unwrap();
    let reply = s.recv().await;
    assert_eq!(reply["id"], 7);
    assert_eq!(
        reply["result"],
        json!({"content":[{"type":"text","text":"blue"}]})
    );
    s.finish().await;
}

#[tokio::test]
async fn deny_returns_guidance_text() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    s.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                  "params":{"name":"ask_user","arguments":{"question":"Which db?"}}}))
        .await;
    let id = wait_pending(&env).await;
    let store = env.store().await;
    inbox::decide(&store, id, Verdict::Deny(Some("not now".into())), now_ms())
        .await
        .unwrap();
    let reply = s.recv().await;
    assert_eq!(
        reply["result"],
        json!({"content":[{"type":"text","text":
            "[herd] The user did not answer: not now. Do not guess; explain what you need and stop."}],
            "isError":false})
    );
    s.finish().await;
}

#[tokio::test]
async fn empty_question_is_an_error() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    let reply = s.ask(1, "  \n").await;
    assert_eq!(text_result(&reply), ("herd: question is empty", true));
    assert_eq!(request_count(&env).await, 0);
    s.finish().await;
}

#[tokio::test]
async fn wrong_token_creates_nothing() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    for token in [Some(OTHER), Some(""), None] {
        let mut s = Server::start(&env, &run, token);
        let reply = s.ask(1, "Which colour?").await;
        assert_eq!(text_result(&reply), (NOT_AUTHORIZED, true), "{token:?}");
        s.finish().await;
    }
    assert_eq!(request_count(&env).await, 0);
}

#[tokio::test]
async fn other_runs_token_rejected() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let other = running_run(&env, "other", OTHER).await;
    // The other run's valid token, presented for this run.
    let mut s = Server::start(&env, &run, Some(OTHER));
    let reply = s.ask(1, "Which colour?").await;
    assert_eq!(text_result(&reply), (NOT_AUTHORIZED, true));
    s.finish().await;
    // And this run's token for the other run.
    let mut s = Server::start(&env, &other, Some(TOKEN));
    let reply = s.ask(1, "Which colour?").await;
    assert_eq!(text_result(&reply), (NOT_AUTHORIZED, true));
    s.finish().await;
    assert_eq!(request_count(&env).await, 0);
}

#[tokio::test]
async fn finished_run_rejected() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    // The token is checked on every call, not only at startup.
    env.store()
        .await
        .set_run_state(&run, &RunState::Aborted)
        .await
        .unwrap();
    let reply = s.ask(1, "Which colour?").await;
    assert_eq!(text_result(&reply), (NOT_AUTHORIZED, true));
    s.finish().await;
    assert_eq!(request_count(&env).await, 0);
}

#[tokio::test]
async fn unknown_method_errors() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    let reply = s.call(5, "resources/list", json!({})).await;
    assert_eq!(reply["error"]["code"], -32601);
    assert!(reply.get("result").is_none());
    // An unknown tool is not ask_user: nothing is created.
    let reply = s
        .call(6, "tools/call", json!({"name":"run_shell","arguments":{}}))
        .await;
    assert_eq!(reply["error"]["code"], -32602);
    assert_eq!(request_count(&env).await, 0);
    s.finish().await;
}

#[tokio::test]
async fn refuses_to_start_without_state() {
    let env = env();
    let run = RunId::parse("task-1-agy").unwrap();
    env.herd(["__mcp", "--run", run.as_str(), "--repo"])
        .arg(&env.repo)
        .env("HERD_MCP_TOKEN", TOKEN)
        .write_stdin("")
        .assert()
        .failure()
        .stdout("")
        .stderr(predicates::str::contains("no herd state"));
    assert!(!env.paths.herd_dir.exists());
}

#[tokio::test]
async fn cancelled_call_expires_request_without_reply() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    s.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call",
                  "params":{"name":"ask_user","arguments":{"question":"Which db?"}}}))
        .await;
    let id = wait_pending(&env).await;
    env.wait_state(&run, RunState::Waiting).await;
    s.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                  "params":{"requestId":4,"reason":"user stopped"}}))
        .await;
    let store = env.store().await;
    let mut state = RequestState::Pending;
    for _ in 0..200 {
        state = store.get_request(id).await.unwrap().unwrap().state;
        if state != RequestState::Pending {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state, RequestState::Expired);
    env.wait_state(&run, RunState::Running).await;
    // The next reply is for the next call: nothing was sent for id 4.
    let reply = s.call(5, "ping", json!({})).await;
    assert_eq!(reply["result"], json!({}));
    s.finish().await;
}

#[tokio::test]
async fn eof_expires_pending_requests() {
    let env = env();
    let run = running_run(&env, "agy", TOKEN).await;
    let mut s = Server::start(&env, &run, Some(TOKEN));
    s.send(json!({"jsonrpc":"2.0","id":4,"method":"tools/call",
                  "params":{"name":"ask_user","arguments":{"question":"Which db?"}}}))
        .await;
    let id = wait_pending(&env).await;
    env.wait_state(&run, RunState::Waiting).await;
    // Exits 0 once stdin closes; by then the request is no longer pending.
    s.finish().await;
    let store = env.store().await;
    assert_eq!(
        store.get_request(id).await.unwrap().unwrap().state,
        RequestState::Expired
    );
    assert_eq!(
        store.get_run(&run).await.unwrap().unwrap().state,
        RunState::Running
    );
}
