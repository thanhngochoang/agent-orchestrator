//! Claude Code stream-json host protocol (pure protocol layer, no process spawning).
//!
//! The supervisor owns the `claude` process: it feeds stdout lines into [`drive`] and
//! hands over the child's stdin.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use herd_core::request::{Ask, Broker, Decision, RequestKind};
use herd_core::state::FailureKind;
use serde_json::{Map, Value, json};
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;

use crate::session::{self, Event, Protocol, TurnEnd};
pub use crate::session::{DriveOptions, ends_with_question, note_text};

pub const PROMPT_SUFFIX: &str = "\n\n---\nYou are running under herd. If you are missing information you need, ask the user with the AskUserQuestion tool instead of guessing. Only change files inside the current working directory.";

/// Arguments after the binary.
/// With `resume`, `--resume <id>` continues that session.
pub fn argv(model: Option<&str>, resume: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        "acceptEdits",
        "--setting-sources",
        "project,local",
        "--strict-mcp-config",
        "--settings",
        r#"{"sandbox":{"autoAllowBashIfSandboxed":false}}"#,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if let Some(m) = model {
        v.push("--model".into());
        v.push(m.into());
    }
    if let Some(id) = resume {
        v.push("--resume".into());
        v.push(id.into());
    }
    v
}

pub fn initialize_line() -> String {
    json!({"type":"control_request","request_id":"herd-init","request":{"subtype":"initialize"}})
        .to_string()
}

pub fn user_line(prompt: &str) -> String {
    json!({"type":"user","message":{"role":"user","content":prompt}}).to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResultMsg {
    pub is_error: bool,
    pub subtype: String,
    pub result: Option<String>,
    pub session_id: Option<String>,
    pub terminal_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    CanUseTool {
        request_id: String,
        tool_name: String,
        input: Value,
    },
    Control {
        request_id: String,
        subtype: String,
    },
    Result(ResultMsg),
    Other,
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(String::from)
}

/// Malformed JSON, or a `control_request` without a `request_id` (nothing to reply
/// to), yields `Other`. A `control_request` with an id but missing `subtype` or
/// `tool_name` yields `Control` so the caller answers with an error.
pub fn parse_line(line: &str) -> Inbound {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Inbound::Other;
    };
    match v.get("type").and_then(Value::as_str) {
        Some("control_request") => {
            let Some(request_id) = str_field(&v, "request_id") else {
                return Inbound::Other;
            };
            let req = v.get("request").unwrap_or(&Value::Null);
            // A request with an id but unusable content still needs an error reply,
            // otherwise Claude waits forever; surface it as `Control`.
            let Some(subtype) = str_field(req, "subtype") else {
                return Inbound::Control {
                    request_id,
                    subtype: String::new(),
                };
            };
            if subtype == "can_use_tool" {
                let Some(tool_name) = str_field(req, "tool_name") else {
                    return Inbound::Control {
                        request_id,
                        subtype,
                    };
                };
                let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
                Inbound::CanUseTool {
                    request_id,
                    tool_name,
                    input,
                }
            } else {
                Inbound::Control {
                    request_id,
                    subtype,
                }
            }
        }
        Some("result") => Inbound::Result(ResultMsg {
            is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            subtype: str_field(&v, "subtype").unwrap_or_default(),
            result: str_field(&v, "result"),
            session_id: str_field(&v, "session_id"),
            terminal_reason: str_field(&v, "terminal_reason"),
        }),
        _ => Inbound::Other,
    }
}

pub fn ask_for(tool_name: &str, input: &Value) -> Ask {
    let detail = json!({"tool_name": tool_name, "input": input});
    let mut ask = Ask {
        kind: RequestKind::Permission,
        summary: String::new(),
        detail,
        command: None,
        paths: Vec::new(),
    };
    match tool_name {
        "Bash" => {
            let cmd = input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            ask.kind = RequestKind::Command;
            ask.summary = cmd.clone();
            ask.command = Some(cmd);
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            ask.kind = RequestKind::FileChange;
            let path = ["file_path", "notebook_path"]
                .iter()
                .find_map(|k| input.get(*k).and_then(Value::as_str));
            if let Some(p) = path {
                ask.summary = p.to_string();
                ask.paths = vec![PathBuf::from(p)];
            }
        }
        "AskUserQuestion" => {
            ask.kind = RequestKind::Question;
            ask.summary = questions(input).join(" / ");
        }
        _ => {
            let json: String = input.to_string().chars().take(200).collect();
            ask.summary = format!("{tool_name} {json}");
        }
    }
    ask
}

