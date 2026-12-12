//! Protocol-neutral session driver. Each agent CLI's wire format lives in a
//! [`Protocol`]; [`drive`] owns the I/O, the approval broker, end-of-turn
//! questions and note delivery.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use herd_core::request::{Ask, Broker, Decision, EXPIRED_MESSAGE, RequestKind};
use herd_core::state::FailureKind;
use herd_core::text::sanitise;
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
    /// Park-and-resume: an ask that needs the user is answered at once with
    /// [`PARK_MESSAGE`] and decided in the background; the next turn starts
    /// with the decisions. See [`drive`].
    pub park: bool,
}

/// Park mode: the immediate answer to an ask that waits for the user.
pub const PARK_MESSAGE: &str = "herd: this needs the user's decision and they are not answering right now. Do not retry it and do not work around it: end your turn now. herd will start your next turn with the decision.";

/// Park mode: first line of the message that starts the turn after parked asks.
pub const PARK_HEADER: &str = "herd: decisions on your earlier requests:";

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

/// Park mode state ([`DriveOptions::park`]).
#[derive(Default)]
struct Parking {
    /// One-shot grants: the whole [`Ask`] of each parked ask the user approved.
    grants: Vec<Ask>,
    /// Asks parked since the last resume, in ask order, with their decision
    /// once known.
    parked: Vec<(Ask, Option<Decision>)>,
    /// The broker's `decide` of each parked ask.
    decisions: JoinSet<(usize, Decision)>,
    /// Task id → index into `parked` (to place a failed task).
    ids: HashMap<tokio::task::Id, usize>,
}

impl Parking {
    /// The immediate answer to `ask`, in this order: the broker's own
    /// auto-decision; a matching one-shot grant (used up); otherwise the ask
    /// is parked (once: an ask equal (the whole [`Ask`]) to one already
    /// parked is not put to the broker again) and the answer is [`PARK_MESSAGE`].
    fn answer<B: Broker>(&mut self, ask: Ask, broker: &Arc<B>) -> Decision {
        if let Some(d) = broker.auto(&ask) {
            return d;
        }
        if let Some(i) = self.grants.iter().position(|g| *g == ask) {
            self.grants.remove(i);
            broker.note(&format!(
                "allowed by one-shot grant: {}",
                sanitise(&ask.summary)
            ));
            return Decision::Allow;
        }
        if !self.parked.iter().any(|(a, _)| *a == ask) {
            let i = self.parked.len();
            self.parked.push((ask.clone(), None));
            let broker = broker.clone();
            let h = self
                .decisions
                .spawn(async move { (i, broker.decide(ask).await) });
            self.ids.insert(h.id(), i);
        }
        Decision::Deny {
            message: PARK_MESSAGE.into(),
        }
    }

    fn all_decided(&self) -> bool {
        self.parked.iter().all(|(_, d)| d.is_some())
    }

    /// Records the next finished `decide`; `false` when none is in flight.
    async fn next_decision(&mut self) -> bool {
        let (i, d) = match self.decisions.join_next_with_id().await {
            None => return false,
            Some(Ok((_, r))) => r,
            Some(Err(e)) => {
                let Some(&i) = self.ids.get(&e.id()) else {
                    return true;
                };
                (
                    i,
                    Decision::Deny {
                        message: format!("herd internal error: {e}"),
                    },
                )
            }
        };
        if let Some(slot) = self.parked.get_mut(i) {
            slot.1 = Some(d);
        }
        true
    }

    /// The message that starts the next turn; clears the parked asks and
    /// turns each approval into a one-shot grant.
    fn resume_text(&mut self) -> String {
        let mut text = PARK_HEADER.to_string();
        for (ask, d) in self.parked.drain(..) {
            let summary = sanitise(&ask.summary);
            let line = match d {
                Some(Decision::Allow) => {
                    self.grants.push(ask);
                    format!(
                        "- {summary}: approved. Do it now; the same request will be allowed once."
                    )
                }
                Some(Decision::Deny { message }) if message == EXPIRED_MESSAGE => {
                    format!("- {summary}: no decision (timed out); do not do it.")
                }
                Some(Decision::Deny { message }) => format!("- {summary}: denied: {message}"),
                Some(Decision::Answer { text }) => format!("- {summary}: answered: {text}"),
                // Never: resumed only once all are decided.
                None => format!("- {summary}: no decision (timed out); do not do it."),
            };
            text.push('\n');
            text.push_str(&line);
        }
        self.ids.clear();
        text
    }
}

