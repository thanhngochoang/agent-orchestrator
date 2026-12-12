//! The agent adapter's part of a supervised run: how the process is started,
//! how its protocol is driven against the approval broker, and what its
//! outcome means for the run and the profile.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use herd_adapters::acp::{self, AcpProtocol};
use herd_adapters::classify;
use herd_adapters::claude::{self, ClaudeProtocol};
use herd_adapters::codex::{self, CodexProtocol};
use herd_adapters::session::{self, DriveOptions, Outcome, Protocol};
use herd_approvals::{Policy, StoreBroker};
use herd_core::config::{ProfileConfig, ProfileKind};
use herd_core::ids::{ProfileId, RunId};
use herd_core::request::ProfileStatus;
use herd_core::state::FailureKind;
use herd_store::Store;
use tokio::process::{ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::supervisor::{SupLog, Transcript, now_ms};

/// How long a missing `retry_after` cools a quota-exhausted profile down.
const DEFAULT_COOLDOWN_SECS: u64 = 3600;

/// The command of a driven (non-`exec`) profile: `<binary> <argv>` in
/// `worktree` with the allow-listed `env`, its own process group, and all
/// three stdio streams piped. `env` must already hold `HERD_RUN_ID` and the
/// [`profile_env`] entries (and never `HERD_PROMPT`).
///
/// - claude: `claude <claude::argv>` (`--resume <resume>` when given);
/// - antigravity: `agy acp` (plus `--app-data-dir`/`--gemini-dir` under the profile's `home`);
/// - codex and local: `codex app-server`.
pub(crate) fn command(
    profile: &ProfileConfig,
    worktree: &Path,
    env: Vec<(String, String)>,
    resume: Option<&str>,
) -> Command {
    let (default_bin, args) = match profile.kind {
        ProfileKind::Claude => ("claude", claude::argv(profile.model.as_deref(), resume)),
        ProfileKind::Antigravity => ("agy", acp::argv(profile.home.as_deref())),
        ProfileKind::Codex | ProfileKind::Local => ("codex", codex::argv()),
        k => unreachable!("no command for kind {k:?}: checked by start_agent"),
    };
    let binary = profile.binary.clone().unwrap_or_else(|| default_bin.into());
    let mut cmd = Command::new(binary);
    cmd.args(args)
        .current_dir(worktree)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    cmd
}

/// The profile-specific env of a driven profile (claude: `CLAUDE_CONFIG_DIR`;
/// codex and local: `CODEX_HOME`; antigravity: nothing, its isolation is
/// argv flags).
pub(crate) fn profile_env(
    id: &ProfileId,
    profile: &ProfileConfig,
) -> Result<Vec<(String, String)>> {
    match profile.kind {
        ProfileKind::Claude => {
            let dir = profile
                .config_dir
                .as_ref()
                .ok_or_else(|| anyhow!("profile \"{id}\" has no config_dir"))?;
            Ok(vec![(
                "CLAUDE_CONFIG_DIR".into(),
                dir.to_string_lossy().into_owned(),
            )])
        }
        ProfileKind::Codex | ProfileKind::Local => {
            let home = profile
                .home
                .as_ref()
                .ok_or_else(|| anyhow!("profile \"{id}\" has no home"))?;
            Ok(vec![(
                "CODEX_HOME".into(),
                home.to_string_lossy().into_owned(),
            )])
        }
        ProfileKind::Antigravity | ProfileKind::Exec => Ok(Vec::new()),
    }
}

/// herd's MCP server for one agy run. The token lives only inside `server`
/// (and the store); never print or log it.
pub(crate) struct McpSetup {
    /// The `session/new` entry ([`acp::mcp_server`]).
    pub server: serde_json::Value,
    /// `herd-<nonce>`.
    pub name: String,
}

/// What the supervisor needs to drive one agent process.
pub(crate) struct AgentDriver {
    pub kind: ProfileKind,
    pub stdin: ChildStdin,
    pub prompt: String,
    pub policy: Policy,
    pub approval_timeout: Duration,
    /// Set for antigravity runs.
    pub mcp: Option<McpSetup>,
    /// The profile's `model` (codex/local send it in `thread/start`).
    pub model: Option<String>,
    /// The CLI session to continue (a resumed run); `None` opens a new one.
    pub resume_session: Option<String>,
    /// Park-and-resume (`blocking_approval = false`).
    pub park: bool,
}

/// Runs [`session::drive`] with the kind's protocol in its own task with a
/// [`StoreBroker`]. Lines sent to the agent are recorded (redacted) as
/// `stream = "stdin"`, broker notes as `stream = "herd"`. `drive` closes stdin
/// before it returns.
pub(crate) fn spawn_drive(
    store: &Store,
    run: &RunId,
    driver: AgentDriver,
    lines: mpsc::Receiver<String>,
    notes: mpsc::Receiver<String>,
    transcript: &Transcript,
) -> JoinHandle<Outcome> {
    let herd_log = transcript.clone();
    let note: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |line: &str| {
        let _ = herd_log.record("herd", line);
    });
    let AgentDriver {
        kind,
        stdin,
        prompt,
        policy,
        approval_timeout,
        mcp,
        model,
        resume_session,
        park,
    } = driver;
    let worktree = policy.worktree.clone();
    let broker = Arc::new(StoreBroker::new(
        store.clone(),
        run.clone(),
        policy,
        approval_timeout,
        note,
    ));
    match (kind, mcp) {
        (ProfileKind::Claude, _) => spawn_protocol(
            kind,
            ClaudeProtocol::new(),
            format!("{prompt}{}", claude::PROMPT_SUFFIX),
            stdin,
            broker,
            lines,
            notes,
            transcript,
            resume_session,
            park,
        ),
        (ProfileKind::Antigravity, Some(mcp)) => spawn_protocol(
            kind,
            AcpProtocol::new(worktree, mcp.server, mcp.name),
            format!("{prompt}{}", acp::PROMPT_SUFFIX),
            stdin,
            broker,
            lines,
            notes,
            transcript,
            resume_session,
            park,
        ),
        (ProfileKind::Codex | ProfileKind::Local, _) => spawn_protocol(
            kind,
            CodexProtocol::new(worktree, model),
            format!("{prompt}{}", codex::PROMPT_SUFFIX),
            stdin,
            broker,
            lines,
            notes,
            transcript,
            resume_session,
            park,
        ),
        (k, _) => unreachable!("no protocol for kind {k:?}: checked by start_agent"),
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_protocol<P: Protocol>(
    kind: ProfileKind,
    proto: P,
    prompt: String,
    stdin: ChildStdin,
    broker: Arc<StoreBroker>,
    lines: mpsc::Receiver<String>,
    notes: mpsc::Receiver<String>,
    transcript: &Transcript,
    resume_session: Option<String>,
    park: bool,
) -> JoinHandle<Outcome> {
    // The supervisor's verdict uses the kind; it must agree with the protocol.
    debug_assert_eq!(kind.is_server(), proto.is_server(), "{kind:?}");
    let sent = transcript.clone();
    tokio::spawn(async move {
        session::drive(
            proto,
            &prompt,
            lines,
            stdin,
            broker,
            move |line| {
                let _ = sent.record("stdin", line);
            },
            DriveOptions {
                follow_up_questions: true,
                resume_session,
                park,
            },
            Some(notes),
        )
        .await
    })
}

/// How often the notes of a run are looked up.
const NOTE_POLL: Duration = Duration::from_millis(500);

/// Feeds the undelivered notes of `run` (from `herd answer --all`) to `tx`, in
/// id order, and marks each delivered once the channel took it. Ends when the
/// channel is closed (drive finished); store errors are logged and retried.
/// No database transaction is held across a send.
pub(crate) fn spawn_note_poller(
    store: Store,
    run: RunId,
    tx: mpsc::Sender<String>,
    log: SupLog,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match store.undelivered_notes(&run).await {
                Ok(notes) => {
                    for (id, text) in notes {
                        if tx.send(text).await.is_err() {
                            return;
                        }
                        if let Err(e) = store.mark_note_delivered(id, now_ms()).await {
                            log.line(format_args!("cannot mark note {id} delivered: {e}"));
                        }
                    }
                }
                Err(e) => log.line(format_args!("cannot read notes: {e}")),
            }
            tokio::time::sleep(NOTE_POLL).await;
        }
    })
}

