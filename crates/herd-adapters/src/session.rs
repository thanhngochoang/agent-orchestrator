//! Protocol-neutral session driver. Each agent CLI's wire format lives in a
//! [`Protocol`]; [`drive`] owns the I/O, the approval broker, end-of-turn
//! questions and note delivery.

use std::collections::VecDeque;
use std::sync::Arc;

use herd_core::request::{Ask, Broker, Decision, RequestKind};
use herd_core::state::FailureKind;
use serde_json::json;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// The end of one agent turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnd {
    pub ok: bool,
    pub text: Option<String>,
    /// Only set when `!ok`.
    pub failure: Option<FailureKind>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Turn(TurnEnd),
    EndOfOutput,
    ProtocolError(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Write this line to the agent now.
    Send(String),
    /// Put `ask` to the broker; the decision goes back through [`Protocol::answer`].
    Ask {
        key: String,
        ask: Ask,
    },
    TurnEnded(TurnEnd),
    /// The CLI's session id, new or changed; recorded through [`Broker::record_session`].
    Session(String),
    /// The protocol is broken (e.g. the handshake was refused).
    Fatal(String),
}

/// One CLI's wire protocol. Every method is synchronous and does no I/O.
pub trait Protocol: Send + 'static {
    /// Lines written first, starting the first turn with `prompt`.
    fn open(&mut self, prompt: &str) -> Vec<String>;
    /// Like [`Protocol::open`], but continues the CLI session `session`.
    fn resume(&mut self, session: &str, prompt: &str) -> Vec<String>;
    fn on_line(&mut self, line: &str) -> Vec<Event>;
    fn answer(&mut self, key: &str, decision: &Decision) -> Vec<String>;
    /// Starts a new turn with `text`; only called between turns.
    fn user_message(&mut self, text: &str) -> Vec<String>;
    /// What of a sent line may be recorded (in the transcript).
    fn redact(&self, line: &str) -> String {
        line.to_string()
    }
    /// A long-running server (exit code after the turn does not matter).
    fn is_server(&self) -> bool;
}

#[derive(Debug, Clone)]
pub struct DriveOptions {
    /// Turn a successful turn end that ends with a question into a `question`
    /// request, and continue the session with the answer.
    pub follow_up_questions: bool,
    /// `Some(id)`: continue that CLI session ([`Protocol::resume`]) instead of
    /// starting one ([`Protocol::open`]).
    pub resume_session: Option<String>,
    /// Park-and-resume mode (not acted on yet).
    pub park: bool,
}

/// Longest question text (chars) sent to the user.
const QUESTION_MAX_CHARS: usize = 2000;

/// `Some(question)` when the last non-empty line of `text`, after trailing
/// whitespace and any of `*` `_` `` ` `` `"` `'` `)` are stripped, ends with `?` or `？`.
/// The question is the last paragraph (after the last blank line), trimmed and
/// cut to 2000 chars.
pub fn ends_with_question(text: &str) -> Option<String> {
    let trimmed = text.trim_end();
    let last = trimmed.lines().next_back()?;
    let core = last.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '*' | '_' | '`' | '"' | '\'' | ')')
    });
    if !(core.ends_with('?') || core.ends_with('？')) {
        return None;
    }
    let mut start = 0;
    let mut pos = 0;
    for line in trimmed.split_inclusive('\n') {
        pos += line.len();
        if line.trim().is_empty() {
            start = pos;
        }
    }
    let para = trimmed[start..].trim();
    Some(para.chars().take(QUESTION_MAX_CHARS).collect())
}

/// The note sent to the other agents of a plan when the user answers a question.
pub fn note_text(question: &str, answer: &str) -> String {
    format!(
        "[herd] The user answered another agent's question in this plan.\nQuestion: {question}\nAnswer: {answer}"
    )
}

type SharedWriter<W> = Arc<tokio::sync::Mutex<W>>;
type SharedProto<P> = Arc<std::sync::Mutex<P>>;
type OnSent = Arc<dyn Fn(&str) + Send + Sync>;

/// Where lines go: the agent's stdin, recorded (redacted) through `on_sent`.
struct Out<P, W> {
    stdin: SharedWriter<W>,
    proto: SharedProto<P>,
    on_sent: OnSent,
}

impl<P, W> Clone for Out<P, W> {
    fn clone(&self) -> Self {
        Out {
            stdin: self.stdin.clone(),
            proto: self.proto.clone(),
            on_sent: self.on_sent.clone(),
        }
    }
}