/// An event that ends what the drive is waiting for.
enum Stop {
    Turn(TurnEnd),
    Fatal(String),
}

/// Serves one event: lines are written at once (a failed write is ignored:
/// `lines` will close), asks are decided in `tasks`, so several run at once.
/// With `parking`, an ask is answered at once ([`Parking::answer`]).
async fn handle<P: Protocol, B: Broker, W: AsyncWrite + Unpin + Send + 'static>(
    ev: Event,
    out: &Out<P, W>,
    broker: &Arc<B>,
    tasks: &mut JoinSet<()>,
    parking: Option<&mut Parking>,
) -> Option<Stop> {
    match ev {
        Event::Send(line) => {
            let _ = out.send(vec![line]).await;
            None
        }
        Event::Ask { key, ask } => {
            if let Some(pk) = parking {
                let decision = pk.answer(ask, broker);
                let _ = out.send(out.call(|p| p.answer(&key, &decision))).await;
                return None;
            }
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
    let mut parking = opts.park.then(Parking::default);
    // Events decoded from a line but not handled yet.
    let mut queue: VecDeque<Event> = VecDeque::new();
    // Notes that arrived while the agent was mid-turn; sent when it goes idle.
    let mut pending_notes: Vec<String> = Vec::new();
    let outcome = 'outer: loop {
        let mut turn = loop {
            if let Some(ev) = queue.pop_front() {
                match handle(ev, &out, &broker, &mut tasks, parking.as_mut()).await {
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
        // Park: a successful turn with parked asks is followed by one that
        // starts with their decisions (and any notes), once all are decided.
        if let Some(pk) = parking.as_mut().filter(|pk| !pk.parked.is_empty())
            && turn.ok
        {
            loop {
                if let Some(ev) = queue.pop_front() {
                    match handle(ev, &out, &broker, &mut tasks, Some(&mut *pk)).await {
                        // A stray turn end: the resume below starts the next turn anyway.
                        Some(Stop::Turn(_)) => {}
                        Some(Stop::Fatal(m)) => break 'outer Outcome::ProtocolError(m),
                        None => {}
                    }
                    continue;
                }
                if pk.all_decided() {
                    break;
                }
                tokio::select! {
                    more = pk.next_decision() => if !more {
                        // Cannot happen (every undecided ask has a task); never hang.
                        break;
                    },
                    note = recv_note(&mut notes) => match note {
                        Some(n) => pending_notes.push(n),
                        None => notes = None,
                    },
                    line = lines.recv() => {
                        let Some(line) = line else { break 'outer Outcome::EndOfOutput };
                        queue.extend(out.call(|p| p.on_line(&line)));
                    }
                }
            }
            if let Some(rx) = notes.as_mut() {
                while let Ok(n) = rx.try_recv() {
                    pending_notes.push(n);
                }
            }
            let mut text = pk.resume_text();
            if !pending_notes.is_empty() {
                text = format!("{text}\n\n{}", pending_notes.join("\n\n"));
                pending_notes.clear();
            }
            if out.send(out.call(|p| p.user_message(&text))).await.is_err() {
                break Outcome::EndOfOutput;
            }
            continue;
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
                    match handle(ev, &out, &broker, &mut tasks, parking.as_mut()).await {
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
    if let Some(pk) = parking.as_mut() {
        pk.decisions.abort_all();
        while pk.decisions.join_next().await.is_some() {}
    }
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
                // `{"ask":k,"cmd":c}` asks to run `c` (default `ls`).
                let cmd = v.get("cmd").and_then(Value::as_str).unwrap_or("ls");
                Event::Ask {
                    key: k.as_str().unwrap().into(),
                    ask: Ask {
                        kind: RequestKind::Command,
                        summary: cmd.into(),
                        detail: if let Some(d) = v.get("detail") {
                            d.clone()
                        } else if cmd == "ls" {
                            json!({})
                        } else {
                            json!({"cmd": cmd})
                        },
                        command: Some(cmd.into()),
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
                Decision::Allow => "allow".to_string(),
                Decision::Deny { message } => format!("deny {message}"),
                Decision::Answer { text } => format!("answered {text}"),
            };
            vec![format!("answer {key} {d}")]
        }
        fn user_message(&mut self, text: &str) -> Vec<String> {
            // One line per message, so tests can read it with `next_line`.
            vec![format!("user {}", text.replace('\n', "|"))]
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

    // ---- park mode ----

    const APPROVED: &str = ": approved. Do it now; the same request will be allowed once.";

    /// Broker whose decisions arrive later, one per `decide` call, through `tx`.
    struct ParkBroker {
        auto: Option<Decision>,
        noted: std::sync::Mutex<Vec<String>>,
        calls: std::sync::atomic::AtomicUsize,
        decisions: tokio::sync::Mutex<mpsc::Receiver<Decision>>,
    }
    impl Broker for ParkBroker {
        async fn decide(&self, _ask: Ask) -> Decision {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.decisions.lock().await.recv().await {
                Some(d) => d,
                None => std::future::pending().await,
            }
        }
        fn auto(&self, _ask: &Ask) -> Option<Decision> {
            self.auto.clone()
        }
        fn note(&self, text: &str) {
            self.noted.lock().unwrap().push(text.into());
        }
    }

    struct Park {
        tx: mpsc::Sender<String>,
        rd: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        decide: mpsc::Sender<Decision>,
        notes: mpsc::Sender<String>,
        broker: Arc<ParkBroker>,
        h: tokio::task::JoinHandle<Outcome>,
    }

    impl Park {
        fn start(park: bool, auto: Option<Decision>) -> Park {
            let (tx, rx) = mpsc::channel(16);
            let (w, r) = tokio::io::duplex(1 << 16);
            let (dtx, drx) = mpsc::channel(16);
            let (ntx, nrx) = mpsc::channel(16);
            let broker = Arc::new(ParkBroker {
                auto,
                noted: Default::default(),
                calls: Default::default(),
                decisions: tokio::sync::Mutex::new(drx),
            });
            let b2 = broker.clone();
            let h = tokio::spawn(async move {
                drive(
                    FakeProtocol { server: false },
                    "p",
                    rx,
                    w,
                    b2,
                    |_| {},
                    DriveOptions {
                        follow_up_questions: true,
                        park,
                        ..NO_FOLLOW
                    },
                    Some(nrx),
                )
                .await
            });
            Park {
                tx,
                rd: BufReader::new(r).lines(),
                decide: dtx,
                notes: ntx,
                broker,
                h,
            }
        }
        async fn line(&mut self) -> String {
            tokio::time::timeout(std::time::Duration::from_secs(5), self.rd.next_line())
                .await
                .expect("no line from drive within 5 s")
                .unwrap()
                .unwrap()
        }
        async fn opened(mut self) -> Self {
            assert_eq!(self.line().await, "hello");
            assert_eq!(self.line().await, "prompt p");
            self
        }
        async fn emit(&self, v: Value) {
            self.tx.send(v.to_string()).await.unwrap();
        }
        async fn ask(&self, key: &str) {
            self.emit(json!({ "ask": key })).await;
        }
        fn calls(&self) -> usize {
            self.broker.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
        /// `decide` runs in its own task: waits (≤ 5 s) for `n` calls, then a
        /// little longer to catch an extra one.
        async fn expect_calls(&self, n: usize) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.calls() < n && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert_eq!(self.calls(), n);
        }
        async fn finish(self) -> Outcome {
            self.tx.send(turn(true, "done")).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), self.h)
                .await
                .expect("drive did not end")
                .unwrap()
        }
    }

    fn parked(key: &str) -> String {
        format!("answer {key} deny {PARK_MESSAGE}")
    }

    fn resumed(lines: &[String]) -> String {
        format!("user {PARK_HEADER}|{}", lines.join("|"))
    }

    #[tokio::test]
    async fn park_answers_immediately_then_resumes_with_decision() {
        let mut p = Park::start(true, None).opened().await;
        p.ask("k1").await;
        // Answered before the broker has any decision to give.
        assert_eq!(p.line().await, parked("k1"));
        p.expect_calls(1).await;
        p.tx.send(turn(true, "ok?")).await.unwrap();
        p.decide.send(Decision::Allow).await.unwrap();
        assert_eq!(p.line().await, resumed(&[format!("- ls{APPROVED}")]));
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }

    #[tokio::test]
    async fn park_grant_is_used_once() {
        let mut p = Park::start(true, None).opened().await;
        p.ask("k1").await;
        assert_eq!(p.line().await, parked("k1"));
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide.send(Decision::Allow).await.unwrap();
        assert_eq!(p.line().await, resumed(&[format!("- ls{APPROVED}")]));
        // The same ask is allowed once, without asking the broker.
        p.ask("k2").await;
        assert_eq!(p.line().await, "answer k2 allow");
        p.expect_calls(1).await;
        // A different ask is not covered by the grant.
        p.emit(json!({"ask": "k3", "cmd": "rm"})).await;
        assert_eq!(p.line().await, parked("k3"));
        // The grant is used up: the same ask again is parked.
        p.ask("k4").await;
        assert_eq!(p.line().await, parked("k4"));
        p.expect_calls(3).await;
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide
            .send(Decision::Deny {
                message: "no".into(),
            })
            .await
            .unwrap();
        p.decide
            .send(Decision::Deny {
                message: "not now".into(),
            })
            .await
            .unwrap();
        let got = p.line().await;
        // Lines follow the order of the asks, whichever decision came first.
        assert!(
            got == resumed(&["- rm: denied: no".into(), "- ls: denied: not now".into()])
                || got == resumed(&["- rm: denied: not now".into(), "- ls: denied: no".into()]),
            "{got}"
        );
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }

    #[tokio::test]
    async fn park_grant_needs_the_whole_ask_not_just_detail() {
        let mut p = Park::start(true, None).opened().await;
        p.emit(json!({"ask": "k1", "cmd": "ls", "detail": {"x": 1}}))
            .await;
        assert_eq!(p.line().await, parked("k1"));
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide.send(Decision::Allow).await.unwrap();
        assert_eq!(p.line().await, resumed(&[format!("- ls{APPROVED}")]));
        // Same detail, different command: the grant does not cover it.
        p.emit(json!({"ask": "k2", "cmd": "rm", "detail": {"x": 1}}))
            .await;
        assert_eq!(p.line().await, parked("k2"));
        // The identical ask is still allowed once.
        p.emit(json!({"ask": "k3", "cmd": "ls", "detail": {"x": 1}}))
            .await;
        assert_eq!(p.line().await, "answer k3 allow");
    }

    #[tokio::test]
    async fn park_asks_sharing_detail_are_not_deduplicated() {
        let mut p = Park::start(true, None).opened().await;
        p.emit(json!({"ask": "k1", "cmd": "ls", "detail": {"x": 1}}))
            .await;
        assert_eq!(p.line().await, parked("k1"));
        p.emit(json!({"ask": "k2", "cmd": "rm", "detail": {"x": 1}}))
            .await;
        assert_eq!(p.line().await, parked("k2"));
        p.expect_calls(2).await;
    }

    #[tokio::test]
    async fn park_grant_allow_leaves_a_note() {
        let mut p = Park::start(true, None).opened().await;
        p.ask("k1").await;
        assert_eq!(p.line().await, parked("k1"));
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide.send(Decision::Allow).await.unwrap();
        let _ = p.line().await;
        p.ask("k2").await;
        assert_eq!(p.line().await, "answer k2 allow");
        assert_eq!(
            *p.broker.noted.lock().unwrap(),
            ["allowed by one-shot grant: ls"]
        );
    }

    #[tokio::test]
    async fn park_duplicate_ask_is_not_recreated() {
        let mut p = Park::start(true, None).opened().await;
        p.ask("k1").await;
        assert_eq!(p.line().await, parked("k1"));
        p.ask("k2").await;
        assert_eq!(p.line().await, parked("k2"));
        p.expect_calls(1).await;
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide.send(Decision::Allow).await.unwrap();
        assert_eq!(p.line().await, resumed(&[format!("- ls{APPROVED}")]));
        p.expect_calls(1).await;
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }

    #[tokio::test]
    async fn park_expired_request_resumes_turn() {
        let mut p = Park::start(true, None).opened().await;
        p.ask("k1").await;
        assert_eq!(p.line().await, parked("k1"));
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide
            .send(Decision::Deny {
                message: herd_core::request::EXPIRED_MESSAGE.into(),
            })
            .await
            .unwrap();
        assert_eq!(
            p.line().await,
            resumed(&["- ls: no decision (timed out); do not do it.".into()])
        );
        // No grant: the same ask is parked again.
        p.ask("k2").await;
        assert_eq!(p.line().await, parked("k2"));
        p.expect_calls(2).await;
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide
            .send(Decision::Answer {
                text: "use ;".into(),
            })
            .await
            .unwrap();
        assert_eq!(p.line().await, resumed(&["- ls: answered: use ;".into()]));
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }

    #[tokio::test]
    async fn park_auto_approved_ask_not_parked() {
        let mut p = Park::start(true, Some(Decision::Allow)).opened().await;
        p.ask("k1").await;
        assert_eq!(p.line().await, "answer k1 allow");
        p.expect_calls(0).await;
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }

    #[tokio::test]
    async fn park_notes_join_decisions() {
        let mut p = Park::start(true, None).opened().await;
        p.ask("k1").await;
        assert_eq!(p.line().await, parked("k1"));
        p.notes.send("note one".into()).await.unwrap();
        p.tx.send(turn(true, "done")).await.unwrap();
        p.notes.send("note two".into()).await.unwrap();
        p.decide.send(Decision::Allow).await.unwrap();
        assert_eq!(
            p.line().await,
            resumed(&[
                format!("- ls{APPROVED}"),
                "".into(),
                "note one".into(),
                "".into(),
                "note two".into()
            ])
        );
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }

    #[tokio::test]
    async fn park_summary_is_sanitised() {
        let mut p = Park::start(true, None).opened().await;
        p.emit(json!({"ask": "k1", "cmd": "a\nb\u{202E}c"})).await;
        assert_eq!(p.line().await, parked("k1"));
        p.tx.send(turn(true, "done")).await.unwrap();
        p.decide.send(Decision::Allow).await.unwrap();
        assert_eq!(
            p.line().await,
            resumed(&[format!("- a\u{23CE}b\u{FFFD}c{APPROVED}")])
        );
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }

    #[tokio::test]
    async fn park_failed_turn_ends_without_waiting() {
        let mut p = Park::start(true, None).opened().await;
        p.ask("k1").await;
        assert_eq!(p.line().await, parked("k1"));
        p.tx.send(turn(false, "boom")).await.unwrap();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), p.h)
            .await
            .expect("drive waited for a parked decision after a failed turn")
            .unwrap();
        assert!(matches!(out, Outcome::Turn(t) if !t.ok));
    }

    #[tokio::test]
    async fn park_off_is_unchanged() {
        // Blocking: the broker is asked (its `auto` is not consulted by drive)
        // and the answer waits for its decision.
        let mut p = Park::start(
            false,
            Some(Decision::Deny {
                message: "x".into(),
            }),
        )
        .opened()
        .await;
        p.ask("k1").await;
        p.decide.send(Decision::Allow).await.unwrap();
        assert_eq!(p.line().await, "answer k1 allow");
        p.expect_calls(1).await;
        assert!(matches!(p.finish().await, Outcome::Turn(t) if t.ok));
    }
}
