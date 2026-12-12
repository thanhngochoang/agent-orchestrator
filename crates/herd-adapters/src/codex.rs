//! Codex `codex app-server` (also the `local` kind): JSON-RPC over stdio as a
//! [`Protocol`] (pure protocol layer, no process spawning).
//!
//! Built from the documented protocol (`codex-rs/app-server/README.md`,
//! `app-server-protocol`), not yet run against a real Codex. Field names are
//! fixed in the M3 plan; fixtures are in `docs/m3/fixtures/codex/`.
//!
//! Flow: `initialize` → (its result) notification `initialized` +
//! `thread/start {cwd, approvalPolicy: "untrusted", sandbox: "workspace-write"}`
//! → (its result, `thread.id`) `turn/start`. The turn ends with the
//! `turn/completed` notification. herd never asks for `approvalPolicy: "never"`
//! or `sandbox: "danger-full-access"`.

use std::collections::HashMap;
use std::path::PathBuf;

use herd_core::request::{Ask, Decision, RequestKind};
use herd_core::state::FailureKind;
use serde_json::{Value, json};

use crate::classify;
use crate::session::{Event, Protocol, TurnEnd};
use crate::worktree::cwd_outside;

pub const PROMPT_SUFFIX: &str = "\n\nIf you need information you do not have, end your turn with one question to the user instead of guessing.";

const APPROVAL_POLICY: &str = "untrusted";
const SANDBOX: &str = "workspace-write";
const REDACTED: &str = "<redacted>";

/// Arguments after the binary.
pub fn argv() -> Vec<String> {
    vec!["app-server".into()]
}

/// The app-server omits the `"jsonrpc"` header on the wire.
fn request(id: u64, method: &str, params: Value) -> String {
    json!({"id":id,"method":method,"params":params}).to_string()
}

fn response(id: &Value, result: Value) -> String {
    json!({"id":id,"result":result}).to_string()
}

/// The reply to a server request herd does not serve (incl. every `account/*`).
pub fn not_supported(id: &Value) -> String {
    json!({"id":id,"error":{"code":-32601,"message":"not supported by herd"}}).to_string()
}

/// What of a line (either direction) may be recorded: a line whose `method`
/// starts with `account/` becomes `{"method":<method>,"params":"<redacted>"}`
/// (account requests may carry tokens or account ids); anything else is kept.
pub fn redact_line(line: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };
    match v.get("method").and_then(Value::as_str) {
        Some(m) if m.starts_with("account/") => {
            json!({"method": m, "params": REDACTED}).to_string()
        }
        _ => line.to_string(),
    }
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn error_message(err: &Value) -> String {
    str_at(err, "message")
        .map(String::from)
        .unwrap_or_else(|| err.to_string())
}

/// The variant name of a `codexErrorInfo`: a string (`"usageLimitExceeded"`)
/// or an object keyed by the variant (`{"httpConnectionFailed":{…}}`).
fn error_variant(info: &Value) -> Option<&str> {
    match info {
        Value::String(s) => Some(s),
        Value::Object(m) if m.len() == 1 => m.keys().next().map(String::as_str),
        _ => None,
    }
}

/// `turn.error` of a failed turn: `codexErrorInfo` first, then the message.
pub fn classify_error(error: &Value) -> FailureKind {
    match error.get("codexErrorInfo").and_then(error_variant) {
        Some("usageLimitExceeded") => FailureKind::QuotaExhausted {
            retry_after_secs: None,
        },
        Some("unauthorized") => FailureKind::AuthExpired,
        Some("contextWindowExceeded") => FailureKind::ContextOverflow,
        _ => classify::from_message(&error_message(error)),
    }
}

/// `params.command`: a string as it is, an argv array joined by single spaces.
fn command_text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => {
            let parts: Option<Vec<&str>> = a.iter().map(Value::as_str).collect();
            parts.map(|p| p.join(" "))
        }
        _ => None,
    }
}

/// Every path a `fileChange` item touches: `changes[].path` plus any move
/// target (`kind.move_path` / `kind.movePath`).
fn change_paths(item: &Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for c in item
        .get("changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(p) = str_at(c, "path") {
            out.push(PathBuf::from(p));
        }
        if let Some(k) = c.get("kind") {
            for key in ["move_path", "movePath"] {
                if let Some(p) = str_at(k, key) {
                    out.push(PathBuf::from(p));
                }
            }
        }
    }
    out
}

/// An open server request, by key.
enum Pending {
    /// `item/commandExecution|fileChange/requestApproval`: answered with a decision.
    Approval(Value),
    /// `item/tool/requestUserInput`: the JSON-RPC id and the question ids.
    UserInput(Value, Vec<String>),
}

/// `codex app-server` as a [`Protocol`].
pub struct CodexProtocol {
    cwd: PathBuf,
    model: Option<String>,
    next_id: u64,
    init_id: Option<u64>,
    thread_req_id: Option<u64>,
    /// The `turn/start` request whose response is still due.
    turn_req_id: Option<u64>,
    /// The current turn's id, once the `turn/start` response named it.
    turn_id: Option<String>,
    thread_id: Option<String>,
    /// The first prompt, sent once the thread exists.
    first_prompt: Option<String>,
    /// The thread to continue (`thread/resume` instead of `thread/start`).
    resume_thread: Option<String>,
    /// A turn was started and has not completed.
    in_turn: bool,
    /// `text` of the last `agentMessage` completed in the current turn.
    last_text: Option<String>,
    /// `fileChange` items seen in `item/started`: item id → paths.
    file_changes: HashMap<String, Vec<PathBuf>>,
    pending: HashMap<String, Pending>,
}