impl<P: Protocol, W: AsyncWrite + Unpin> Out<P, W> {
    /// Writes each line + `\n`, flushes, and reports its redacted form via
    /// `on_sent`. Stops at the first error.
    async fn send(&self, lines: Vec<String>) -> std::io::Result<()> {
        // `on_sent` runs under the lock so transcript order matches write order.
        let mut w = self.stdin.lock().await;
        for line in lines {
            w.write_all(line.as_bytes()).await?;
            w.write_all(b"\n").await?;
            w.flush().await?;
            let shown = self.proto.lock().expect("protocol lock").redact(&line);
            (self.on_sent)(&shown);
        }
        Ok(())
    }

    fn call<T>(&self, f: impl FnOnce(&mut P) -> T) -> T {
        f(&mut self.proto.lock().expect("protocol lock"))
    }
}

/// An event that ends what the drive is waiting for.
enum Stop {
    Turn(TurnEnd),
    Fatal(String),
}

/// Serves one event: lines are written at once (a failed write is ignored:
/// `lines` will close), asks are decided in `tasks`, so several run at once.
async fn handle<P: Protocol, B: Broker, W: AsyncWrite + Unpin + Send + 'static>(
    ev: Event,
    out: &Out<P, W>,
    broker: &Arc<B>,
    tasks: &mut JoinSet<()>,
) -> Option<Stop> {
    match ev {
        Event::Send(line) => {
            let _ = out.send(vec![line]).await;
            None
        }
        Event::Ask { key, ask } => {
            let (out, broker) = (out.clone(), broker.clone());
            tasks.spawn(async move {
                let decision = broker.decide(ask).await;
                let lines = out.call(|p| p.answer(&key, &decision));
                let _ = out.send(lines).await;
            });
            None
        }
        Event::Session(id) => {
            broker.record_session(&id).await;
            None
        }
        Event::TurnEnded(t) => Some(Stop::Turn(t)),
        Event::Fatal(m) => Some(Stop::Fatal(m)),
    }
}

fn follow_up_ask(t: &TurnEnd) -> Option<Ask> {
    let text = t.text.as_deref().filter(|_| t.ok)?;
    let q = ends_with_question(text)?;
    Some(Ask {
        kind: RequestKind::Question,
        summary: q,
        detail: json!({"source": "end_of_turn", "result": text}),
        command: None,
        paths: vec![],
    })
}