/// How a finished driven process (not aborted) ends the run.
#[derive(Debug, PartialEq)]
pub(crate) enum Verdict {
    /// Successful turn and exit 0 (any exit for a server): go on to verify.
    Verify,
    Failed(FailureKind),
}

/// - a turn that is not `ok` → its `failure` (default `TaskFailed`);
/// - an `ok` turn with exit 0, or any exit when `server` → verify;
/// - an `ok` turn with a non-zero exit or a signal → `TaskFailed`;
/// - a protocol error → [`classify::from_message`] of its message;
/// - no turn end: non-zero exit or signal → `TaskFailed`, exit 0 → `Unknown`.
pub(crate) fn verdict(outcome: &Outcome, exit_code: Option<i32>, server: bool) -> Verdict {
    match outcome {
        Outcome::Turn(t) if !t.ok => {
            Verdict::Failed(t.failure.clone().unwrap_or(FailureKind::TaskFailed))
        }
        Outcome::Turn(_) if server || exit_code == Some(0) => Verdict::Verify,
        Outcome::ProtocolError(msg) => Verdict::Failed(classify::from_message(msg)),
        Outcome::EndOfOutput if exit_code == Some(0) => Verdict::Failed(FailureKind::Unknown),
        _ => Verdict::Failed(FailureKind::TaskFailed),
    }
}