fn questions(input: &Value) -> Vec<String> {
    input
        .get("questions")
        .and_then(Value::as_array)
        .map(|qs| {
            qs.iter()
                .filter_map(|q| q.get("question").and_then(Value::as_str).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

pub fn response_line(request_id: &str, decision: &Decision, input: &Value) -> String {
    let inner = match decision {
        Decision::Allow => json!({"behavior":"allow","updatedInput":input}),
        Decision::Deny { message } => json!({"behavior":"deny","message":message}),
        Decision::Answer { text } => {
            let mut updated = input.clone();
            let answers: Map<String, Value> = questions(input)
                .into_iter()
                .map(|q| (q, Value::String(text.clone())))
                .collect();
            if let Some(obj) = updated.as_object_mut() {
                obj.insert("answers".into(), Value::Object(answers));
            }
            json!({"behavior":"allow","updatedInput":updated})
        }
    };
    json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":inner}})
        .to_string()
}

pub fn error_line(request_id: &str) -> String {
    json!({"type":"control_response","response":{"subtype":"error","request_id":request_id,"error":"unsupported by herd"}})
        .to_string()
}

pub fn classify_failure(r: &ResultMsg) -> FailureKind {
    let text = r.result.as_deref().unwrap_or_default().to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has(&["failed to authenticate", "auth login"]) {
        FailureKind::AuthExpired
    } else if has(&["usage limit", "rate limit"]) {
        FailureKind::QuotaExhausted {
            retry_after_secs: None,
        }
    } else if has(&["prompt is too long", "context window"]) {
        FailureKind::ContextOverflow
    } else if r.terminal_reason.as_deref() == Some("max_turns") {
        FailureKind::TaskFailed
    } else {
        FailureKind::Unknown
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Result(ResultMsg),
    EndOfOutput,
}

/// The turn end a `result` stands for.
pub fn turn_end(r: &ResultMsg) -> TurnEnd {
    TurnEnd {
        ok: !r.is_error,
        text: r.result.clone(),
        failure: r.is_error.then(|| classify_failure(r)),
    }
}

/// Claude's stream-json host protocol as a [`Protocol`].
#[derive(Default)]
pub struct ClaudeProtocol {
    /// `can_use_tool` inputs by request id, echoed back in the answer.
    inputs: HashMap<String, Value>,
    /// The last `result` seen, for [`drive`].
    last: Arc<std::sync::Mutex<Option<ResultMsg>>>,
    /// The last session id reported.
    session: Option<String>,
}

impl ClaudeProtocol {
    pub fn new() -> Self {
        Self::default()
    }

    /// A `Session` event when `id` is new or changed.
    fn session_event(&mut self, id: Option<String>) -> Vec<Event> {
        match id {
            Some(id) if self.session.as_deref() != Some(id.as_str()) => {
                self.session = Some(id.clone());
                vec![Event::Session(id)]
            }
            _ => vec![],
        }
    }

    /// The `system`/`init` line carries the session id.
    fn init_session(&mut self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return vec![];
        };
        if str_field(&v, "type").as_deref() == Some("system")
            && str_field(&v, "subtype").as_deref() == Some("init")
        {
            return self.session_event(str_field(&v, "session_id"));
        }
        vec![]
    }
}

impl Protocol for ClaudeProtocol {
    fn open(&mut self, prompt: &str) -> Vec<String> {
        vec![initialize_line(), user_line(prompt)]
    }

    /// The session is chosen with `--resume` in argv.
    fn resume(&mut self, _session: &str, prompt: &str) -> Vec<String> {
        self.open(prompt)
    }

    /// Tool requests become asks; unusable control requests get an error
    /// reply right away; a `result` ends the turn.
    fn on_line(&mut self, line: &str) -> Vec<Event> {
        match parse_line(line) {
            Inbound::CanUseTool {
                request_id,
                tool_name,
                input,
            } => {
                let ask = ask_for(&tool_name, &input);
                self.inputs.insert(request_id.clone(), input);
                vec![Event::Ask {
                    key: request_id,
                    ask,
                }]
            }
            Inbound::Control { request_id, .. } => vec![Event::Send(error_line(&request_id))],
            Inbound::Result(r) => {
                let mut evs = self.session_event(r.session_id.clone());
                evs.push(Event::TurnEnded(turn_end(&r)));
                *self.last.lock().expect("result lock") = Some(r);
                evs
            }
            Inbound::Other => self.init_session(line),
        }
    }

    fn answer(&mut self, key: &str, decision: &Decision) -> Vec<String> {
        let input = self.inputs.remove(key).unwrap_or_else(|| json!({}));
        vec![response_line(key, decision, &input)]
    }

    fn user_message(&mut self, text: &str) -> Vec<String> {
        vec![user_line(text)]
    }

    fn is_server(&self) -> bool {
        false
    }
}

/// [`session::drive`] with a [`ClaudeProtocol`], reporting the final `result`
/// itself. `prompt` already includes [`PROMPT_SUFFIX`].
pub async fn drive<B: Broker, W: AsyncWrite + Unpin + Send + 'static>(
    prompt: &str,
    lines: mpsc::Receiver<String>,
    stdin: W,
    broker: Arc<B>,
    on_sent: impl Fn(&str) + Send + Sync + 'static,
    opts: DriveOptions,
    notes: Option<mpsc::Receiver<String>>,
) -> Outcome {
    let proto = ClaudeProtocol::new();
    let last = proto.last.clone();
    let out = session::drive(proto, prompt, lines, stdin, broker, on_sent, opts, notes).await;
    // The final turn end always comes from the last `result` parsed.
    match (out, last.lock().expect("result lock").take()) {
        (session::Outcome::Turn(_), Some(r)) => Outcome::Result(r),
        _ => Outcome::EndOfOutput,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use herd_core::request::{Ask, Broker, Decision, RequestKind};
    use herd_core::state::FailureKind;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::sync::mpsc;

    fn fixture(name: &str) -> Vec<Value> {
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/m1/fixtures/claude/"
        );
        let s = std::fs::read_to_string(format!("{p}{name}")).unwrap();
        let v: Value = serde_json::from_str(&s).unwrap();
        match v {
            Value::Array(a) => a,
            o => vec![o],
        }
    }

    #[test]
    fn argv_is_exact() {
        let expect = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-prompt-tool",
            "stdio",
            "--permission-mode",
            "acceptEdits",
            "--setting-sources",
            "project,local",
            "--strict-mcp-config",
            "--settings",
            r#"{"sandbox":{"autoAllowBashIfSandboxed":false}}"#,
        ];
        assert_eq!(argv(None, None), expect);
        let mut with = expect.map(String::from).to_vec();
        with.extend(["--model".into(), "opus".into()]);
        assert_eq!(argv(Some("opus"), None), with);
    }

    #[test]
    fn protocol_lines() {
        let init: Value = serde_json::from_str(&initialize_line()).unwrap();
        assert_eq!(
            init,
            json!({"type":"control_request","request_id":"herd-init","request":{"subtype":"initialize"}})
        );
        let u = user_line("hi\nthere");
        assert!(!u.contains('\n'));
        let u: Value = serde_json::from_str(&u).unwrap();
        assert_eq!(
            u,
            json!({"type":"user","message":{"role":"user","content":"hi\nthere"}})
        );
        let e: Value = serde_json::from_str(&error_line("x")).unwrap();
        assert_eq!(
            e,
            json!({"type":"control_response","response":{"subtype":"error","request_id":"x","error":"unsupported by herd"}})
        );
    }

    #[test]
    fn parses_fixtures() {
        let f = fixture("can_use_tool_bash_deny.json");
        let line = f[0].to_string();
        let Inbound::CanUseTool {
            tool_name, input, ..
        } = parse_line(&line)
        else {
            panic!("not can_use_tool");
        };
        assert_eq!(tool_name, "Bash");
        let ask = ask_for(&tool_name, &input);
        assert_eq!(ask.kind, RequestKind::Command);
        assert_eq!(ask.command.as_deref(), Some("python3 -c \"print(6*7)\""));
        assert_eq!(ask.detail["tool_name"], "Bash");
        let Inbound::Result(r) = parse_line(&f.last().unwrap().to_string()) else {
            panic!("not result");
        };
        assert!(!r.is_error);

        let q = fixture("can_use_tool_ask_user_question.json");
        let Inbound::CanUseTool {
            tool_name, input, ..
        } = parse_line(&q[0].to_string())
        else {
            panic!()
        };
        let ask = ask_for(&tool_name, &input);
        assert_eq!(ask.kind, RequestKind::Question);
        assert!(ask.summary.contains("Which separator"));
    }

    #[test]
    fn parse_line_tolerates_garbage() {
        assert!(matches!(parse_line("not json"), Inbound::Other));
        assert!(matches!(
            parse_line(r#"{"type":"control_request"}"#),
            Inbound::Other
        ));
        assert!(matches!(
            parse_line(r#"{"type":"assistant"}"#),
            Inbound::Other
        ));
        let c = parse_line(
            r#"{"type":"control_request","request_id":"x","request":{"subtype":"hook_callback"}}"#,
        );
        assert!(
            matches!(c, Inbound::Control { ref request_id, ref subtype } if request_id == "x" && subtype == "hook_callback")
        );
    }

    #[test]
    fn unusable_control_requests_with_id_become_control() {
        let c = parse_line(r#"{"type":"control_request","request_id":"a","request":{}}"#);
        assert!(
            matches!(c, Inbound::Control { ref request_id, ref subtype } if request_id == "a" && subtype.is_empty())
        );
        let c = parse_line(
            r#"{"type":"control_request","request_id":"b","request":{"subtype":"can_use_tool"}}"#,
        );
        assert!(matches!(c, Inbound::Control { ref request_id, .. } if request_id == "b"));
        let c = parse_line(r#"{"type":"control_request","request_id":"c"}"#);
        assert!(matches!(c, Inbound::Control { ref request_id, .. } if request_id == "c"));
    }

    #[test]
    fn ask_for_variants() {
        let a = ask_for("Write", &json!({"file_path":"/w/a.txt"}));
        assert_eq!(a.kind, RequestKind::FileChange);
        assert_eq!(a.paths, vec![std::path::PathBuf::from("/w/a.txt")]);
        let a = ask_for("NotebookEdit", &json!({"notebook_path":"n.ipynb"}));
        assert_eq!(a.paths, vec![std::path::PathBuf::from("n.ipynb")]);
        let a = ask_for("Edit", &json!({}));
        assert_eq!(a.kind, RequestKind::FileChange);
        assert!(a.paths.is_empty());
        let a = ask_for("WebFetch", &json!({"url":"x".repeat(500)}));
        assert_eq!(a.kind, RequestKind::Permission);
        assert!(a.summary.starts_with("WebFetch {"));
        assert_eq!(a.summary.chars().count(), "WebFetch ".len() + 200);
    }

    #[test]
    fn answer_response_matches_fixture() {
        let q = fixture("can_use_tool_ask_user_question.json");
        let Inbound::CanUseTool {
            request_id, input, ..
        } = parse_line(&q[0].to_string())
        else {
            panic!()
        };
        let line = response_line(
            &request_id,
            &Decision::Answer {
                text: "Semicolon ;".into(),
            },
            &input,
        );
        assert!(!line.contains('\n'));
        let got: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(got, q[1]);
    }

    #[test]
    fn allow_and_deny_response_shape() {
        let input = json!({"command":"ls"});
        let v: Value =
            serde_json::from_str(&response_line("r1", &Decision::Allow, &input)).unwrap();
        assert_eq!(v["response"]["subtype"], "success");
        assert_eq!(v["response"]["request_id"], "r1");
        assert_eq!(v["response"]["response"]["behavior"], "allow");
        assert_eq!(v["response"]["response"]["updatedInput"], input);
        let v: Value = serde_json::from_str(&response_line(
            "r1",
            &Decision::Deny {
                message: "no".into(),
            },
            &input,
        ))
        .unwrap();
        assert_eq!(v["response"]["response"]["behavior"], "deny");
        assert_eq!(v["response"]["response"]["message"], "no");
    }

    #[test]
    fn classify_auth_expired_fixture() {
        let f = fixture("auth_expired_result.json");
        let Inbound::Result(r) = parse_line(&f[0].to_string()) else {
            panic!()
        };
        assert!(r.is_error);
        assert_eq!(classify_failure(&r), FailureKind::AuthExpired);
    }

    fn rm(result: &str, terminal: Option<&str>) -> ResultMsg {
        ResultMsg {
            is_error: true,
            subtype: "success".into(),
            result: Some(result.into()),
            session_id: None,
            terminal_reason: terminal.map(String::from),
        }
    }

    #[test]
    fn classify_other() {
        assert_eq!(
            classify_failure(&rm("Claude AI usage limit reached", None)),
            FailureKind::QuotaExhausted {
                retry_after_secs: None
            }
        );
        assert_eq!(
            classify_failure(&rm("Prompt is too long", None)),
            FailureKind::ContextOverflow
        );
        assert_eq!(
            classify_failure(&rm("x", Some("max_turns"))),
            FailureKind::TaskFailed
        );
        assert_eq!(classify_failure(&rm("weird", None)), FailureKind::Unknown);
    }

    struct DenyBroker;
    impl Broker for DenyBroker {
        async fn decide(&self, _ask: Ask) -> Decision {
            Decision::Deny {
                message: "no".into(),
            }
        }
    }

    #[tokio::test]
    async fn drive_round_trip() {
        let f = fixture("can_use_tool_bash_deny.json");
        let (tx, rx) = mpsc::channel(16);
        let (w, r) = tokio::io::duplex(1 << 16);
        let sent = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sent2 = sent.clone();
        let prompt = format!("do it{PROMPT_SUFFIX}");
        let h = tokio::spawn({
            let prompt = prompt.clone();
            async move {
                drive(
                    &prompt,
                    rx,
                    w,
                    Arc::new(DenyBroker),
                    move |l| sent2.lock().unwrap().push(l.to_string()),
                    DriveOptions {
                        follow_up_questions: false,
                        resume_session: None,
                        park: false,
                    },
                    None,
                )
                .await
            }
        });
        tx.send(f[0].to_string()).await.unwrap();
        // let the can_use_tool answer land before the next lines
        let mut rd = BufReader::new(r).lines();
        let l1 = rd.next_line().await.unwrap().unwrap();
        let l2 = rd.next_line().await.unwrap().unwrap();
        let l3 = rd.next_line().await.unwrap().unwrap();
        tx.send(
            r#"{"type":"control_request","request_id":"x","request":{"subtype":"hook_callback"}}"#
                .into(),
        )
        .await
        .unwrap();
        tx.send("not json".into()).await.unwrap();
        let l4 = rd.next_line().await.unwrap().unwrap();
        tx.send(f.last().unwrap().to_string()).await.unwrap();
        let out = h.await.unwrap();
        assert!(matches!(out, Outcome::Result(ref r) if !r.is_error));

        assert_eq!(l1, initialize_line());
        assert_eq!(l2, user_line(&prompt));
        let u: Value = serde_json::from_str(&l2).unwrap();
        assert!(
            u["message"]["content"]
                .as_str()
                .unwrap()
                .ends_with(PROMPT_SUFFIX)
        );
        let d: Value = serde_json::from_str(&l3).unwrap();
        assert_eq!(d["response"]["response"]["behavior"], "deny");
        assert_eq!(d["response"]["response"]["message"], "no");
        assert_eq!(d["response"]["request_id"], f[0]["request_id"]);
        assert_eq!(l4, error_line("x"));
        assert_eq!(*sent.lock().unwrap(), vec![l1, l2, l3, l4]);
    }

    #[tokio::test]
    async fn drive_end_of_output() {
        let (tx, rx) = mpsc::channel(4);
        let (w, _r) = tokio::io::duplex(1 << 16);
        tx.send("junk".into()).await.unwrap();
        drop(tx);
        let out = drive(
            "p",
            rx,
            w,
            Arc::new(DenyBroker),
            |_| {},
            DriveOptions {
                follow_up_questions: false,
                resume_session: None,
                park: false,
            },
            None,
        )
        .await;
        assert!(matches!(out, Outcome::EndOfOutput));
    }

    struct FailWriter;
    impl tokio::io::AsyncWrite for FailWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::other("broken pipe")))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn drive_initial_write_failure_is_end_of_output() {
        let (_tx, rx) = mpsc::channel(4);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            drive(
                "p",
                rx,
                FailWriter,
                Arc::new(DenyBroker),
                |_| {},
                DriveOptions {
                    follow_up_questions: false,
                    resume_session: None,
                    park: false,
                },
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::EndOfOutput);
    }

    struct HangBroker;
    impl Broker for HangBroker {
        async fn decide(&self, _ask: Ask) -> Decision {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn drive_with_hanging_broker_returns_on_result_and_closes_stdin() {
        let f = fixture("can_use_tool_bash_deny.json");
        let (tx, rx) = mpsc::channel(16);
        let (w, mut r) = tokio::io::duplex(1 << 16);
        tx.send(f[0].to_string()).await.unwrap();
        tx.send(f.last().unwrap().to_string()).await.unwrap();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            drive(
                "p",
                rx,
                w,
                Arc::new(HangBroker),
                |_| {},
                DriveOptions {
                    follow_up_questions: false,
                    resume_session: None,
                    park: false,
                },
                None,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(out, Outcome::Result(_)));
        let mut buf = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut r, &mut buf)
            .await
            .unwrap(); // reaches EOF only if stdin was shut down
        assert_eq!(buf.lines().count(), 2); // initialize + user only
    }

    #[tokio::test]
    async fn drive_replies_error_to_unusable_control_request() {
        let (tx, rx) = mpsc::channel(4);
        let (w, r) = tokio::io::duplex(1 << 16);
        tx.send(r#"{"type":"control_request","request_id":"q","request":{}}"#.into())
            .await
            .unwrap();
        drop(tx);
        let out = drive(
            "p",
            rx,
            w,
            Arc::new(DenyBroker),
            |_| {},
            DriveOptions {
                follow_up_questions: false,
                resume_session: None,
                park: false,
            },
            None,
        )
        .await;
        assert_eq!(out, Outcome::EndOfOutput);
        let mut buf = String::new();
        let mut r = r;
        tokio::io::AsyncReadExt::read_to_string(&mut r, &mut buf)
            .await
            .unwrap();
        assert_eq!(buf.lines().last().unwrap(), error_line("q"));
    }

    #[test]
    fn question_detection() {
        assert_eq!(
            ends_with_question("Done.\n\nUse ; or , as separator?").as_deref(),
            Some("Use ; or , as separator?")
        );
        assert_eq!(
            ends_with_question("**Which one?**").as_deref(),
            Some("**Which one?**")
        );
        assert_eq!(ends_with_question("All done."), None);
        assert_eq!(ends_with_question("Is it ok? I went ahead."), None);
        assert_eq!(
            ends_with_question("Chọn cái nào？").as_deref(),
            Some("Chọn cái nào？")
        );
        assert_eq!(ends_with_question("ok?\n\n  \n"), Some("ok?".into()));
        assert_eq!(ends_with_question(""), None);
        let long = format!("{}?", "é".repeat(3000));
        assert_eq!(ends_with_question(&long).unwrap().chars().count(), 2000);
    }

    struct AnswerBroker(std::sync::Mutex<Vec<Ask>>, Decision);
    impl Broker for AnswerBroker {
        async fn decide(&self, ask: Ask) -> Decision {
            self.0.lock().unwrap().push(ask);
            self.1.clone()
        }
    }

    fn result_line(text: &str) -> String {
        json!({"type":"result","subtype":"success","is_error":false,"result":text,"session_id":"s"})
            .to_string()
    }

    const FOLLOW: DriveOptions = DriveOptions {
        follow_up_questions: true,
        resume_session: None,
        park: false,
    };

    async fn notes_drive() -> (
        mpsc::Sender<String>,
        mpsc::Sender<String>,
        tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        tokio::task::JoinHandle<Outcome>,
    ) {
        let (tx, rx) = mpsc::channel(16);
        let (ntx, nrx) = mpsc::channel(16);
        let (w, r) = tokio::io::duplex(1 << 16);
        let broker = Arc::new(AnswerBroker(
            Default::default(),
            Decision::Answer { text: ";".into() },
        ));
        let h =
            tokio::spawn(async move { drive("p", rx, w, broker, |_| {}, FOLLOW, Some(nrx)).await });
        let mut rd = BufReader::new(r).lines();
        rd.next_line().await.unwrap().unwrap();
        rd.next_line().await.unwrap().unwrap();
        (tx, ntx, rd, h)
    }

    async fn nothing_written(rd: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) {
        let r = tokio::time::timeout(std::time::Duration::from_millis(150), rd.next_line()).await;
        assert!(r.is_err(), "unexpected write: {r:?}");
    }

    #[tokio::test]
    async fn drive_sends_notes() {
        let (tx, ntx, mut rd, h) = notes_drive().await;
        ntx.send("note one".into()).await.unwrap();
        nothing_written(&mut rd).await; // mid-turn: buffered
        tx.send(result_line("first")).await.unwrap();
        assert_eq!(
            rd.next_line().await.unwrap().unwrap(),
            user_line("note one")
        );
        // The first result did not end the drive; a closed notes channel does not either.
        drop(ntx);
        tx.send(result_line("second")).await.unwrap();
        let out = h.await.unwrap();
        assert!(matches!(out, Outcome::Result(ref r) if r.result.as_deref() == Some("second")));
        assert_eq!(rd.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn drive_ends_on_error_result_without_sending_notes() {
        let (tx, ntx, mut rd, h) = notes_drive().await;
        ntx.send("note".into()).await.unwrap();
        nothing_written(&mut rd).await;
        let err = json!({"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom","session_id":"s"})
            .to_string();
        tx.send(err).await.unwrap();
        let out = h.await.unwrap();
        assert!(matches!(out, Outcome::Result(ref r) if r.is_error));
        assert_eq!(rd.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn drive_joins_notes() {
        let (tx, ntx, mut rd, h) = notes_drive().await;
        ntx.send("one".into()).await.unwrap();
        ntx.send("two".into()).await.unwrap();
        nothing_written(&mut rd).await;
        tx.send(result_line("first")).await.unwrap();
        assert_eq!(
            rd.next_line().await.unwrap().unwrap(),
            user_line("one\n\ntwo")
        );
        tx.send(result_line("second")).await.unwrap();
        assert!(
            matches!(h.await.unwrap(), Outcome::Result(ref r) if r.result.as_deref() == Some("second"))
        );
        assert_eq!(rd.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn drive_sends_note_already_queued_at_result() {
        let (tx, ntx, mut rd, h) = notes_drive().await;
        // Queue the note and the result back to back: the note may still be in
        // the channel when the result is handled.
        ntx.send("late".into()).await.unwrap();
        tx.send(result_line("first")).await.unwrap();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), user_line("late"));
        tx.send(result_line("second")).await.unwrap();
        assert!(
            matches!(h.await.unwrap(), Outcome::Result(ref r) if r.result.as_deref() == Some("second"))
        );
    }

    #[tokio::test]
    async fn drive_follow_up_round_trip() {
        let (tx, rx) = mpsc::channel(16);
        let (w, r) = tokio::io::duplex(1 << 16);
        let broker = Arc::new(AnswerBroker(
            Default::default(),
            Decision::Answer { text: ";".into() },
        ));
        let sent = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sent2 = sent.clone();
        let h = tokio::spawn({
            let b = broker.clone();
            async move {
                drive(
                    "p",
                    rx,
                    w,
                    b,
                    move |l| sent2.lock().unwrap().push(l.into()),
                    FOLLOW,
                    None,
                )
                .await
            }
        });
        tx.send(result_line("Which separator?")).await.unwrap();
        let mut rd = BufReader::new(r).lines();
        rd.next_line().await.unwrap().unwrap();
        rd.next_line().await.unwrap().unwrap();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), user_line(";"));
        tx.send(result_line("done")).await.unwrap();
        let out = h.await.unwrap();
        assert!(matches!(out, Outcome::Result(ref r) if r.result.as_deref() == Some("done")));
        {
            let asks = broker.0.lock().unwrap();
            assert_eq!(asks.len(), 1);
            assert_eq!(asks[0].kind, RequestKind::Question);
            assert_eq!(asks[0].summary, "Which separator?");
            assert_eq!(
                asks[0].detail,
                json!({"source":"end_of_turn","result":"Which separator?"})
            );
            assert!(asks[0].command.is_none() && asks[0].paths.is_empty());
            assert!(sent.lock().unwrap().contains(&user_line(";")));
        }
        assert_eq!(rd.next_line().await.unwrap(), None); // stdin closed
    }

    #[tokio::test]
    async fn drive_follow_up_denied_ends() {
        for d in [
            Decision::Deny {
                message: "no".into(),
            },
            Decision::Allow,
        ] {
            let (tx, rx) = mpsc::channel(16);
            let (w, r) = tokio::io::duplex(1 << 16);
            let broker = Arc::new(AnswerBroker(Default::default(), d));
            tx.send(result_line("Which separator?")).await.unwrap();
            let out = drive("p", rx, w, broker, |_| {}, FOLLOW, None).await;
            assert!(
                matches!(out, Outcome::Result(ref r) if r.result.as_deref() == Some("Which separator?"))
            );
            let mut buf = String::new();
            let mut r = r;
            tokio::io::AsyncReadExt::read_to_string(&mut r, &mut buf)
                .await
                .unwrap();
            assert_eq!(buf.lines().count(), 2);
        }
    }

    #[tokio::test]
    async fn drive_follow_up_disabled() {
        let (tx, rx) = mpsc::channel(16);
        let (w, _r) = tokio::io::duplex(1 << 16);
        let broker = Arc::new(AnswerBroker(
            Default::default(),
            Decision::Answer { text: "x".into() },
        ));
        tx.send(result_line("Which separator?")).await.unwrap();
        let out = drive(
            "p",
            rx,
            w,
            broker.clone(),
            |_| {},
            DriveOptions {
                follow_up_questions: false,
                resume_session: None,
                park: false,
            },
            None,
        )
        .await;
        assert!(matches!(out, Outcome::Result(_)));
        assert!(broker.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn drive_follow_up_end_of_output_while_waiting() {
        let (tx, rx) = mpsc::channel(16);
        let (w, _r) = tokio::io::duplex(1 << 16);
        tx.send(result_line("Which?")).await.unwrap();
        drop(tx);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            drive("p", rx, w, Arc::new(HangBroker), |_| {}, FOLLOW, None),
        )
        .await
        .unwrap();
        assert_eq!(out, Outcome::EndOfOutput);
    }

    /// Resolves with `Answer` once released through the channel.
    struct GatedBroker(
        std::sync::Mutex<usize>,
        tokio::sync::Mutex<mpsc::Receiver<()>>,
    );
    impl Broker for GatedBroker {
        async fn decide(&self, _ask: Ask) -> Decision {
            *self.0.lock().unwrap() += 1;
            self.1.lock().await.recv().await;
            Decision::Answer { text: "a".into() }
        }
    }

    #[tokio::test]
    async fn drive_follow_up_stray_result_keeps_one_decide() {
        let (tx, rx) = mpsc::channel(16);
        let (w, r) = tokio::io::duplex(1 << 16);
        let (gate_tx, gate_rx) = mpsc::channel(1);
        let broker = Arc::new(GatedBroker(
            Default::default(),
            tokio::sync::Mutex::new(gate_rx),
        ));
        let h = tokio::spawn({
            let b = broker.clone();
            async move { drive("p", rx, w, b, |_| {}, FOLLOW, None).await }
        });
        tx.send(result_line("First?")).await.unwrap();
        tx.send(result_line("Second?")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(*broker.0.lock().unwrap(), 1);
        gate_tx.send(()).await.unwrap();
        let mut rd = BufReader::new(r).lines();
        rd.next_line().await.unwrap().unwrap();
        rd.next_line().await.unwrap().unwrap();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), user_line("a"));
        tx.send(result_line("done")).await.unwrap();
        let out = h.await.unwrap();
        assert!(matches!(out, Outcome::Result(ref r) if r.result.as_deref() == Some("done")));
        assert_eq!(*broker.0.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn drive_without_follow_up_never_waits_on_question() {
        let (tx, rx) = mpsc::channel(16);
        let (w, _r) = tokio::io::duplex(1 << 16);
        tx.send(result_line("Which?")).await.unwrap();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            drive(
                "p",
                rx,
                w,
                Arc::new(HangBroker),
                |_| {},
                DriveOptions {
                    follow_up_questions: false,
                    resume_session: None,
                    park: false,
                },
                None,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(out, Outcome::Result(_)));
    }

    #[test]
    fn argv_with_resume() {
        let v = argv(None, Some("abc"));
        assert_eq!(v[v.len() - 2..], ["--resume", "abc"]);
        assert!(!argv(None, None).contains(&"--resume".to_string()));
        let v = argv(Some("opus"), Some("abc"));
        assert_eq!(v[v.len() - 2..], ["--resume", "abc"]);
    }

    #[test]
    fn system_init_reports_session() {
        let mut p = ClaudeProtocol::new();
        let init = r#"{"type":"system","subtype":"init","session_id":"abc","cwd":"/x"}"#;
        assert_eq!(p.on_line(init), [Event::Session("abc".into())]);
        assert!(p.on_line(init).is_empty());
        // A result with another id reports the change, before the turn end.
        let r = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"def"}"#;
        let evs = p.on_line(r);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0], Event::Session("def".into()));
        assert!(matches!(evs[1], Event::TurnEnded(_)));
        // The same id on a later result is not reported again.
        let evs = p.on_line(r);
        assert_eq!(evs.len(), 1);
        assert!(matches!(evs[0], Event::TurnEnded(_)));
        // resume = open.
        assert_eq!(p.resume("abc", "go"), ClaudeProtocol::new().open("go"));
    }
}
