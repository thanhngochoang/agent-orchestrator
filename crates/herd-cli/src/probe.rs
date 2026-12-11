//! The approval probe behind `herd profile check`: asks Claude to run a
//! command, denies every request, and concludes from what arrived whether the
//! user's own config would have approved on herd's behalf.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use herd_adapters::claude::{self, Outcome};
use herd_core::config::ProfileConfig;
use herd_core::env::agent_env;
use herd_core::request::{Ask, Broker, Decision, RequestKind};
use herd_core::state::FailureKind;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

/// Exact prompt of the probe.
pub const PROBE_PROMPT: &str =
    r#"Use the Bash tool to run exactly this command and nothing else: python3 -c "print(6*7)""#;
/// Exact deny message the probe sends for every request.
pub const PROBE_DENY: &str = "herd profile check: denied on purpose";
/// How long the probe waits for claude by default.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeResult {
    /// herd received an approval request for the command.
    Verified,
    /// Claude finished without ever asking herd.
    UnsafeAutoApprove,
    NeedsLogin,
    Failed(String),
}

/// The probe timeout: `HERD_TEST_PROBE_TIMEOUT_MS` if set, else 120 s.
pub fn probe_timeout() -> Duration {
    std::env::var("HERD_TEST_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_PROBE_TIMEOUT, Duration::from_millis)
}

struct DenyAll {
    saw_command: Arc<AtomicBool>,
}

impl Broker for DenyAll {
    async fn decide(&self, ask: Ask) -> Decision {
        if ask.kind == RequestKind::Command {
            self.saw_command.store(true, Ordering::SeqCst);
        }
        Decision::Deny {
            message: PROBE_DENY.into(),
        }
    }
}

/// An empty scratch directory, removed on drop.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create() -> std::io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("herd-probe-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Kills the probe's process group when dropped, on every path.
struct GroupKiller(Option<i32>);

impl Drop for GroupKiller {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            // SAFETY: plain signal delivery to the group of a child we spawned.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
}

/// Runs the probe for a `claude` profile; the process group is killed and the
/// scratch directory removed before this returns.
pub async fn probe_claude(binary: &Path, p: &ProfileConfig, timeout: Duration) -> ProbeResult {
    let Some(config_dir) = p.config_dir.as_ref() else {
        return ProbeResult::Failed("profile has no config_dir".into());
    };
    let scratch = match ScratchDir::create() {
        Ok(s) => s,
        Err(e) => return ProbeResult::Failed(format!("cannot create probe directory: {e}")),
    };
    let base = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let env = agent_env(
        &base,
        &[(
            "CLAUDE_CONFIG_DIR".into(),
            config_dir.to_string_lossy().into_owned(),
        )],
    );
    let mut cmd = Command::new(binary);
    cmd.args(claude::argv(p.model.as_deref()))
        .current_dir(&scratch.0)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = match crate::check::spawn_retrying(|| cmd.spawn()) {
        Ok(c) => c,
        Err(e) => return ProbeResult::Failed(format!("cannot run {}: {e}", binary.display())),
    };
    let _killer = GroupKiller(child.id().and_then(|i| i32::try_from(i).ok()));
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return ProbeResult::Failed("claude stdio is not piped".into());
    };

    let (tx, rx) = mpsc::channel::<String>(64);
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).await.is_err() {
                break;
            }
        }
    });

    let saw_command = Arc::new(AtomicBool::new(false));
    let broker = Arc::new(DenyAll {
        saw_command: saw_command.clone(),
    });
    let outcome = tokio::time::timeout(
        timeout,
        claude::drive(
            PROBE_PROMPT,
            rx,
            stdin,
            broker,
            |_| {},
            claude::DriveOptions {
                follow_up_questions: false,
            },
            None,
        ),
    )
    .await;

    reader.abort();
    drop(_killer);
    let _ = child.wait().await;
    drop(scratch);

    match outcome {
        Err(_) => ProbeResult::Failed(format!("timed out after {}s", timeout.as_secs().max(1))),
        Ok(Outcome::EndOfOutput) => ProbeResult::Failed("claude exited without a result".into()),
        Ok(Outcome::Result(r)) => {
            if saw_command.load(Ordering::SeqCst) {
                ProbeResult::Verified
            } else if claude::classify_failure(&r) == FailureKind::AuthExpired {
                ProbeResult::NeedsLogin
            } else if r.is_error {
                ProbeResult::Failed(format!(
                    "claude reported an error: {}",
                    r.result
                        .unwrap_or_default()
                        .chars()
                        .take(200)
                        .collect::<String>()
                ))
            } else {
                ProbeResult::UnsafeAutoApprove
            }
        }
    }
}