/// Next note, or never when there is no (longer a) notes channel.
async fn recv_note(notes: &mut Option<mpsc::Receiver<String>>) -> Option<String> {
    match notes {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Runs the protocol until a final turn end, a fatal protocol error, or the
/// end of `lines`. `prompt` already includes the CLI's prompt suffix.
///
/// - If writing the [`Protocol::open`] lines fails, returns `EndOfOutput` at once.
/// - A failed write of an answer inside a request task is ignored: the child's
///   stdin is gone and `lines` will close.
/// - With `opts.follow_up_questions`, a successful turn ending in a question is
///   put to the broker (one at a time); an `Answer` is sent through
///   [`Protocol::user_message`] and the loop goes on to the next turn end.
///   Anything else ends with that turn.
/// - On the final turn / `EndOfOutput` / `ProtocolError`, in-flight
///   `broker.decide` futures are dropped (not completed); the caller
///   (supervisor) must expire any requests the broker left pending.
/// - With `notes`, a note is never written mid-turn: notes are buffered and, when
///   a turn ends `ok`, sent joined as ONE user message (starting one new turn;
///   that turn end is neither final nor asked about). A turn that is not `ok`
///   ends the drive without sending them. While an end-of-turn question is
///   pending the agent is idle: for a non-server protocol (claude) a note is
///   sent at once; a server protocol ([`Protocol::is_server`]) never has more
///   than one turn in flight, so its notes are buffered and sent with an
///   `Answer` in ONE user message (the answer, a blank line, then the notes
///   joined as above); a question that is not answered ends the drive and
///   drops them. A closed channel just stops note delivery.
/// - `on_sent` gets each written line after [`Protocol::redact`].
/// - Before returning, stdin is shut down (closed) deterministically.
#[allow(clippy::too_many_arguments)]
pub async fn drive<P: Protocol, B: Broker, W: AsyncWrite + Unpin + Send + 'static>(
    proto: P,
    prompt: &str,
    mut lines: mpsc::Receiver<String>,
    stdin: W,
    broker: Arc<B>,
    on_sent: impl Fn(&str) + Send + Sync + 'static,
    opts: DriveOptions,
    mut notes: Option<mpsc::Receiver<String>>,
) -> Outcome {
    let out = Out {
        stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
        proto: Arc::new(std::sync::Mutex::new(proto)),
        on_sent: Arc::new(on_sent),
    };
    let first = match &opts.resume_session {
        Some(id) => out.call(|p| p.resume(id, prompt)),
        None => out.call(|p| p.open(prompt)),
    };
    if out.send(first).await.is_err() {
        return Outcome::EndOfOutput;
    }

    let server = out.call(|p| p.is_server());
    let mut tasks = JoinSet::new();
    // Events decoded from a line but not handled yet.
    let mut queue: VecDeque<Event> = VecDeque::new();
    // Notes that arrived while the agent was mid-turn; sent when it goes idle.
    let mut pending_notes: Vec<String> = Vec::new();
    let outcome = 'outer: loop {
        let mut turn = loop {
            if let Some(ev) = queue.pop_front() {
                match handle(ev, &out, &broker, &mut tasks).await {
                    Some(Stop::Turn(t)) => break t,
                    Some(Stop::Fatal(m)) => break 'outer Outcome::ProtocolError(m),
                    None => continue,
                }
            }
            tokio::select! {
                line = lines.recv() => {
                    let Some(line) = line else { break 'outer Outcome::EndOfOutput };
                    queue.extend(out.call(|p| p.on_line(&line)));
                }
                note = recv_note(&mut notes) => match note {
                    Some(n) => pending_notes.push(n),
                    None => notes = None,
                },
            }
        };
        // The agent is idle now: deliver buffered notes as one message, which
        // starts exactly one new turn, instead of ending or asking about this one.
        if let Some(rx) = notes.as_mut() {
            while let Ok(n) = rx.try_recv() {
                pending_notes.push(n);
            }
        }
        if turn.ok && !pending_notes.is_empty() {
            let text = pending_notes.join("\n\n");
            pending_notes.clear();
            if out.send(out.call(|p| p.user_message(&text))).await.is_err() {
                break Outcome::Turn(turn);
            }
            continue;
        }
        let Some(ask) = opts
            .follow_up_questions
            .then(|| follow_up_ask(&turn))
            .flatten()
        else {
            break Outcome::Turn(turn);
        };
        // The agent is idle while the question is open; keep serving its lines.
        // The same `decide` future is never dropped before it completes (a stray
        // turn end only updates the fallback `turn`), so no request is left pending.
        let decision = {
            let decide = broker.decide(ask);
            tokio::pin!(decide);
            loop {
                if let Some(ev) = queue.pop_front() {
                    match handle(ev, &out, &broker, &mut tasks).await {
                        Some(Stop::Turn(t)) => turn = t,
                        Some(Stop::Fatal(m)) => break 'outer Outcome::ProtocolError(m),
                        None => {}
                    }
                    continue;
                }
                tokio::select! {
                    d = &mut decide => break d,
                    note = recv_note(&mut notes) => match note {
                        // A server takes one turn at a time: the note goes with the answer.
                        Some(text) if server => pending_notes.push(text),
                        Some(text) => {
                            let _ = out.send(out.call(|p| p.user_message(&text))).await;
                        }
                        None => notes = None,
                    },
                    line = lines.recv() => {
                        let Some(line) = line else { break 'outer Outcome::EndOfOutput };
                        queue.extend(out.call(|p| p.on_line(&line)));
                    }
                }
            }
        };
        match decision {
            Decision::Answer { mut text } => {
                if server {
                    if let Some(rx) = notes.as_mut() {
                        while let Ok(n) = rx.try_recv() {
                            pending_notes.push(n);
                        }
                    }
                    if !pending_notes.is_empty() {
                        text = format!("{text}\n\n{}", pending_notes.join("\n\n"));
                        pending_notes.clear();
                    }
                }
                if out.send(out.call(|p| p.user_message(&text))).await.is_err() {
                    break Outcome::EndOfOutput;
                }
            }
            _ => break Outcome::Turn(turn),
        }
    };
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let _ = out.stdin.lock().await.shutdown().await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, BufReader};

    /// Every inbound line is a JSON-encoded [`Event`]:
    /// `{"send":l}`, `{"ask":k}`, `{"turn":{"ok":b,"text":t}}`, `{"fatal":m}`.
    struct FakeProtocol {
        server: bool,
    }

    impl Protocol for FakeProtocol {
        fn open(&mut self, prompt: &str) -> Vec<String> {
            vec!["hello".into(), format!("prompt {prompt}")]
        }
        fn resume(&mut self, session: &str, prompt: &str) -> Vec<String> {
            vec![format!("resume {session}"), format!("prompt {prompt}")]
        }
        fn on_line(&mut self, line: &str) -> Vec<Event> {
            let v: Value = serde_json::from_str(line).unwrap();
            let ev = if let Some(s) = v.get("session") {
                Event::Session(s.as_str().unwrap().into())
            } else if let Some(l) = v.get("send") {
                Event::Send(l.as_str().unwrap().into())
            } else if let Some(k) = v.get("ask") {
                Event::Ask {
                    key: k.as_str().unwrap().into(),
                    ask: Ask {
                        kind: RequestKind::Command,
                        summary: "ls".into(),
                        detail: json!({}),
                        command: Some("ls".into()),
                        paths: vec![],
                    },
                }
            } else if let Some(t) = v.get("turn") {
                let ok = t["ok"].as_bool().unwrap();
                Event::TurnEnded(TurnEnd {
                    ok,
                    text: t["text"].as_str().map(String::from),
                    failure: (!ok).then_some(FailureKind::TaskFailed),
                })
            } else {
                Event::Fatal(v["fatal"].as_str().unwrap().into())
            };
            vec![ev]
        }
        fn answer(&mut self, key: &str, decision: &Decision) -> Vec<String> {
            let d = match decision {
                Decision::Allow => "allow",
                _ => "other",
            };
            vec![format!("answer {key} {d}")]
        }
        fn user_message(&mut self, text: &str) -> Vec<String> {
            vec![format!("user {text}")]
        }
        fn redact(&self, line: &str) -> String {
            line.replace("SECRET", "<redacted>")
        }
        fn is_server(&self) -> bool {
            self.server
        }
    }

    #[derive(Default)]
    struct AllowBroker {
        sessions: std::sync::Mutex<Vec<String>>,
    }
    impl Broker for AllowBroker {
        async fn decide(&self, _ask: Ask) -> Decision {
            Decision::Allow
        }
        async fn record_session(&self, id: &str) {
            self.sessions.lock().unwrap().push(id.to_string());
        }
    }

    const NO_FOLLOW: DriveOptions = DriveOptions {
        follow_up_questions: false,
        resume_session: None,
        park: false,
    };

    type Sent = Arc<std::sync::Mutex<Vec<String>>>;

    fn start(
        proto: FakeProtocol,
        prompt: &'static str,
    ) -> (
        mpsc::Sender<String>,
        tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        Sent,
        tokio::task::JoinHandle<Outcome>,
    ) {
        let (tx, rx) = mpsc::channel(16);
        let (w, r) = tokio::io::duplex(1 << 16);
        let sent: Sent = Default::default();
        let sent2 = sent.clone();
        let h = tokio::spawn(async move {
            drive(
                proto,
                prompt,
                rx,
                w,
                Arc::new(AllowBroker::default()),
                move |l| sent2.lock().unwrap().push(l.to_string()),
                NO_FOLLOW,
                None,
            )
            .await
        });
        (tx, BufReader::new(r).lines(), sent, h)
    }

    fn turn(ok: bool, text: &str) -> String {
        json!({"turn":{"ok":ok,"text":text}}).to_string()
    }

    #[tokio::test]
    async fn open_lines_written_first() {
        let (tx, mut rd, _, h) = start(FakeProtocol { server: false }, "do it");
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "hello");
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "prompt do it");
        tx.send(turn(true, "done")).await.unwrap();
        h.await.unwrap();
        assert_eq!(rd.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn ask_answered_through_protocol() {
        let (tx, mut rd, sent, h) = start(FakeProtocol { server: false }, "p");
        rd.next_line().await.unwrap().unwrap();
        rd.next_line().await.unwrap().unwrap();
        tx.send(json!({"ask":"k1"}).to_string()).await.unwrap();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "answer k1 allow");
        tx.send(json!({"send":"pong"}).to_string()).await.unwrap();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "pong");
        tx.send(turn(true, "done")).await.unwrap();
        h.await.unwrap();
        assert_eq!(
            *sent.lock().unwrap(),
            ["hello", "prompt p", "answer k1 allow", "pong"]
        );
    }

    #[tokio::test]
    async fn turn_end_ok_returns() {
        let (tx, _rd, _, h) = start(FakeProtocol { server: false }, "p");
        tx.send(turn(true, "done")).await.unwrap();
        assert_eq!(
            h.await.unwrap(),
            Outcome::Turn(TurnEnd {
                ok: true,
                text: Some("done".into()),
                failure: None,
            })
        );
    }

    #[tokio::test]
    async fn turn_end_not_ok_returns_failure() {
        let (tx, _rd, _, h) = start(FakeProtocol { server: false }, "p");
        tx.send(turn(false, "boom")).await.unwrap();
        let Outcome::Turn(t) = h.await.unwrap() else {
            panic!("not a turn")
        };
        assert!(!t.ok);
        assert_eq!(t.failure, Some(FailureKind::TaskFailed));
    }

    #[tokio::test]
    async fn fatal_closes_stdin_and_returns_protocol_error() {
        let (tx, mut rd, _, h) = start(FakeProtocol { server: true }, "p");
        tx.send(json!({"fatal":"handshake refused"}).to_string())
            .await
            .unwrap();
        assert_eq!(
            h.await.unwrap(),
            Outcome::ProtocolError("handshake refused".into())
        );
        rd.next_line().await.unwrap().unwrap();
        rd.next_line().await.unwrap().unwrap();
        assert_eq!(rd.next_line().await.unwrap(), None);
    }

    #[test]
    fn server_protocol_flag() {
        assert!(FakeProtocol { server: true }.is_server());
        assert!(!FakeProtocol { server: false }.is_server());
        // The default `redact` keeps the line as it is.
        struct Plain;
        impl Protocol for Plain {
            fn open(&mut self, _: &str) -> Vec<String> {
                vec![]
            }
            fn resume(&mut self, _: &str, _: &str) -> Vec<String> {
                vec![]
            }
            fn on_line(&mut self, _: &str) -> Vec<Event> {
                vec![]
            }
            fn answer(&mut self, _: &str, _: &Decision) -> Vec<String> {
                vec![]
            }
            fn user_message(&mut self, _: &str) -> Vec<String> {
                vec![]
            }
            fn is_server(&self) -> bool {
                false
            }
        }
        assert_eq!(Plain.redact("a SECRET"), "a SECRET");
    }

    #[tokio::test]
    async fn redacted_line_in_on_sent() {
        let (tx, mut rd, sent, h) = start(FakeProtocol { server: false }, "SECRET");
        rd.next_line().await.unwrap().unwrap();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "prompt SECRET");
        tx.send(json!({"send":"x SECRET y"}).to_string())
            .await
            .unwrap();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "x SECRET y");
        tx.send(turn(true, "done")).await.unwrap();
        h.await.unwrap();
        let sent = sent.lock().unwrap();
        assert!(sent.iter().all(|l| !l.contains("SECRET")), "{sent:?}");
        assert_eq!(*sent, ["hello", "prompt <redacted>", "x <redacted> y"]);
    }

    #[tokio::test]
    async fn drive_records_session() {
        let (tx, rx) = mpsc::channel(16);
        let (w, _r) = tokio::io::duplex(1 << 16);
        let broker = Arc::new(AllowBroker::default());
        let b2 = broker.clone();
        let h = tokio::spawn(async move {
            drive(
                FakeProtocol { server: false },
                "p",
                rx,
                w,
                b2,
                |_| {},
                NO_FOLLOW,
                None,
            )
            .await
        });
        tx.send(json!({"session":"x"}).to_string()).await.unwrap();
        tx.send(turn(true, "done")).await.unwrap();
        h.await.unwrap();
        assert_eq!(*broker.sessions.lock().unwrap(), ["x"]);
    }

    #[tokio::test]
    async fn drive_resume_calls_resume() {
        let (tx, rx) = mpsc::channel(16);
        let (w, r) = tokio::io::duplex(1 << 16);
        let h = tokio::spawn(async move {
            drive(
                FakeProtocol { server: false },
                "p",
                rx,
                w,
                Arc::new(AllowBroker::default()),
                |_| {},
                DriveOptions {
                    resume_session: Some("x".into()),
                    ..NO_FOLLOW
                },
                None,
            )
            .await
        });
        let mut rd = BufReader::new(r).lines();
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "resume x");
        assert_eq!(rd.next_line().await.unwrap().unwrap(), "prompt p");
        tx.send(turn(true, "done")).await.unwrap();
        h.await.unwrap();
    }
}