impl CodexProtocol {
    pub fn new(cwd: PathBuf, model: Option<String>) -> Self {
        CodexProtocol {
            cwd,
            model,
            next_id: 1,
            init_id: None,
            thread_req_id: None,
            turn_req_id: None,
            turn_id: None,
            thread_id: None,
            first_prompt: None,
            resume_thread: None,
            in_turn: false,
            last_text: None,
            file_changes: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn turn_line(&mut self, text: &str) -> String {
        let id = self.id();
        self.turn_req_id = Some(id);
        self.turn_id = None;
        self.in_turn = true;
        self.last_text = None;
        request(
            id,
            "turn/start",
            json!({
                "threadId": self.thread_id.clone().unwrap_or_default(),
                "input": [{"type":"text","text":text}],
            }),
        )
    }

    fn ask(&mut self, id: Value, ask: Ask, pending: Pending) -> Vec<Event> {
        let key = id.to_string();
        self.pending.insert(key.clone(), pending);
        vec![Event::Ask { key, ask }]
    }

    fn on_request(&mut self, id: Value, method: &str, params: &Value) -> Vec<Event> {
        match method {
            "item/commandExecution/requestApproval" => {
                let command = command_text(params.get("command"));
                let reason = str_at(params, "reason").map(String::from);
                // A command run outside the worktree is never auto-approved:
                // the policy only matches the argv prefix.
                let outside = params.get("cwd").and_then(|c| cwd_outside(&self.cwd, c));
                let ask = match (command, outside) {
                    (Some(cmd), Some(cwd)) => Ask {
                        kind: RequestKind::Permission,
                        summary: format!("{cmd} (in {cwd})"),
                        detail: params.clone(),
                        command: None,
                        paths: vec![],
                    },
                    (Some(cmd), None) => Ask {
                        kind: RequestKind::Command,
                        summary: reason.unwrap_or_else(|| cmd.clone()),
                        detail: params.clone(),
                        command: Some(cmd),
                        paths: vec![],
                    },
                    (None, _) => Ask {
                        kind: RequestKind::Permission,
                        summary: reason.unwrap_or_else(|| "run a command".into()),
                        detail: params.clone(),
                        command: None,
                        paths: vec![],
                    },
                };
                self.ask(id.clone(), ask, Pending::Approval(id))
            }
            "item/fileChange/requestApproval" => {
                let item = str_at(params, "itemId").unwrap_or_default();
                let reason = str_at(params, "reason").map(String::from);
                // A grant of write access beyond the change itself (for the
                // rest of the session) is never auto-approved.
                let grant = ["grantRoot", "grant_root"]
                    .iter()
                    .find_map(|k| params.get(*k).filter(|g| !g.is_null()));
                if let Some(g) = grant {
                    let shown = g.as_str().map_or_else(|| g.to_string(), String::from);
                    let what = reason.unwrap_or_else(|| "apply a file change".into());
                    let ask = Ask {
                        kind: RequestKind::Permission,
                        summary: format!("{what} (grant write access to {shown})"),
                        detail: params.clone(),
                        command: None,
                        paths: vec![],
                    };
                    return self.ask(id.clone(), ask, Pending::Approval(id));
                }
                let ask = match self.file_changes.get(item) {
                    Some(paths) => Ask {
                        kind: RequestKind::FileChange,
                        summary: reason.unwrap_or_else(|| {
                            let shown: Vec<String> =
                                paths.iter().map(|p| p.display().to_string()).collect();
                            format!("edit {}", shown.join(", "))
                        }),
                        detail: params.clone(),
                        command: None,
                        paths: paths.clone(),
                    },
                    // herd does not know what this would change: never auto-approved.
                    None => Ask {
                        kind: RequestKind::Permission,
                        summary: reason
                            .unwrap_or_else(|| "apply a file change herd has not seen".into()),
                        detail: params.clone(),
                        command: None,
                        paths: vec![],
                    },
                };
                self.ask(id.clone(), ask, Pending::Approval(id))
            }
            "item/tool/requestUserInput" => {
                let questions: Vec<&Value> = params
                    .get("questions")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .collect();
                let ids = questions
                    .iter()
                    .filter_map(|q| str_at(q, "id"))
                    .map(String::from)
                    .collect();
                let text: Vec<&str> = questions
                    .iter()
                    .filter_map(|q| str_at(q, "question"))
                    .collect();
                let ask = Ask {
                    kind: RequestKind::Question,
                    summary: text.join("\n"),
                    detail: params.clone(),
                    command: None,
                    paths: vec![],
                };
                self.ask(id.clone(), ask, Pending::UserInput(id, ids))
            }
            // `account/*` (token refresh, …) and anything else herd does not
            // map: refused, so the agent never hangs and never gets a token.
            _ => vec![Event::Send(not_supported(&id))],
        }
    }

    fn on_response(&mut self, id: u64, v: &Value) -> Vec<Event> {
        let error = v.get("error");
        if Some(id) == self.init_id {
            self.init_id = None;
            if let Some(e) = error {
                return vec![Event::Fatal(format!("initialize: {}", error_message(e)))];
            }
            let tid = self.id();
            self.thread_req_id = Some(tid);
            let (method, mut params) = match &self.resume_thread {
                Some(t) => (
                    "thread/resume",
                    json!({
                        "threadId": t,
                        "approvalPolicy": APPROVAL_POLICY,
                        "sandbox": SANDBOX,
                    }),
                ),
                None => (
                    "thread/start",
                    json!({
                        "cwd": self.cwd.to_string_lossy(),
                        "approvalPolicy": APPROVAL_POLICY,
                        "sandbox": SANDBOX,
                    }),
                ),
            };
            if self.resume_thread.is_none()
                && let Some(m) = &self.model
            {
                params["model"] = json!(m);
            }
            return vec![
                Event::Send(json!({"method":"initialized","params":{}}).to_string()),
                Event::Send(request(tid, method, params)),
            ];
        }
        if Some(id) == self.thread_req_id {
            self.thread_req_id = None;
            let method = if self.resume_thread.is_some() {
                "thread/resume"
            } else {
                "thread/start"
            };
            if let Some(e) = error {
                return vec![Event::Fatal(format!("{method}: {}", error_message(e)))];
            }
            let tid = v
                .get("result")
                .and_then(|r| r.get("thread"))
                .and_then(|t| str_at(t, "id"));
            let Some(tid) = tid else {
                return vec![Event::Fatal(format!("{method}: no thread id"))];
            };
            self.thread_id = Some(tid.to_string());
            let prompt = self.first_prompt.take().unwrap_or_default();
            return vec![
                Event::Session(tid.to_string()),
                Event::Send(self.turn_line(&prompt)),
            ];
        }
        if Some(id) == self.turn_req_id {
            self.turn_req_id = None;
            // A refused `turn/start` never gets a `turn/completed`.
            if let Some(e) = error {
                self.in_turn = false;
                self.turn_id = None;
                let msg = error_message(e);
                return vec![Event::TurnEnded(TurnEnd {
                    ok: false,
                    failure: Some(classify::from_message(&msg)),
                    text: Some(msg),
                })];
            }
            self.turn_id = v
                .get("result")
                .and_then(|r| r.get("turn"))
                .and_then(|t| str_at(t, "id"))
                .map(String::from);
        }
        vec![]
    }

    fn on_notification(&mut self, method: &str, params: &Value) -> Vec<Event> {
        match method {
            "item/started" => {
                if let Some(item) = params.get("item")
                    && str_at(item, "type") == Some("fileChange")
                    && let Some(id) = str_at(item, "id")
                {
                    self.file_changes.insert(id.to_string(), change_paths(item));
                }
                vec![]
            }
            "item/completed" => {
                if let Some(item) = params.get("item")
                    && str_at(item, "type") == Some("agentMessage")
                    && let Some(t) = str_at(item, "text")
                {
                    self.last_text = Some(t.to_string());
                }
                vec![]
            }
            "turn/completed" if self.in_turn => {
                let turn = params.get("turn").unwrap_or(&Value::Null);
                // Once the current turn's id is known, another turn's end is ignored.
                if let Some(cur) = &self.turn_id
                    && str_at(turn, "id") != Some(cur.as_str())
                {
                    return vec![];
                }
                self.in_turn = false;
                self.turn_req_id = None;
                self.turn_id = None;
                let text = self.last_text.take();
                let end = match str_at(turn, "status") {
                    Some("completed") => TurnEnd {
                        ok: true,
                        text,
                        failure: None,
                    },
                    Some("failed") => {
                        let error = turn.get("error").filter(|e| !e.is_null());
                        TurnEnd {
                            ok: false,
                            failure: Some(error.map_or(FailureKind::TaskFailed, classify_error)),
                            text: error.map(error_message).or(text),
                        }
                    }
                    _ => TurnEnd {
                        ok: false,
                        text,
                        failure: Some(FailureKind::TaskFailed),
                    },
                };
                vec![Event::TurnEnded(end)]
            }
            _ => vec![],
        }
    }
}

impl Protocol for CodexProtocol {
    fn open(&mut self, prompt: &str) -> Vec<String> {
        self.first_prompt = Some(prompt.to_string());
        let id = self.id();
        self.init_id = Some(id);
        vec![request(
            id,
            "initialize",
            json!({"clientInfo":{"name":"herd","title":"herd","version":env!("CARGO_PKG_VERSION")}}),
        )]
    }

    /// `initialize`, then `thread/resume` of `session` in place of `thread/start`.
    fn resume(&mut self, session: &str, prompt: &str) -> Vec<String> {
        self.resume_thread = Some(session.to_string());
        self.open(prompt)
    }

    fn on_line(&mut self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return vec![];
        };
        if !v.is_object() {
            return vec![];
        }
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        match (v.get("method").and_then(Value::as_str), v.get("id")) {
            (Some(m), Some(id)) if !id.is_null() => self.on_request(id.clone(), m, &params),
            (Some(m), _) => self.on_notification(m, &params),
            (None, Some(id)) => match id.as_u64() {
                Some(id) => self.on_response(id, &v),
                None => vec![],
            },
            (None, None) => vec![],
        }
    }

    /// Approvals: `Allow` → `accept`, anything else → `decline`. A user-input
    /// request: an `Answer` goes to every question id; anything else answers
    /// nothing (`{"answers":{}}`).
    fn answer(&mut self, key: &str, decision: &Decision) -> Vec<String> {
        let Some(p) = self.pending.remove(key) else {
            return vec![];
        };
        match p {
            Pending::Approval(id) => {
                let d = match decision {
                    Decision::Allow => "accept",
                    Decision::Deny { .. } | Decision::Answer { .. } => "decline",
                };
                vec![response(&id, json!({"decision": d}))]
            }
            Pending::UserInput(id, qids) => {
                let mut answers = serde_json::Map::new();
                if let Decision::Answer { text } = decision {
                    for q in qids {
                        answers.insert(q, json!({"answers":[text]}));
                    }
                }
                vec![response(&id, json!({"answers": answers}))]
            }
        }
    }

    fn user_message(&mut self, text: &str) -> Vec<String> {
        vec![self.turn_line(text)]
    }

    fn redact(&self, line: &str) -> String {
        redact_line(line)
    }

    fn is_server(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<Value> {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/m3/fixtures/codex/");
        let s = std::fs::read_to_string(format!("{p}{name}")).unwrap();
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["_verified"], false, "{name}");
        assert!(
            v["_source"]
                .as_str()
                .unwrap()
                .starts_with("https://github.com/openai/codex")
        );
        v["messages"].as_array().unwrap().clone()
    }

    fn line(name: &str) -> String {
        fixture(name).remove(0).to_string()
    }

    fn parse(line: &str) -> Value {
        serde_json::from_str(line).unwrap()
    }

    fn sent(evs: Vec<Event>) -> Vec<Value> {
        evs.into_iter()
            .filter(|e| !matches!(e, Event::Session(_)))
            .map(|e| match e {
                Event::Send(l) => parse(&l),
                other => panic!("not a send: {other:?}"),
            })
            .collect()
    }

    fn proto(model: Option<&str>) -> CodexProtocol {
        CodexProtocol::new(PathBuf::from("/work/wt"), model.map(String::from))
    }

    /// Past the handshake, in thread `thr_123`, mid-turn (turn/start id 3).
    fn started() -> CodexProtocol {
        let mut p = proto(None);
        p.open("go");
        p.on_line(r#"{"id":1,"result":{"userAgent":"codex/0.0"}}"#);
        p.on_line(r#"{"id":2,"result":{"thread":{"id":"thr_123"}}}"#);
        p
    }

    fn ask_of(evs: Vec<Event>) -> (String, Ask) {
        match evs.as_slice() {
            [Event::Ask { key, ask }] => (key.clone(), ask.clone()),
            other => panic!("not one ask: {other:?}"),
        }
    }

    fn end(p: &mut CodexProtocol, line: &str) -> TurnEnd {
        match p.on_line(line).as_slice() {
            [Event::TurnEnded(t)] => t.clone(),
            other => panic!("no turn end: {other:?}"),
        }
    }

    #[test]
    fn handshake_sequence() {
        let mut p = proto(Some("gpt-5.1-codex"));
        let prompt = format!("do it{PROMPT_SUFFIX}");
        let open = p.open(&prompt);
        assert_eq!(open.len(), 1);
        assert_eq!(
            parse(&open[0]),
            json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"herd","title":"herd","version":env!("CARGO_PKG_VERSION")}}})
        );
        let next = sent(p.on_line(r#"{"id":1,"result":{"userAgent":"codex/0.0"}}"#));
        assert_eq!(
            next,
            [
                json!({"method":"initialized","params":{}}),
                json!({"id":2,"method":"thread/start","params":{"cwd":"/work/wt","approvalPolicy":"untrusted","sandbox":"workspace-write","model":"gpt-5.1-codex"}}),
            ]
        );
        let turn = sent(p.on_line(r#"{"id":2,"result":{"thread":{"id":"thr_123"}}}"#));
        assert_eq!(
            turn,
            [
                json!({"id":3,"method":"turn/start","params":{"threadId":"thr_123","input":[{"type":"text","text":prompt}]}})
            ]
        );
        assert!(
            turn[0]["params"]["input"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("\n\nIf you need information you do not have, end your turn with one question to the user instead of guessing.")
        );
        // The turn/start response itself ends nothing.
        assert!(
            p.on_line(r#"{"id":3,"result":{"turn":{"id":"turn_456","status":"inProgress"}}}"#)
                .is_empty()
        );
        assert_eq!(argv(), ["app-server"]);
        assert!(p.is_server());

        // No model: no `model` key.
        let mut p = proto(None);
        p.open("x");
        let next = sent(p.on_line(r#"{"id":1,"result":{}}"#));
        assert!(next[1]["params"].get("model").is_none(), "{next:?}");
    }

    #[test]
    fn handshake_errors_are_fatal() {
        let mut p = proto(None);
        p.open("x");
        let evs = p.on_line(r#"{"id":1,"error":{"code":-32000,"message":"not logged in"}}"#);
        assert_eq!(evs, [Event::Fatal("initialize: not logged in".into())]);
        let mut p = proto(None);
        p.open("x");
        p.on_line(r#"{"id":1,"result":{}}"#);
        assert_eq!(
            p.on_line(r#"{"id":2,"result":{}}"#),
            [Event::Fatal("thread/start: no thread id".into())]
        );
        let mut p = proto(None);
        p.open("x");
        p.on_line(r#"{"id":1,"result":{}}"#);
        assert_eq!(
            p.on_line(r#"{"id":2,"error":{"code":-32600,"message":"bad cwd"}}"#),
            [Event::Fatal("thread/start: bad cwd".into())]
        );
        // A refused turn/start ends the turn, classified.
        let mut p = started();
        let t = end(
            &mut p,
            r#"{"id":3,"error":{"code":-32000,"message":"HTTP 429"}}"#,
        );
        assert!(!t.ok);
        assert_eq!(
            t.failure,
            Some(FailureKind::QuotaExhausted {
                retry_after_secs: None
            })
        );
    }

    #[test]
    fn never_bypass() {
        let mut p = proto(Some("m"));
        let mut lines = p.open("p");
        lines.extend(
            sent(p.on_line(r#"{"id":1,"result":{}}"#))
                .iter()
                .map(Value::to_string),
        );
        lines.extend(
            sent(p.on_line(r#"{"id":2,"result":{"thread":{"id":"t"}}}"#))
                .iter()
                .map(Value::to_string),
        );
        let (key, _) = ask_of(p.on_line(&line("command_approval.json")));
        lines.extend(p.answer(&key, &Decision::Allow));
        lines.extend(p.user_message("more"));
        assert!(lines.len() >= 5, "{lines:?}");
        for l in &lines {
            assert!(!l.contains("\"never\""), "{l}");
            assert!(!l.contains("danger-full-access"), "{l}");
            assert!(!l.contains("yolo") && !l.contains("bypass"), "{l}");
            let v = parse(l);
            if let Some(ap) = v["params"].get("approvalPolicy") {
                assert_eq!(ap, "untrusted");
                assert_eq!(v["params"]["sandbox"], "workspace-write");
            }
        }
    }

    /// The command fixture without its `cwd` (the thread's cwd applies).
    fn cmd_no_cwd() -> Value {
        let mut v = fixture("command_approval.json").remove(0);
        v["params"].as_object_mut().unwrap().remove("cwd");
        v
    }

    /// A protocol past the handshake whose worktree is `dir`.
    fn started_in(dir: &std::path::Path) -> CodexProtocol {
        let mut p = CodexProtocol::new(dir.to_path_buf(), None);
        p.open("go");
        p.on_line(r#"{"id":1,"result":{}}"#);
        p.on_line(r#"{"id":2,"result":{"thread":{"id":"thr_123"}}}"#);
        p
    }

    fn cmd_in(cwd: &str) -> String {
        let mut v = fixture("command_approval.json").remove(0);
        v["params"]["cwd"] = json!(cwd);
        v["params"]["command"] = json!("cargo build");
        v.to_string()
    }

    fn cargo_policy(worktree: &std::path::Path) -> herd_approvals::Policy {
        herd_approvals::Policy {
            worktree: worktree.to_path_buf(),
            auto_approve: vec!["cargo build".into()],
        }
    }

    #[test]
    fn command_outside_worktree_asks() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        let wt = repo.join(".herd/worktrees/task-1-cx");
        std::fs::create_dir_all(&wt).unwrap();
        std::os::unix::fs::symlink("/etc", wt.join("etc-link")).unwrap();
        let policy = cargo_policy(&wt);
        let outside = [
            repo.to_str().unwrap().to_string(),
            "/etc".into(),
            "..".into(),
            "../../..".into(),
            "etc-link".into(),
            wt.join("sub/../..").to_str().unwrap().to_string(),
        ];
        for cwd in outside {
            let mut p = started_in(&wt);
            let (key, ask) = ask_of(p.on_line(&cmd_in(&cwd)));
            assert_eq!(ask.kind, RequestKind::Permission, "{cwd}");
            assert!(ask.command.is_none(), "{cwd}");
            assert_eq!(ask.summary, format!("cargo build (in {cwd})"));
            assert_eq!(ask.detail["cwd"], cwd.as_str());
            assert!(!policy.auto_allows(&ask), "{cwd}");
            assert_eq!(
                sent_one(p.answer(&key, &Decision::Allow)),
                json!({"id":0,"result":{"decision":"accept"}})
            );
        }
        // A worktree that does not exist: nothing is inside it.
        let mut p = started_in(&repo.join("missing"));
        let (_, ask) = ask_of(p.on_line(&cmd_in(repo.join("missing").to_str().unwrap())));
        assert_eq!(ask.kind, RequestKind::Permission);
    }

    #[test]
    fn non_string_cwd_is_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().canonicalize().unwrap();
        let policy = cargo_policy(&wt);
        for cwd in [json!(1), json!(["."]), json!({"path": "."}), json!(false)] {
            let mut v = fixture("command_approval.json").remove(0);
            v["params"]["cwd"] = cwd.clone();
            v["params"]["command"] = json!("cargo build");
            let (_, ask) = ask_of(started_in(&wt).on_line(&v.to_string()));
            assert_eq!(ask.kind, RequestKind::Permission, "{cwd}");
            assert!(ask.command.is_none(), "{cwd}");
            assert_eq!(ask.summary, format!("cargo build (in {cwd})"));
            assert!(!policy.auto_allows(&ask), "{cwd}");
        }
        // `null` is no cwd: the thread's (the worktree) applies.
        let mut v = fixture("command_approval.json").remove(0);
        v["params"]["cwd"] = json!(null);
        v["params"]["command"] = json!("cargo build");
        let (_, ask) = ask_of(started_in(&wt).on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Command);
    }

    #[test]
    fn command_inside_worktree_is_command() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().canonicalize().unwrap().join("wt");
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        let policy = cargo_policy(&wt);
        for cwd in [
            wt.to_str().unwrap().to_string(),
            wt.join("sub").to_str().unwrap().to_string(),
            "sub".into(),
            ".".into(),
            wt.join("new-dir").to_str().unwrap().to_string(),
        ] {
            let mut p = started_in(&wt);
            let (_, ask) = ask_of(p.on_line(&cmd_in(&cwd)));
            assert_eq!(ask.kind, RequestKind::Command, "{cwd}");
            assert_eq!(ask.command.as_deref(), Some("cargo build"));
            assert!(policy.auto_allows(&ask), "{cwd}");
        }
        // No cwd: the thread's cwd (the worktree) applies.
        let mut p = started_in(&wt);
        let (_, ask) = ask_of(p.on_line(&cmd_no_cwd().to_string()));
        assert_eq!(ask.kind, RequestKind::Command);
    }

    #[test]
    fn turn_completed_matches_current_turn_id() {
        let done = |id: &str| {
            json!({"method":"turn/completed","params":{"threadId":"thr_123",
                "turn":{"id":id,"items":[],"status":"completed","error":null}}})
            .to_string()
        };
        let mut p = started();
        p.on_line(r#"{"id":3,"result":{"turn":{"id":"turn_456","status":"inProgress"}}}"#);
        assert!(p.on_line(&done("turn_old")).is_empty());
        assert!(end(&mut p, &done("turn_456")).ok);
        // The next turn: its own id once known; the old id no longer ends it.
        p.user_message("more");
        p.on_line(r#"{"id":4,"result":{"turn":{"id":"turn_789","status":"inProgress"}}}"#);
        assert!(p.on_line(&done("turn_456")).is_empty());
        assert!(end(&mut p, &done("turn_789")).ok);
        // Id not known yet (no turn/start response): any completion ends the turn.
        let mut p = started();
        assert!(end(&mut p, &done("whatever")).ok);
    }

    #[test]
    fn command_approval_maps() {
        let mut p = started();
        let (key, ask) = ask_of(p.on_line(&cmd_no_cwd().to_string()));
        assert_eq!(key, "0");
        assert_eq!(ask.kind, RequestKind::Command);
        assert_eq!(ask.command.as_deref(), Some("echo herd-probe > probe.txt"));
        assert_eq!(ask.summary, "Write the probe file");
        assert_eq!(ask.detail["itemId"], "call_cmd1");
        assert_eq!(
            sent_one(p.answer(&key, &Decision::Allow)),
            json!({"id":0,"result":{"decision":"accept"}})
        );
        // Answered once only.
        assert!(p.answer(&key, &Decision::Allow).is_empty());
        // Deny → decline.
        let (key, _) = ask_of(p.on_line(&cmd_no_cwd().to_string()));
        let deny = Decision::Deny {
            message: "no".into(),
        };
        assert_eq!(
            sent_one(p.answer(&key, &deny)),
            json!({"id":0,"result":{"decision":"decline"}})
        );
        // argv array, no reason: joined by single spaces, summary = command.
        let mut v = cmd_no_cwd();
        v["params"]["command"] = json!(["cargo", "test", "-p", "x"]);
        v["params"].as_object_mut().unwrap().remove("reason");
        let (_, ask) = ask_of(p.on_line(&v.to_string()));
        assert_eq!(ask.command.as_deref(), Some("cargo test -p x"));
        assert_eq!(ask.summary, "cargo test -p x");
        // No command at all: a permission, never auto-approved by the policy.
        v["params"].as_object_mut().unwrap().remove("command");
        let (_, ask) = ask_of(p.on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Permission);
        assert!(ask.command.is_none());
    }

    fn sent_one(lines: Vec<String>) -> Value {
        assert_eq!(lines.len(), 1, "{lines:?}");
        parse(&lines[0])
    }

    #[test]
    fn file_change_uses_started_paths() {
        let mut p = started();
        assert!(p.on_line(&line("file_change_started.json")).is_empty());
        let (key, ask) = ask_of(p.on_line(&line("file_change_approval.json")));
        assert_eq!(key, "1");
        assert_eq!(ask.kind, RequestKind::FileChange);
        assert_eq!(
            ask.paths,
            [
                PathBuf::from("/work/wt/src/lib.rs"),
                PathBuf::from("notes.md")
            ]
        );
        assert_eq!(ask.summary, "Apply the edit");
        assert_eq!(
            sent_one(p.answer(&key, &Decision::Allow)),
            json!({"id":1,"result":{"decision":"accept"}})
        );
        // A move target is a path too.
        let mut v = fixture("file_change_started.json").remove(0);
        v["params"]["item"]["changes"][0]["kind"]["move_path"] = json!("/etc/passwd");
        p.on_line(&v.to_string());
        let (_, ask) = ask_of(p.on_line(&line("file_change_approval.json")));
        assert!(
            ask.paths.contains(&PathBuf::from("/etc/passwd")),
            "{:?}",
            ask.paths
        );
        // Other item types are not remembered.
        let mut p = started();
        let mut v = fixture("file_change_started.json").remove(0);
        v["params"]["item"]["type"] = json!("commandExecution");
        p.on_line(&v.to_string());
        let (_, ask) = ask_of(p.on_line(&line("file_change_approval.json")));
        assert_eq!(ask.kind, RequestKind::Permission);
    }

    #[test]
    fn file_change_with_grant_root_asks_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().canonicalize().unwrap();
        let policy = herd_approvals::Policy {
            worktree: wt.clone(),
            auto_approve: vec!["".into(), "echo".into()],
        };
        let mut started_item = fixture("file_change_started.json").remove(0);
        started_item["params"]["item"]["changes"] =
            json!([{"path": wt.join("a.txt"), "kind": {"type": "add"}, "diff": "+a\n"}]);
        // Without grantRoot the edit inside the worktree is auto-approved.
        let mut p = started_in(&wt);
        p.on_line(&started_item.to_string());
        let (_, ask) = ask_of(p.on_line(&line("file_change_approval.json")));
        assert_eq!(ask.kind, RequestKind::FileChange);
        assert!(policy.auto_allows(&ask));
        for key in ["grantRoot", "grant_root"] {
            for root in [json!(wt.to_str().unwrap()), json!("/"), json!(1), json!({})] {
                let mut p = started_in(&wt);
                p.on_line(&started_item.to_string());
                let mut v = fixture("file_change_approval.json").remove(0);
                v["params"][key] = root.clone();
                let (k, ask) = ask_of(p.on_line(&v.to_string()));
                assert_eq!(ask.kind, RequestKind::Permission, "{key}={root}");
                assert!(ask.command.is_none() && ask.paths.is_empty());
                assert!(ask.summary.starts_with("Apply the edit"), "{}", ask.summary);
                assert!(!policy.auto_allows(&ask), "{key}={root}");
                assert_eq!(
                    sent_one(p.answer(&k, &Decision::Allow)),
                    json!({"id":1,"result":{"decision":"accept"}})
                );
            }
            // A null grantRoot is no grant.
            let mut p = started_in(&wt);
            p.on_line(&started_item.to_string());
            let mut v = fixture("file_change_approval.json").remove(0);
            v["params"][key] = json!(null);
            let (_, ask) = ask_of(p.on_line(&v.to_string()));
            assert_eq!(ask.kind, RequestKind::FileChange, "{key}=null");
        }
    }

    #[test]
    fn unknown_file_change_asks_permission() {
        let mut p = started();
        let (key, ask) = ask_of(p.on_line(&line("file_change_approval.json")));
        assert_eq!(ask.kind, RequestKind::Permission);
        assert!(ask.paths.is_empty());
        assert_eq!(ask.summary, "Apply the edit");
        assert_eq!(ask.detail["itemId"], "call_fc1");
        // Not auto-approved even with every command prefix allowed.
        let policy = herd_approvals::Policy {
            worktree: PathBuf::from("/work/wt"),
            auto_approve: vec!["".into(), "echo".into()],
        };
        assert!(!policy.auto_allows(&ask));
        let deny = Decision::Deny {
            message: "no".into(),
        };
        assert_eq!(
            sent_one(p.answer(&key, &deny)),
            json!({"id":1,"result":{"decision":"decline"}})
        );
        // Seen for another item id: still unknown.
        let mut p = started();
        p.on_line(&line("file_change_started.json"));
        let mut v = fixture("file_change_approval.json").remove(0);
        v["params"]["itemId"] = json!("call_other");
        let (_, ask) = ask_of(p.on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Permission);
    }

    #[test]
    fn user_input_question() {
        let mut p = started();
        let (key, ask) = ask_of(p.on_line(&line("request_user_input.json")));
        assert_eq!(key, "2");
        assert_eq!(ask.kind, RequestKind::Question);
        assert_eq!(
            ask.summary,
            "Which separator should I use?\nWhich encoding?"
        );
        let out = sent_one(p.answer(
            &key,
            &Decision::Answer {
                text: "use ;".into(),
            },
        ));
        assert_eq!(
            out,
            json!({"id":2,"result":{"answers":{"sep":{"answers":["use ;"]},"enc":{"answers":["use ;"]}}}})
        );
        // Deny: empty answers.
        let (key, _) = ask_of(p.on_line(&line("request_user_input.json")));
        let deny = Decision::Deny {
            message: "no".into(),
        };
        assert_eq!(
            sent_one(p.answer(&key, &deny)),
            json!({"id":2,"result":{"answers":{}}})
        );
    }

    #[test]
    fn auth_refresh_errors_and_redacts() {
        let mut p = started();
        let raw = line("auth_refresh.json");
        assert!(raw.contains("acct_SECRET_ACCOUNT_ID"));
        let out = p.on_line(&raw);
        assert_eq!(
            sent(out),
            [json!({"id":3,"error":{"code":-32601,"message":"not supported by herd"}})]
        );
        assert!(p.pending.is_empty());
        let shown = p.redact(&raw);
        assert_eq!(
            parse(&shown),
            json!({"method":"account/chatgptAuthTokens/refresh","params":"<redacted>"})
        );
        assert!(!shown.contains("SECRET"));
        // Any account/* line, request or notification.
        let n = r#"{"method":"account/updated","params":{"authMode":"chatgpt","email":"a@b"}}"#;
        assert_eq!(
            parse(&redact_line(n)),
            json!({"method":"account/updated","params":"<redacted>"})
        );
        assert!(p.on_line(n).is_empty());
        // Other lines are kept as they are.
        let cmd = line("command_approval.json");
        assert_eq!(redact_line(&cmd), cmd);
        assert_eq!(redact_line("not json"), "not json");
    }

    #[test]
    fn unknown_requests_get_not_supported() {
        let mut p = started();
        for m in [
            "mcpServer/elicitation/request",
            "item/permissions/requestApproval",
            "item/tool/call",
            "attestation/generate",
            "applyPatchApproval",
            "execCommandApproval",
            "whatever",
        ] {
            let l = json!({"id":7,"method":m,"params":{"x":1}}).to_string();
            assert_eq!(
                sent(p.on_line(&l)),
                [json!({"id":7,"error":{"code":-32601,"message":"not supported by herd"}})],
                "{m}"
            );
        }
        assert!(p.pending.is_empty());
        assert!(p.on_line("not json").is_empty());
        assert!(p.on_line("[1]").is_empty());
        assert!(p.on_line(r#"{"id":99,"result":{}}"#).is_empty());
    }

    #[test]
    fn usage_limit_is_quota() {
        let mut p = started();
        let t = end(&mut p, &line("turn_completed_usage_limit.json"));
        assert!(!t.ok);
        assert_eq!(
            t.failure,
            Some(FailureKind::QuotaExhausted {
                retry_after_secs: None
            })
        );
        assert_eq!(
            t.text.as_deref(),
            Some("You've hit your usage limit. Try again later.")
        );
        let failed = |info: Value, msg: &str| {
            let mut v = fixture("turn_completed_usage_limit.json").remove(0);
            v["params"]["turn"]["error"]["codexErrorInfo"] = info;
            v["params"]["turn"]["error"]["message"] = json!(msg);
            end(&mut started(), &v.to_string()).failure.unwrap()
        };
        // Object form keyed by the variant.
        assert_eq!(
            failed(json!({"usageLimitExceeded":{}}), "x"),
            FailureKind::QuotaExhausted {
                retry_after_secs: None
            }
        );
        assert_eq!(failed(json!("unauthorized"), "x"), FailureKind::AuthExpired);
        assert_eq!(
            failed(json!("contextWindowExceeded"), "x"),
            FailureKind::ContextOverflow
        );
        // Case-sensitive variant names; otherwise the message decides.
        assert_eq!(
            failed(json!("UsageLimitExceeded"), "boom"),
            FailureKind::TaskFailed
        );
        assert_eq!(
            failed(
                json!({"httpConnectionFailed":{"httpStatusCode":401}}),
                "HTTP 401"
            ),
            FailureKind::AuthExpired
        );
        assert_eq!(
            failed(json!("other"), "rate limit hit"),
            FailureKind::QuotaExhausted {
                retry_after_secs: None
            }
        );
        assert_eq!(failed(Value::Null, "boom"), FailureKind::TaskFailed);
        // Interrupted, or no error object: TaskFailed.
        let mut v = fixture("turn_completed_usage_limit.json").remove(0);
        v["params"]["turn"]["status"] = json!("interrupted");
        let t = end(&mut started(), &v.to_string());
        assert_eq!(t.failure, Some(FailureKind::TaskFailed));
        v["params"]["turn"]["status"] = json!("failed");
        v["params"]["turn"]["error"] = Value::Null;
        let t = end(&mut started(), &v.to_string());
        assert_eq!(t.failure, Some(FailureKind::TaskFailed));
    }

    #[test]
    fn last_agent_message_is_text() {
        let mut p = started();
        let msgs = fixture("turn_completed_ok.json");
        let (last, rest) = msgs.split_last().unwrap();
        for m in rest {
            assert!(p.on_line(&m.to_string()).is_empty());
        }
        let t = end(&mut p, &last.to_string());
        assert_eq!(
            t,
            TurnEnd {
                ok: true,
                text: Some("Done: probe.txt written.".into()),
                failure: None
            }
        );
        // No agent message in a turn: no text. A stray turn/completed is ignored.
        let mut p = started();
        let t = end(&mut p, &last.to_string());
        assert_eq!(t.text, None);
        assert!(p.on_line(&last.to_string()).is_empty());
    }

    #[test]
    fn user_message_starts_new_turn() {
        let mut p = started();
        let msgs = fixture("turn_completed_ok.json");
        for m in &msgs[..msgs.len() - 1] {
            p.on_line(&m.to_string());
        }
        end(&mut p, &msgs[msgs.len() - 1].to_string());
        let next = p.user_message("use ;");
        assert_eq!(
            sent_one(next),
            json!({"id":4,"method":"turn/start","params":{"threadId":"thr_123","input":[{"type":"text","text":"use ;"}]}})
        );
        // The new turn has fresh text.
        let t = end(&mut p, &msgs[msgs.len() - 1].to_string());
        assert_eq!(t.text, None);
        assert!(t.ok);
    }

    #[test]
    fn thread_start_reports_session() {
        let mut p = proto(None);
        p.open("x");
        p.on_line(r#"{"id":1,"result":{}}"#);
        let evs = p.on_line(r#"{"id":2,"result":{"thread":{"id":"thr_7"}}}"#);
        assert_eq!(evs[0], Event::Session("thr_7".into()));
        assert!(matches!(evs[1], Event::Send(_)));
    }

    #[test]
    fn resume_sends_thread_resume() {
        let mut p = proto(Some("m"));
        let open = p.resume("thr_9", "again");
        assert_eq!(open.len(), 1);
        assert_eq!(parse(&open[0])["method"], "initialize");
        let next = sent(p.on_line(r#"{"id":1,"result":{}}"#));
        assert_eq!(
            next,
            [
                json!({"method":"initialized","params":{}}),
                json!({"id":2,"method":"thread/resume","params":{"threadId":"thr_9","approvalPolicy":"untrusted","sandbox":"workspace-write"}}),
            ]
        );
        let evs = p.on_line(r#"{"id":2,"result":{"thread":{"id":"thr_9"}}}"#);
        assert_eq!(evs[0], Event::Session("thr_9".into()));
        let Event::Send(l) = &evs[1] else {
            panic!("no turn/start: {evs:?}")
        };
        assert_eq!(
            parse(l),
            json!({"id":3,"method":"turn/start","params":{"threadId":"thr_9","input":[{"type":"text","text":"again"}]}})
        );
    }

    #[test]
    fn thread_resume_error_is_fatal() {
        let mut p = proto(None);
        p.resume("thr_9", "x");
        p.on_line(r#"{"id":1,"result":{}}"#);
        assert_eq!(
            p.on_line(r#"{"id":2,"error":{"code":-32600,"message":"no such thread"}}"#),
            [Event::Fatal("thread/resume: no such thread".into())]
        );
    }
}
