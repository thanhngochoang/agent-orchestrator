//! `herd __mcp`: a stdio MCP server exposing only `ask_user`, for agents
//! without a native ask channel (agy). One-way: it can only create question
//! requests for its own run and read their answers, and every call must carry
//! the run's token (`HERD_MCP_TOKEN`), checked against the store each time.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use herd_approvals::{Policy, StoreBroker};
use herd_core::config::HerdConfig;
use herd_core::ids::RunId;
use herd_core::request::{Ask, Decision, EXPIRED_MESSAGE, RequestKind};
use herd_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::paths::HerdPaths;

pub const TOOL_NAME: &str = "ask_user";
pub const TOOL_DESCRIPTION: &str = "Ask the human user a clarifying question and wait for the answer. Use it whenever information is missing instead of guessing.";
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
const NOT_AUTHORIZED: &str = "herd: not authorized for this run";
const EMPTY_QUESTION: &str = "herd: question is empty";
const SUMMARY_MAX: usize = 2000;

fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("cannot read /dev/urandom");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// A run's MCP token: 32 random bytes, hex.
pub fn new_token() -> String {
    random_hex(32)
}

/// 4 random bytes, hex (the `herd-<nonce>` server name).
pub fn new_nonce() -> String {
    random_hex(4)
}

fn tool_text(text: &str, is_error: Option<bool>) -> Value {
    let mut v = json!({"content": [{"type": "text", "text": text}]});
    if let Some(e) = is_error {
        v["isError"] = json!(e);
    }
    v
}

/// What the agent gets for a question that was not answered.
fn not_answered(decision: &Decision) -> String {
    let reason = match decision {
        Decision::Deny { message } if message == EXPIRED_MESSAGE => "expired",
        Decision::Deny { message } => message.as_str(),
        Decision::Allow | Decision::Answer { .. } => "expired",
    };
    format!(
        "[herd] The user did not answer: {reason}. Do not guess; explain what you need and stop."
    )
}

struct Ctx {
    store: Store,
    run: RunId,
    token: Option<String>,
    broker: StoreBroker,
}

impl Ctx {
    async fn authorized(&self) -> bool {
        match &self.token {
            Some(t) => self
                .store
                .check_mcp_token(&self.run, t)
                .await
                .unwrap_or(false),
            None => false,
        }
    }

    /// Result of a `tools/call` for `ask_user`. When `cancel` resolves first,
    /// the request is decided `Expired` (see [`StoreBroker::decide_or_cancel`]).
    async fn ask_user(&self, args: &Value, cancel: impl Future<Output = ()>) -> Value {
        if !self.authorized().await {
            return tool_text(NOT_AUTHORIZED, Some(true));
        }
        let question = args.get("question").and_then(Value::as_str).unwrap_or("");
        if question.trim().is_empty() {
            return tool_text(EMPTY_QUESTION, Some(true));
        }
        let ask = Ask {
            kind: RequestKind::Question,
            summary: question.chars().take(SUMMARY_MAX).collect(),
            detail: json!({"source": "ask_user"}),
            command: None,
            paths: vec![],
        };
        match self.broker.decide_or_cancel(ask, cancel).await {
            Decision::Answer { text } => tool_text(&text, None),
            other => tool_text(&not_answered(&other), Some(false)),
        }
    }
}

