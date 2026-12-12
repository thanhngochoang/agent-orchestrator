//! Antigravity `agy acp`: the Agent Client Protocol (JSON-RPC 2.0 over stdio)
//! as a [`Protocol`] (pure protocol layer, no process spawning).
//!
//! Flow: `initialize` → (its result) `session/new {cwd, mcpServers: [herd]}` →
//! (its result) `session/prompt`. The turn ends when `session/prompt` returns.
//! `session/request_permission` becomes an [`Ask`], except a call to this
//! run's own `ask_user` tool, which is allowed at once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use herd_core::request::{Ask, Decision, RequestKind};
use herd_core::state::FailureKind;
use serde_json::{Value, json};

use crate::classify;
use crate::session::{Event, Protocol, TurnEnd};
use crate::worktree::cwd_outside;

pub const PROMPT_SUFFIX: &str =
    "\n\nIf you need information you do not have, call the ask_user tool instead of guessing.";

/// The only tool of herd's MCP server.
pub const ASK_TOOL: &str = "ask_user";

/// Env var carrying the run's MCP token to `herd __mcp`.
pub const TOKEN_ENV: &str = "HERD_MCP_TOKEN";

const REDACTED: &str = "<redacted>";

/// Arguments after the binary. With a profile `home`, agy's app data and
/// gemini config live under it (`<home>/app-data`, `<home>/gemini`); without
/// one agy uses the OS user's own config.
pub fn argv(home: Option<&Path>) -> Vec<String> {
    let mut a = vec!["acp".to_string()];
    if let Some(h) = home {
        a.extend(isolation_args(h));
    }
    a
}

/// `--app-data-dir <home>/app-data --gemini-dir <home>/gemini`.
pub fn isolation_args(home: &Path) -> [String; 4] {
    [
        "--app-data-dir".into(),
        home.join("app-data").to_string_lossy().into_owned(),
        "--gemini-dir".into(),
        home.join("gemini").to_string_lossy().into_owned(),
    ]
}

/// herd's MCP server entry for `session/new`.
pub fn mcp_server(name: &str, herd: &Path, run: &str, repo: &Path, token: &str) -> Value {
    json!({
        "name": name,
        "command": herd.to_string_lossy(),
        "args": ["__mcp", "--run", run, "--repo", repo.to_string_lossy()],
        "env": [{"name": TOKEN_ENV, "value": token}],
    })
}

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()
}

fn response(id: &Value, result: Value) -> String {
    json!({"jsonrpc":"2.0","id":id,"result":result}).to_string()
}

/// The reply to an agent request herd does not serve (`fs/*`, `terminal/*`, …).
pub fn not_supported(id: &Value) -> String {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"not supported by herd"}})
        .to_string()
}

fn error_message(err: &Value) -> String {
    err.get("message")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| err.to_string())
}

/// `{"outcome":{"outcome":"selected","optionId":…}}` for the first option of
/// `kind`, else `{"outcome":{"outcome":"cancelled"}}`.
pub fn permission_outcome(options: &[Value], kind: &str) -> Value {
    let id = options
        .iter()
        .find(|o| o.get("kind").and_then(Value::as_str) == Some(kind))
        .and_then(|o| o.get("optionId"))
        .cloned();
    match id {
        Some(id) => json!({"outcome":{"outcome":"selected","optionId":id}}),
        None => json!({"outcome":{"outcome":"cancelled"}}),
    }
}