/// Records what a failure says about the profile itself: expired login →
/// `NeedsLogin`; exhausted quota → `Cooldown` for `retry_after` (default 1 h).
pub(crate) async fn mark_profile(
    store: &Store,
    profile: &ProfileId,
    kind: &FailureKind,
    outcome: &Outcome,
    log: &SupLog,
) {
    let now = now_ms();
    let status = match kind {
        FailureKind::AuthExpired => ProfileStatus::NeedsLogin,
        FailureKind::QuotaExhausted { retry_after_secs } => {
            let secs = retry_after_secs.unwrap_or(DEFAULT_COOLDOWN_SECS);
            let ms = i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX);
            ProfileStatus::Cooldown {
                until_ms: now.saturating_add(ms),
            }
        }
        _ => return,
    };
    let reason = match outcome {
        Outcome::Turn(t) => t.text.clone().unwrap_or_default(),
        Outcome::ProtocolError(msg) => msg.clone(),
        Outcome::EndOfOutput => String::new(),
    };
    let reason: String = reason.chars().take(500).collect();
    log.line(format_args!("profile {profile} is now {}", status.as_str()));
    if let Err(e) = store
        .set_profile_status(profile, &status, &reason, now)
        .await
    {
        log.line(format_args!("cannot record profile status: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use herd_adapters::claude::{ResultMsg, turn_end};

    fn result(is_error: bool, text: &str) -> Outcome {
        Outcome::Turn(turn_end(&ResultMsg {
            is_error,
            subtype: "success".into(),
            result: Some(text.into()),
            session_id: None,
            terminal_reason: None,
        }))
    }

    fn verdict(outcome: &Outcome, exit_code: Option<i32>) -> Verdict {
        super::verdict(outcome, exit_code, false)
    }

    #[test]
    fn verdict_rules() {
        assert_eq!(verdict(&result(false, "ok"), Some(0)), Verdict::Verify);
        assert_eq!(
            verdict(&result(false, "ok"), None),
            Verdict::Failed(FailureKind::TaskFailed)
        );
        assert_eq!(
            verdict(&result(true, "Failed to authenticate"), Some(0)),
            Verdict::Failed(FailureKind::AuthExpired)
        );
        assert_eq!(
            verdict(&Outcome::EndOfOutput, Some(0)),
            Verdict::Failed(FailureKind::Unknown)
        );
        assert_eq!(
            verdict(&Outcome::EndOfOutput, Some(2)),
            Verdict::Failed(FailureKind::TaskFailed)
        );
        assert_eq!(
            verdict(&Outcome::EndOfOutput, None),
            Verdict::Failed(FailureKind::TaskFailed)
        );
    }

    #[test]
    fn verdict_server_and_protocol_error() {
        let ok = result(false, "ok");
        assert_eq!(super::verdict(&ok, None, true), Verdict::Verify);
        assert_eq!(super::verdict(&ok, Some(1), true), Verdict::Verify);
        let failed = Outcome::Turn(session::TurnEnd {
            ok: false,
            text: None,
            failure: None,
        });
        assert_eq!(
            super::verdict(&failed, Some(0), true),
            Verdict::Failed(FailureKind::TaskFailed)
        );
        assert_eq!(
            super::verdict(&Outcome::ProtocolError("HTTP 429".into()), Some(0), true),
            Verdict::Failed(FailureKind::QuotaExhausted {
                retry_after_secs: None
            })
        );
        assert_eq!(
            super::verdict(&Outcome::ProtocolError("bad handshake".into()), None, false),
            Verdict::Failed(FailureKind::TaskFailed)
        );
        assert_eq!(
            super::verdict(&Outcome::EndOfOutput, Some(0), true),
            Verdict::Failed(FailureKind::Unknown)
        );
    }
}
