//! The `claude` adapter's part of a supervised run: how the process is
//! started, how its stream-json protocol is driven against the approval
//! broker, and what its outcome means for the run and the profile.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use herd_adapters::claude::{self, Outcome};
use herd_approvals::{Policy, StoreBroker};
use herd_core::config::ProfileConfig;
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

/// `<binary> <claude::argv>` in `worktree` with the allow-listed `env`, its
/// own process group, and all three stdio streams piped. `env` must already
/// hold `HERD_RUN_ID` and `CLAUDE_CONFIG_DIR` (and never `HERD_PROMPT`).
pub(crate) fn command(
    profile: &ProfileConfig,
    worktree: &Path,
    env: Vec<(String, String)>,
) -> Command {
    let binary = profile.binary.clone().unwrap_or_else(|| "claude".into());
    let mut cmd = Command::new(binary);
    cmd.args(claude::argv(profile.model.as_deref()))
        .current_dir(worktree)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    cmd
}

/// The `CLAUDE_CONFIG_DIR` entry for a profile's env.
pub(crate) fn config_dir_env(id: &ProfileId, profile: &ProfileConfig) -> Result<(String, String)> {
    let dir = profile
        .config_dir
        .as_ref()
        .ok_or_else(|| anyhow!("profile \"{id}\" has no config_dir"))?;
    Ok((
        "CLAUDE_CONFIG_DIR".into(),
        dir.to_string_lossy().into_owned(),
    ))
}

/// What the supervisor needs to drive one claude process.
pub(crate) struct ClaudeDriver {
    pub stdin: ChildStdin,
    pub prompt: String,
    pub policy: Policy,
    pub approval_timeout: Duration,
}

/// Runs [`claude::drive`] in its own task with a [`StoreBroker`]. Lines sent
/// to the agent are recorded as `stream = "stdin"`, broker notes as
/// `stream = "herd"`. `drive` closes stdin before it returns.
pub(crate) fn spawn_drive(
    store: &Store,
    run: &RunId,
    driver: ClaudeDriver,
    lines: mpsc::Receiver<String>,
    notes: mpsc::Receiver<String>,
    transcript: &Transcript,
) -> JoinHandle<Outcome> {
    let herd_log = transcript.clone();
    let note: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |line: &str| {
        let _ = herd_log.record("herd", line);
    });
    let broker = Arc::new(StoreBroker::new(
        store.clone(),
        run.clone(),
        driver.policy,
        driver.approval_timeout,
        note,
    ));
    let sent = transcript.clone();
    let prompt = format!("{}{}", driver.prompt, claude::PROMPT_SUFFIX);
    tokio::spawn(async move {
        claude::drive(
            &prompt,
            lines,
            driver.stdin,
            broker,
            move |line| {
                let _ = sent.record("stdin", line);
            },
            claude::DriveOptions {
                follow_up_questions: true,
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

/// How a finished claude process (not aborted) ends the run.
#[derive(Debug, PartialEq)]
pub(crate) enum Verdict {
    /// Successful result and exit 0: go on to verify.
    Verify,
    Failed(FailureKind),
}

/// - `Result{is_error: false}` with exit 0 → verify;
/// - `Result{is_error: true}` → [`claude::classify_failure`];
/// - `Result{is_error: false}` with a non-zero exit or a signal → `TaskFailed`;
/// - no result: non-zero exit or signal → `TaskFailed`, exit 0 → `Unknown`.
pub(crate) fn verdict(outcome: &Outcome, exit_code: Option<i32>) -> Verdict {
    match outcome {
        Outcome::Result(r) if r.is_error => Verdict::Failed(claude::classify_failure(r)),
        Outcome::Result(_) if exit_code == Some(0) => Verdict::Verify,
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
        Outcome::Result(r) => r.result.clone().unwrap_or_default(),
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
    use herd_adapters::claude::ResultMsg;

    fn result(is_error: bool, text: &str) -> Outcome {
        Outcome::Result(ResultMsg {
            is_error,
            subtype: "success".into(),
            result: Some(text.into()),
            session_id: None,
            terminal_reason: None,
        })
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
}