/// What herd does with one `session/request_permission`.
#[derive(Debug, Clone, PartialEq)]
pub enum Mapped {
    /// A call to this run's own `ask_user`: allowed without a request.
    OwnAskUser,
    Ask(Ask),
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Maps a `toolCall` to an ask:
/// - an MCP call (`name == "call_mcp_tool"`, or `args`/`rawInput` naming a
///   `ServerName`/`ToolName`) is [`Mapped::OwnAskUser`] only when every source
///   that names them says `ServerName == own_server` and `ToolName == "ask_user"`;
///   any other MCP call is a `Permission` (never auto-approved by the policy);
/// - `name == "run_command"` (checked before `kind`) with a `CommandLine` →
///   `Command`, unless `args`/`rawInput` has a `cwd` key (any case) that is
///   not a string inside `worktree` ([`cwd_outside`]): then `Permission` with
///   no command and summary `<command> (in <cwd>)`;
/// - `kind == "edit"` → `FileChange` with `locations[].path` (plus
///   `rawInput.Path` when present, so the policy sees the real target);
/// - anything else → `Permission`.
///
/// `summary` is the tool call's `title` (the command line for `Command`, which
/// is what the policy and the user approve); `detail` is its `rawInput`.
pub fn map_tool_call(tc: &Value, own_server: &str, worktree: &Path) -> Mapped {
    let name = str_at(tc, "name").unwrap_or_default();
    let sources: Vec<&Value> = ["args", "rawInput"]
        .iter()
        .filter_map(|k| tc.get(*k))
        .filter(|v| v.is_object())
        .collect();
    let names_target = |v: &Value| v.get("ServerName").is_some() || v.get("ToolName").is_some();
    let raw = tc.get("rawInput").cloned().unwrap_or(Value::Null);
    let title = str_at(tc, "title")
        .map(String::from)
        .unwrap_or_else(|| name.to_string());
    let mut ask = Ask {
        kind: RequestKind::Permission,
        summary: title,
        detail: raw.clone(),
        command: None,
        paths: Vec::new(),
    };
    let is_mcp = name == "call_mcp_tool" || sources.iter().any(|v| names_target(v));
    if is_mcp {
        let named: Vec<&Value> = sources
            .iter()
            .copied()
            .filter(|v| names_target(v))
            .collect();
        let own = !own_server.is_empty()
            && !named.is_empty()
            && named.iter().all(|v| {
                str_at(v, "ServerName") == Some(own_server)
                    && str_at(v, "ToolName") == Some(ASK_TOOL)
            });
        return if own {
            Mapped::OwnAskUser
        } else {
            Mapped::Ask(ask)
        };
    }
    if name == "run_command" {
        let cmd = tc
            .get("args")
            .and_then(|a| str_at(a, "CommandLine"))
            .or_else(|| str_at(&raw, "CommandLine"));
        // A command run outside the worktree is never auto-approved: the
        // policy only matches the argv prefix.
        let outside = sources
            .iter()
            .filter_map(|v| v.as_object())
            .flat_map(|o| o.iter())
            .filter(|(k, _)| k.eq_ignore_ascii_case("cwd"))
            .find_map(|(_, c)| cwd_outside(worktree, c));
        match (cmd, outside) {
            (Some(cmd), Some(cwd)) => ask.summary = format!("{cmd} (in {cwd})"),
            (Some(cmd), None) => {
                ask.kind = RequestKind::Command;
                ask.summary = cmd.to_string();
                ask.command = Some(cmd.to_string());
            }
            (None, _) => {}
        }
        return Mapped::Ask(ask);
    }
    if str_at(tc, "kind") == Some("edit") {
        ask.kind = RequestKind::FileChange;
        let mut paths: Vec<PathBuf> = tc
            .get("locations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|l| str_at(l, "path"))
            .map(PathBuf::from)
            .collect();
        if let Some(p) = str_at(&raw, "Path").map(PathBuf::from)
            && !paths.contains(&p)
        {
            paths.push(p);
        }
        ask.paths = paths;
        return Mapped::Ask(ask);
    }
    Mapped::Ask(ask)
}

/// `agy acp` as a [`Protocol`].
pub struct AcpProtocol {
    cwd: PathBuf,
    mcp_server: Value,
    own_server: String,
    /// Values never written to the transcript (the MCP token).
    secrets: Vec<String>,
    next_id: u64,
    init_id: Option<u64>,
    new_id: Option<u64>,
    /// The session to reopen with `session/load` (resume).
    resume_session: Option<String>,
    /// The `session/load` request whose result is still due; `session/update`
    /// notifications before it replay history and are ignored.
    load_id: Option<u64>,
    /// The `session/prompt` of the current turn.
    prompt_id: Option<u64>,
    session_id: Option<String>,
    /// The first prompt, sent once the session exists.
    first_prompt: Option<String>,
    /// `agent_message_chunk` texts of the current turn.
    text: String,
    /// Open permission requests: key → (JSON-RPC id, options).
    pending: HashMap<String, (Value, Vec<Value>)>,
}

impl AcpProtocol {
    /// `mcp_server` is herd's server entry ([`mcp_server`]); `own_server` its
    /// name (`herd-<nonce>`). `Value::Null` and `""` mean no herd server:
    /// `mcpServers` is empty and no MCP call is ever auto-allowed.
    pub fn new(cwd: PathBuf, mcp_server: Value, own_server: String) -> Self {
        let secrets = mcp_server
            .get("env")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|e| str_at(e, "name") == Some(TOKEN_ENV))
            .filter_map(|e| str_at(e, "value"))
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        AcpProtocol {
            cwd,
            mcp_server,
            own_server,
            secrets,
            next_id: 1,
            init_id: None,
            new_id: None,
            resume_session: None,
            load_id: None,
            prompt_id: None,
            session_id: None,
            first_prompt: None,
            text: String::new(),
            pending: HashMap::new(),
        }
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn prompt_line(&mut self, text: &str) -> String {
        let id = self.id();
        self.prompt_id = Some(id);
        self.text.clear();
        request(
            id,
            "session/prompt",
            json!({
                "sessionId": self.session_id.clone().unwrap_or_default(),
                "prompt": [{"type":"text","text":text}],
            }),
        )
    }

    fn on_request(&mut self, id: Value, method: &str, params: &Value) -> Vec<Event> {
        if method != "session/request_permission" {
            return vec![Event::Send(not_supported(&id))];
        }
        let tc = params.get("toolCall").unwrap_or(&Value::Null);
        let options: Vec<Value> = params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        match map_tool_call(tc, &self.own_server, &self.cwd) {
            Mapped::OwnAskUser => vec![Event::Send(response(
                &id,
                permission_outcome(&options, "allow_once"),
            ))],
            Mapped::Ask(ask) => {
                let key = id.to_string();
                self.pending.insert(key.clone(), (id, options));
                vec![Event::Ask { key, ask }]
            }
        }
    }

    fn on_response(&mut self, id: u64, v: &Value) -> Vec<Event> {
        let error = v.get("error");
        if Some(id) == self.init_id {
            self.init_id = None;
            if let Some(e) = error {
                return vec![Event::Fatal(format!("initialize: {}", error_message(e)))];
            }
            // A null server entry means no herd MCP server (the probe).
            let servers = if self.mcp_server.is_null() {
                json!([])
            } else {
                json!([self.mcp_server])
            };
            let nid = self.id();
            if let Some(session) = self.resume_session.clone() {
                let can_load = v
                    .get("result")
                    .and_then(|r| r.get("agentCapabilities"))
                    .and_then(|c| c.get("loadSession"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if !can_load {
                    return vec![Event::Fatal("agent does not support session/load".into())];
                }
                self.load_id = Some(nid);
                let params = json!({"sessionId": session, "cwd": self.cwd.to_string_lossy(), "mcpServers": servers});
                return vec![Event::Send(request(nid, "session/load", params))];
            }
            self.new_id = Some(nid);
            let params = json!({"cwd": self.cwd.to_string_lossy(), "mcpServers": servers});
            return vec![Event::Send(request(nid, "session/new", params))];
        }
        if Some(id) == self.load_id {
            self.load_id = None;
            if let Some(e) = error {
                return vec![Event::Fatal(format!("session/load: {}", error_message(e)))];
            }
            let sid = self.resume_session.clone().unwrap_or_default();
            self.session_id = Some(sid.clone());
            self.text.clear();
            let prompt = self.first_prompt.take().unwrap_or_default();
            return vec![Event::Session(sid), Event::Send(self.prompt_line(&prompt))];
        }
        if Some(id) == self.new_id {
            self.new_id = None;
            if let Some(e) = error {
                return vec![Event::Fatal(format!("session/new: {}", error_message(e)))];
            }
            let Some(sid) = v.get("result").and_then(|r| str_at(r, "sessionId")) else {
                return vec![Event::Fatal("session/new: no sessionId".into())];
            };
            self.session_id = Some(sid.to_string());
            let prompt = self.first_prompt.take().unwrap_or_default();
            return vec![
                Event::Session(sid.to_string()),
                Event::Send(self.prompt_line(&prompt)),
            ];
        }
        if Some(id) == self.prompt_id {
            self.prompt_id = None;
            let chunks = std::mem::take(&mut self.text);
            let chunks = (!chunks.is_empty()).then_some(chunks);
            if let Some(e) = error {
                let msg = error_message(e);
                return vec![Event::TurnEnded(TurnEnd {
                    ok: false,
                    failure: Some(classify::from_message(&msg)),
                    text: Some(msg),
                })];
            }
            let stop = v.get("result").and_then(|r| str_at(r, "stopReason"));
            let ok = stop == Some("end_turn");
            return vec![Event::TurnEnded(TurnEnd {
                ok,
                text: chunks,
                failure: (!ok).then_some(FailureKind::TaskFailed),
            })];
        }
        vec![]
    }

    fn on_notification(&mut self, method: &str, params: &Value) {
        // While `session/load` is open the agent replays the old history.
        if method != "session/update" || self.load_id.is_some() {
            return;
        }
        let Some(u) = params.get("update") else {
            return;
        };
        if str_at(u, "sessionUpdate") != Some("agent_message_chunk") {
            return;
        }
        let Some(c) = u.get("content") else { return };
        if str_at(c, "type") == Some("text")
            && let Some(t) = str_at(c, "text")
        {
            self.text.push_str(t);
        }
    }
}

impl Protocol for AcpProtocol {
    fn open(&mut self, prompt: &str) -> Vec<String> {
        self.first_prompt = Some(prompt.to_string());
        let id = self.id();
        self.init_id = Some(id);
        vec![request(
            id,
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}),
        )]
    }

    /// `initialize`, then `session/load` of `session` in place of `session/new`.
    fn resume(&mut self, session: &str, prompt: &str) -> Vec<String> {
        self.resume_session = Some(session.to_string());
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
            (Some(m), _) => {
                self.on_notification(m, &params);
                vec![]
            }
            (None, Some(id)) => match id.as_u64() {
                Some(id) => self.on_response(id, &v),
                None => vec![],
            },
            (None, None) => vec![],
        }
    }

    /// `Allow` picks the `allow_once` option; `Deny` (and an `Answer`, which
    /// a permission cannot take) picks `reject_once`.
    fn answer(&mut self, key: &str, decision: &Decision) -> Vec<String> {
        let Some((id, options)) = self.pending.remove(key) else {
            return vec![];
        };
        let kind = match decision {
            Decision::Allow => "allow_once",
            Decision::Deny { .. } | Decision::Answer { .. } => "reject_once",
        };
        vec![response(&id, permission_outcome(&options, kind))]
    }

    fn user_message(&mut self, text: &str) -> Vec<String> {
        vec![self.prompt_line(text)]
    }

    /// Replaces the MCP token (sent in `session/new`) with `<redacted>`.
    fn redact(&self, line: &str) -> String {
        self.secrets
            .iter()
            .fold(line.to_string(), |l, s| l.replace(s.as_str(), REDACTED))
    }

    fn is_server(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OWN: &str = "herd-1a2b3c4d";

    fn fixture(name: &str) -> Vec<Value> {
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/m1/fixtures/antigravity/"
        );
        let s = std::fs::read_to_string(format!("{p}{name}")).unwrap();
        match serde_json::from_str::<Value>(&s).unwrap() {
            Value::Array(a) => a,
            o => vec![o],
        }
    }

    fn server() -> Value {
        mcp_server(
            OWN,
            Path::new("/usr/local/bin/herd"),
            "task-1-ag",
            Path::new("/work/repo"),
            TOKEN,
        )
    }

    fn proto() -> AcpProtocol {
        AcpProtocol::new(PathBuf::from("/work/wt"), server(), OWN.into())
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

    /// A protocol past the handshake, in session `s1`, mid-turn (prompt id 3).
    fn started() -> AcpProtocol {
        let mut p = proto();
        p.open("go");
        p.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#);
        p.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}"#);
        p
    }

    fn ask_of(evs: Vec<Event>) -> (String, Ask) {
        match evs.as_slice() {
            [Event::Ask { key, ask }] => (key.clone(), ask.clone()),
            other => panic!("not one ask: {other:?}"),
        }
    }

    #[test]
    fn handshake_lines() {
        let mut p = proto();
        let prompt = format!("do it{PROMPT_SUFFIX}");
        let open = p.open(&prompt);
        assert_eq!(open.len(), 1);
        assert_eq!(
            parse(&open[0]),
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}})
        );
        let init = fixture("acp_initialize_result.json").remove(0).to_string();
        let new = sent(p.on_line(&init));
        assert_eq!(
            new,
            [
                json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/work/wt","mcpServers":[{
                    "name": OWN,
                    "command": "/usr/local/bin/herd",
                    "args": ["__mcp","--run","task-1-ag","--repo","/work/repo"],
                    "env": [{"name":"HERD_MCP_TOKEN","value":TOKEN}],
                }]}})
            ]
        );
        let prompt_line =
            sent(p.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}"#));
        assert_eq!(
            prompt_line,
            [
                json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":prompt}]}})
            ]
        );
        assert!(
            prompt_line[0]["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with(
                    "\n\nIf you need information you do not have, call the ask_user tool instead of guessing."
                )
        );
        assert_eq!(argv(None), ["acp"]);
        assert!(p.is_server());
    }

    #[test]
    fn acp_argv_without_home() {
        assert_eq!(argv(None), ["acp"]);
    }

    #[test]
    fn acp_argv_with_home() {
        assert_eq!(
            argv(Some(Path::new("/h/a"))),
            [
                "acp",
                "--app-data-dir",
                "/h/a/app-data",
                "--gemini-dir",
                "/h/a/gemini"
            ]
        );
    }

    #[test]
    fn handshake_errors_are_fatal() {
        let mut p = proto();
        p.open("x");
        let evs = p.on_line(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"UNAUTHENTICATED"}}"#,
        );
        assert_eq!(evs, [Event::Fatal("initialize: UNAUTHENTICATED".into())]);
        let mut p = proto();
        p.open("x");
        p.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
        let evs = p.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
        assert_eq!(evs, [Event::Fatal("session/new: no sessionId".into())]);
    }

    #[test]
    fn maps_execute_fixture() {
        let mut p = started();
        let line = fixture("acp_request_permission_execute.json")
            .remove(0)
            .to_string();
        let (key, ask) = ask_of(p.on_line(&line));
        assert_eq!(key, "\"1\"");
        assert_eq!(ask.kind, RequestKind::Command);
        assert_eq!(ask.command.as_deref(), Some("echo herd-probe > probe.txt"));
        assert_eq!(ask.summary, "echo herd-probe > probe.txt");
        assert_eq!(ask.detail["WaitMsBeforeAsync"], 5000);
        let out = p.answer(&key, &Decision::Allow);
        assert_eq!(
            parse(&out[0]),
            json!({"jsonrpc":"2.0","id":"1","result":{"outcome":{"outcome":"selected","optionId":"allow"}}})
        );
        // Answered once only.
        assert!(p.answer(&key, &Decision::Allow).is_empty());
    }

    fn mcp_fixture(i: usize) -> Value {
        fixture("acp_request_permission_mcp_and_edit.json").remove(i)
    }

    fn with_server(mut v: Value, name: &str) -> Value {
        let tc = &mut v["params"]["toolCall"];
        tc["args"]["ServerName"] = json!(name);
        tc["rawInput"]["ServerName"] = json!(name);
        v
    }

    #[test]
    fn own_ask_user_auto_allowed() {
        let mut p = started();
        let line = with_server(mcp_fixture(1), OWN).to_string();
        let out = sent(p.on_line(&line));
        assert_eq!(
            out,
            [
                json!({"jsonrpc":"2.0","id":"2","result":{"outcome":{"outcome":"selected","optionId":"allow"}}})
            ]
        );
        assert!(p.pending.is_empty());
    }

    #[test]
    fn foreign_mcp_server_named_herd_asks() {
        for name in ["herd", "herd-00000000", "HERD-1a2b3c4d", ""] {
            let mut p = started();
            let line = with_server(mcp_fixture(1), name).to_string();
            let (_, ask) = ask_of(p.on_line(&line));
            assert_eq!(ask.kind, RequestKind::Permission, "{name}");
            assert_eq!(ask.summary, "MCP Tool ask_user");
            assert_eq!(ask.detail["ServerName"], name);
        }
        // Own server name but args and rawInput disagree: not auto-allowed.
        let mut v = with_server(mcp_fixture(1), OWN);
        v["params"]["toolCall"]["rawInput"]["ServerName"] = json!("herd");
        let (_, ask) = ask_of(started().on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Permission);
        // Own server, another tool name: asks.
        let mut v = with_server(mcp_fixture(1), OWN);
        v["params"]["toolCall"]["args"]["ToolName"] = json!("other");
        v["params"]["toolCall"]["rawInput"]["ToolName"] = json!("other");
        let (_, ask) = ask_of(started().on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Permission);
        // An MCP call dressed as an edit still asks.
        let mut v = with_server(mcp_fixture(0), "agentmemory");
        v["params"]["toolCall"]["kind"] = json!("edit");
        let (_, ask) = ask_of(started().on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Permission);
    }

    #[test]
    fn agentmemory_mcp_asks() {
        let mut p = started();
        let (key, ask) = ask_of(p.on_line(&mcp_fixture(0).to_string()));
        assert_eq!(ask.kind, RequestKind::Permission);
        assert_eq!(ask.summary, "MCP Tool memory_recall");
        assert_eq!(ask.detail["ToolName"], "memory_recall");
        assert!(ask.command.is_none() && ask.paths.is_empty());
        assert_eq!(key, "\"1\"");
    }

    /// A protocol past the handshake whose worktree is `dir`.
    fn started_in(dir: &Path) -> AcpProtocol {
        let mut p = AcpProtocol::new(dir.to_path_buf(), server(), OWN.into());
        p.open("go");
        p.on_line(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#);
        p.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}"#);
        p
    }

    /// The execute fixture running `echo hi`, with `key: cwd` set in `args`
    /// or `rawInput`.
    fn execute_with(source: &str, key: &str, cwd: Value) -> String {
        let mut v = fixture("acp_request_permission_execute.json").remove(0);
        v["params"]["toolCall"]["args"]["CommandLine"] = json!("echo hi");
        v["params"]["toolCall"]["rawInput"]["CommandLine"] = json!("echo hi");
        v["params"]["toolCall"][source][key] = cwd;
        v.to_string()
    }

    fn echo_policy(worktree: &Path) -> herd_approvals::Policy {
        herd_approvals::Policy {
            worktree: worktree.to_path_buf(),
            auto_approve: vec!["echo".into()],
        }
    }

    #[test]
    fn run_command_cwd_outside_worktree_asks() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        let wt = repo.join(".herd/worktrees/task-1-ag");
        std::fs::create_dir_all(&wt).unwrap();
        std::os::unix::fs::symlink("/etc", wt.join("etc-link")).unwrap();
        let policy = echo_policy(&wt);
        let outside = [
            (
                json!(repo.to_str().unwrap()),
                repo.to_str().unwrap().to_string(),
            ),
            (json!("/etc"), "/etc".into()),
            (json!(".."), "..".into()),
            (json!("etc-link"), "etc-link".into()),
            (json!(7), "7".into()),
            (json!(["/etc"]), "[\"/etc\"]".into()),
        ];
        for source in ["args", "rawInput"] {
            for key in ["Cwd", "cwd", "CWD"] {
                for (cwd, shown) in &outside {
                    let mut p = started_in(&wt);
                    let (key2, ask) = ask_of(p.on_line(&execute_with(source, key, cwd.clone())));
                    let what = format!("{source}.{key}={cwd}");
                    assert_eq!(ask.kind, RequestKind::Permission, "{what}");
                    assert!(ask.command.is_none(), "{what}");
                    assert_eq!(ask.summary, format!("echo hi (in {shown})"), "{what}");
                    assert!(!policy.auto_allows(&ask), "{what}");
                    // The answer still goes back as a permission outcome.
                    assert_eq!(
                        parse(&p.answer(&key2, &Decision::Allow)[0])["result"]["outcome"]["optionId"],
                        "allow"
                    );
                }
            }
        }
    }

    #[test]
    fn run_command_cwd_inside_worktree_is_command() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().canonicalize().unwrap().join("wt");
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        let policy = echo_policy(&wt);
        for cwd in [
            json!(wt.to_str().unwrap()),
            json!("sub"),
            json!("."),
            json!(null),
        ] {
            for source in ["args", "rawInput"] {
                let mut p = started_in(&wt);
                let (_, ask) = ask_of(p.on_line(&execute_with(source, "Cwd", cwd.clone())));
                assert_eq!(ask.kind, RequestKind::Command, "{source} {cwd}");
                assert_eq!(ask.command.as_deref(), Some("echo hi"));
                assert!(policy.auto_allows(&ask), "{source} {cwd}");
            }
        }
        // Without a cwd at all the agent's (the worktree) applies.
        let line = fixture("acp_request_permission_execute.json")
            .remove(0)
            .to_string();
        let (_, ask) = ask_of(started_in(&wt).on_line(&line));
        assert_eq!(ask.kind, RequestKind::Command);
    }

    #[test]
    fn run_command_checked_before_edit_kind() {
        // A run_command reported with kind "edit" is still a command, so its
        // cwd and command line are what the policy sees.
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().canonicalize().unwrap();
        let mut v: Value = serde_json::from_str(&execute_with("args", "x", json!(0))).unwrap();
        v["params"]["toolCall"]["kind"] = json!("edit");
        v["params"]["toolCall"]["locations"] = json!([{"path": wt.join("a.txt")}]);
        let (_, ask) = ask_of(started_in(&wt).on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Command);
        assert!(ask.paths.is_empty());
        v["params"]["toolCall"]["args"]["Cwd"] = json!("/etc");
        let (_, ask) = ask_of(started_in(&wt).on_line(&v.to_string()));
        assert_eq!(ask.kind, RequestKind::Permission);
        assert!(!echo_policy(&wt).auto_allows(&ask));
    }

    #[test]
    fn edit_inside_worktree_is_filechange() {
        let mut p = started();
        let (key, ask) = ask_of(p.on_line(&mcp_fixture(2).to_string()));
        assert_eq!(key, "\"3\"");
        assert_eq!(ask.kind, RequestKind::FileChange);
        assert_eq!(ask.paths, [PathBuf::from("/work/repo/export.csv")]);
        assert_eq!(ask.summary, "File export.csv");
        // rawInput.Path differing from the locations is also checked.
        let mut v = mcp_fixture(2);
        v["params"]["toolCall"]["rawInput"]["Path"] = json!("/etc/passwd");
        let (_, ask) = ask_of(started().on_line(&v.to_string()));
        assert_eq!(
            ask.paths,
            [
                PathBuf::from("/work/repo/export.csv"),
                PathBuf::from("/etc/passwd")
            ]
        );
    }

    #[test]
    fn deny_picks_reject_once() {
        let mut p = started();
        let line = fixture("acp_request_permission_execute.json")
            .remove(0)
            .to_string();
        let (key, _) = ask_of(p.on_line(&line));
        let out = p.answer(
            &key,
            &Decision::Deny {
                message: "no".into(),
            },
        );
        assert_eq!(
            parse(&out[0]),
            json!({"jsonrpc":"2.0","id":"1","result":{"outcome":{"outcome":"selected","optionId":"deny"}}})
        );
    }

    #[test]
    fn no_matching_option_cancels() {
        let mut p = started();
        let mut v = fixture("acp_request_permission_execute.json").remove(0);
        v["params"]["options"] =
            json!([{"optionId":"always","name":"Always","kind":"allow_always"}]);
        let (key, _) = ask_of(p.on_line(&v.to_string()));
        let out = p.answer(&key, &Decision::Allow);
        assert_eq!(
            parse(&out[0]),
            json!({"jsonrpc":"2.0","id":"1","result":{"outcome":{"outcome":"cancelled"}}})
        );
        // Own ask_user without an allow_once option: cancelled too.
        let mut v = with_server(mcp_fixture(1), OWN);
        v["params"]["options"] = json!([]);
        let out = sent(started().on_line(&v.to_string()));
        assert_eq!(out[0]["result"], json!({"outcome":{"outcome":"cancelled"}}));
    }

    fn end(p: &mut AcpProtocol, line: &str) -> TurnEnd {
        match p.on_line(line).as_slice() {
            [Event::TurnEnded(t)] => t.clone(),
            other => panic!("no turn end: {other:?}"),
        }
    }

    #[test]
    fn stop_reasons() {
        let t = end(
            &mut started(),
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#,
        );
        assert!(t.ok && t.failure.is_none());
        for r in [
            "cancelled",
            "refusal",
            "max_tokens",
            "max_turn_requests",
            "weird",
        ] {
            let line = json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":r}}).to_string();
            let t = end(&mut started(), &line);
            assert!(!t.ok, "{r}");
            assert_eq!(t.failure, Some(FailureKind::TaskFailed), "{r}");
        }
        let t = end(
            &mut started(),
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"RESOURCE_EXHAUSTED: quota"}}"#,
        );
        assert!(!t.ok);
        assert_eq!(
            t.failure,
            Some(FailureKind::QuotaExhausted {
                retry_after_secs: None
            })
        );
        assert_eq!(t.text.as_deref(), Some("RESOURCE_EXHAUSTED: quota"));
        // A response to an unknown id is ignored.
        assert!(
            started()
                .on_line(r#"{"jsonrpc":"2.0","id":9,"result":{"stopReason":"end_turn"}}"#)
                .is_empty()
        );
    }

    fn chunk(text: &str) -> String {
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}})
        .to_string()
    }

    #[test]
    fn chunks_joined_as_text() {
        let mut p = started();
        assert!(p.on_line(&chunk("Which ")).is_empty());
        let thought = json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
            "sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hmm"}}}});
        assert!(p.on_line(&thought.to_string()).is_empty());
        let denied = fixture("acp_tool_call_denied.json").remove(0).to_string();
        assert!(p.on_line(&denied).is_empty());
        p.on_line(&chunk("separator?"));
        let t = end(
            &mut p,
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#,
        );
        assert_eq!(t.text.as_deref(), Some("Which separator?"));
        // The next turn is a new session/prompt in the same session, with fresh text.
        let next = p.user_message("use ;");
        assert_eq!(
            parse(&next[0]),
            json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"use ;"}]}})
        );
        p.on_line(&chunk("done"));
        let t = end(
            &mut p,
            r#"{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}"#,
        );
        assert_eq!(t.text.as_deref(), Some("done"));
        let t = end(
            &mut started(),
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#,
        );
        assert_eq!(t.text, None);
    }

    #[test]
    fn unknown_requests_get_not_supported() {
        let mut p = started();
        for m in ["fs/read_text_file", "terminal/create", "session/whatever"] {
            let line =
                json!({"jsonrpc":"2.0","id":7,"method":m,"params":{"path":"/x"}}).to_string();
            assert_eq!(
                sent(p.on_line(&line)),
                [
                    json!({"jsonrpc":"2.0","id":7,"error":{"code":-32601,"message":"not supported by herd"}})
                ]
            );
        }
        assert!(p.on_line("not json").is_empty());
        assert!(p.on_line("[1,2]").is_empty());
    }

    #[test]
    fn token_redacted() {
        let mut p = proto();
        p.open("x");
        let new = match p
            .on_line(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .remove(0)
        {
            Event::Send(l) => l,
            other => panic!("{other:?}"),
        };
        assert!(new.contains(TOKEN));
        let shown = p.redact(&new);
        assert!(!shown.contains(TOKEN), "{shown}");
        assert_eq!(
            parse(&shown)["params"]["mcpServers"][0]["env"],
            json!([{"name":"HERD_MCP_TOKEN","value":"<redacted>"}])
        );
        assert_eq!(p.redact("plain"), "plain");
    }

    const INIT_PLAIN: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#;

    #[test]
    fn session_new_reports_session() {
        let mut p = proto();
        p.open("x");
        p.on_line(INIT_PLAIN);
        let evs = p.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}"#);
        assert_eq!(evs[0], Event::Session("s1".into()));
        assert!(matches!(evs[1], Event::Send(_)));
    }

    #[test]
    fn resume_sends_session_load() {
        let mut p = proto();
        let open = p.resume("s9", "again");
        assert_eq!(parse(&open[0])["method"], "initialize");
        let init = fixture("acp_initialize_result.json").remove(0).to_string();
        let load = sent(p.on_line(&init));
        assert_eq!(
            load,
            [
                json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s9","cwd":"/work/wt","mcpServers":[server()]}})
            ]
        );
        let evs = p.on_line(r#"{"jsonrpc":"2.0","id":2,"result":null}"#);
        assert_eq!(evs[0], Event::Session("s9".into()));
        let Event::Send(l) = &evs[1] else {
            panic!("no prompt: {evs:?}")
        };
        let v = parse(l);
        assert_eq!(v["method"], "session/prompt");
        assert_eq!(v["params"]["sessionId"], "s9");
        // The token stays redacted in the transcript.
        assert!(!p.redact(&load[0].to_string()).contains(TOKEN));
    }

    #[test]
    fn resume_without_load_session_is_fatal() {
        let mut p = proto();
        p.resume("s9", "x");
        assert_eq!(
            p.on_line(INIT_PLAIN),
            [Event::Fatal("agent does not support session/load".into())]
        );
        let mut p = proto();
        p.resume("s9", "x");
        assert_eq!(
            p.on_line(
                r#"{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"loadSession":false}}}"#
            ),
            [Event::Fatal("agent does not support session/load".into())]
        );
        let mut p = proto();
        p.resume("s9", "x");
        p.on_line(&fixture("acp_initialize_result.json").remove(0).to_string());
        assert_eq!(
            p.on_line(
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"unknown session"}}"#
            ),
            [Event::Fatal("session/load: unknown session".into())]
        );
    }

    #[test]
    fn replayed_updates_before_load_result_are_ignored() {
        let mut p = proto();
        p.resume("s9", "x");
        p.on_line(&fixture("acp_initialize_result.json").remove(0).to_string());
        let replay = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s9","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OLD"}}}}"#;
        assert!(p.on_line(replay).is_empty());
        p.on_line(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
        let new = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s9","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"NEW"}}}}"#;
        assert!(p.on_line(new).is_empty());
        let evs = p.on_line(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#);
        let [Event::TurnEnded(t)] = evs.as_slice() else {
            panic!("{evs:?}")
        };
        assert_eq!(t.text.as_deref(), Some("NEW"));
    }
}