fn reply(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// In-flight `ask_user` calls: JSON-RPC id (as JSON text) → cancel signal.
/// A call whose entry is gone when it finishes was cancelled: no reply.
type InFlight = Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<()>>>>;

/// Serves MCP (JSON-RPC 2.0, one message per line) until `stdin` ends.
/// `tools/call` requests run concurrently: a question may wait a long time.
/// `notifications/cancelled` for an in-flight `ask_user` call, and the end of
/// `stdin` for every one, decide its pending request `Expired`; a cancelled
/// call gets no reply.
pub async fn serve<R, W>(
    repo: &Path,
    run: &RunId,
    token: Option<String>,
    stdin: R,
    stdout: W,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let paths = HerdPaths::discover(repo)?;
    if !paths.has_state() {
        bail!("no herd state in {}", paths.repo.display());
    }
    let cfg = HerdConfig::load(&paths.config)
        .with_context(|| format!("cannot load {}", paths.config.display()))?;
    let store = Store::open(&paths.db)
        .await
        .with_context(|| format!("cannot open {}", paths.db.display()))?;
    let worktree = store
        .get_run(run)
        .await?
        .and_then(|r| r.worktree)
        .unwrap_or_else(|| paths.repo.clone());
    let broker = StoreBroker::new(
        store.clone(),
        run.clone(),
        Policy {
            worktree,
            auto_approve: vec![],
        },
        cfg.project.approval_timeout,
        Arc::new(|_: &str| {}),
    );
    let ctx = Arc::new(Ctx {
        store,
        run: run.clone(),
        token: token.filter(|t| !t.is_empty()),
        broker,
    });

    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = stdout;
        while let Some(msg) = rx.recv().await {
            let mut line = msg.to_string();
            line.push('\n');
            stdout.write_all(line.as_bytes()).await?;
            stdout.flush().await?;
        }
        anyhow::Ok(())
    });

    let mut lines = BufReader::new(stdin).lines();
    let mut calls = tokio::task::JoinSet::new();
    let in_flight: InFlight = Arc::default();
    let cancel_all = |in_flight: &InFlight| {
        let all: Vec<_> = in_flight.lock().expect("in-flight lock").drain().collect();
        for (_, tx) in all {
            let _ = tx.send(());
        }
    };
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let _ = tx.send(error(Value::Null, -32700, "parse error"));
                continue;
            }
        };
        let method = msg.get("method").and_then(Value::as_str);
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        // Notifications (and responses) carry no id and get no reply.
        let Some(id) = msg.get("id").filter(|i| !i.is_null()).cloned() else {
            if method == Some("notifications/cancelled")
                && let Some(rid) = params.get("requestId")
            {
                let tx = in_flight
                    .lock()
                    .expect("in-flight lock")
                    .remove(&rid.to_string());
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
            }
            continue;
        };
        let Some(method) = method else {
            continue;
        };
        match method {
            "initialize" => {
                let version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PROTOCOL_VERSION);
                let _ = tx.send(reply(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "herd", "version": env!("CARGO_PKG_VERSION")},
                    }),
                ));
            }
            "ping" => {
                let _ = tx.send(reply(id, json!({})));
            }
            "tools/list" => {
                let _ = tx.send(reply(
                    id,
                    json!({"tools": [{
                        "name": TOOL_NAME,
                        "description": TOOL_DESCRIPTION,
                        "inputSchema": {
                            "type": "object",
                            "properties": {"question": {"type": "string"}},
                            "required": ["question"],
                        },
                    }]}),
                ));
            }
            "tools/call" if params.get("name").and_then(Value::as_str) == Some(TOOL_NAME) => {
                let ctx = Arc::clone(&ctx);
                let tx = tx.clone();
                let key = id.to_string();
                let (cancel_tx, cancel_rx) = oneshot::channel();
                in_flight
                    .lock()
                    .expect("in-flight lock")
                    .insert(key.clone(), cancel_tx);
                let in_flight = Arc::clone(&in_flight);
                calls.spawn(async move {
                    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
                    let cancel = async {
                        let _ = cancel_rx.await;
                    };
                    let result = ctx.ask_user(&args, cancel).await;
                    let live = in_flight
                        .lock()
                        .expect("in-flight lock")
                        .remove(&key)
                        .is_some();
                    if live {
                        let _ = tx.send(reply(id, result));
                    }
                });
            }
            "tools/call" => {
                let _ = tx.send(error(id, -32602, "unknown tool"));
            }
            _ => {
                let _ = tx.send(error(id, -32601, "method not found"));
            }
        }
    }
    // The client is gone: nobody can read the answers of pending calls, so
    // their requests expire (each call cleans up its own before it ends).
    cancel_all(&in_flight);
    while calls.join_next().await.is_some() {}
    drop(tx);
    writer.await??;
    Ok(())
}
