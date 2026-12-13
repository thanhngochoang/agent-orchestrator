//! `herd profile check`: static checks of a profile's CLI and config dir.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use herd_core::config::{HerdConfig, ProfileConfig, ProfileKind};
use herd_core::ids::ProfileId;
use herd_core::request::ProfileStatus;

use crate::paths::HerdPaths;
use crate::probe::{ProbeResult, probe_profile, probe_timeout};
use crate::profile::{default_binary, kind_str};

/// Default limit for `--version` / `--help`. Not raised further: a CLI whose
/// grandchild keeps the pipes open makes `herd profile check` wait this long.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The `--version`/`--help` limit: `HERD_TEST_STATIC_PROBE_TIMEOUT_MS` if set,
/// else [`PROBE_TIMEOUT`].
fn static_probe_timeout() -> Duration {
    std::env::var("HERD_TEST_STATIC_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(PROBE_TIMEOUT, Duration::from_millis)
}

/// Runs `spawn` and retries once after a short pause when exec fails with
/// ETXTBSY (the binary was just written and another fork still holds its
/// write descriptor; seen with freshly written CLIs).
pub(crate) fn spawn_retrying<T>(
    mut spawn: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    match spawn() {
        Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
            std::thread::sleep(Duration::from_millis(100));
            spawn()
        }
        r => r,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    Ok {
        version: String,
    },
    Missing {
        binary: String,
    },
    Unsupported {
        version: String,
        missing: Vec<String>,
    },
    BadPermissions {
        dir: PathBuf,
        mode: u32,
    },
    NotConfigured {
        reason: String,
    },
}

impl CheckStatus {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }
}

/// Substrings that must appear in `<bin> --help`.
pub fn required_features(kind: ProfileKind) -> &'static [&'static str] {
    match kind {
        ProfileKind::Claude => &[
            "--input-format",
            "--output-format",
            "--permission-mode",
            "--setting-sources",
            "--strict-mcp-config",
            "--settings",
            // Hidden flag, but named in the description of `--permission-prompts` (M-1, 2.1.319).
            "--permission-prompt-tool",
        ],
        ProfileKind::Antigravity => &["acp"],
        // From the documented CLI, not yet checked against a real codex.
        ProfileKind::Codex | ProfileKind::Local => &["app-server"],
        ProfileKind::Exec => &[],
    }
}

fn is_executable_file(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Resolve a program: a path with a separator is used as-is, a bare name is searched on PATH.
fn resolve_binary(bin: &Path) -> Option<PathBuf> {
    if bin.components().count() > 1 || bin.is_absolute() {
        return is_executable_file(bin).then(|| bin.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|c| is_executable_file(c))
}

/// Run `bin arg` with a timeout; stdout, falling back to stderr when stdout is empty.
fn run_probe(bin: &Path, args: &[&str]) -> Option<String> {
    let limit = static_probe_timeout();
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_retrying(|| cmd.spawn()).ok()?;
    let mut out = child.stdout.take()?;
    let mut err = child.stderr.take()?;
    // Drain pipes on threads so a chatty CLI cannot block on a full pipe.
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    let tx_err = tx.clone();
    std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        let _ = tx.send((true, b));
    });
    std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        let _ = tx_err.send((false, b));
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // A grandchild may keep the pipes open after the child exited: wait for the
    // readers only until the overall deadline, and never join them.
    let (mut o, mut e) = (None, None);
    while o.is_none() || e.is_none() {
        let left = limit.checked_sub(start.elapsed())?;
        match rx.recv_timeout(left) {
            Ok((true, b)) => o = Some(b),
            Ok((false, b)) => e = Some(b),
            Err(_) => return None,
        }
    }
    let o = String::from_utf8_lossy(&o?).into_owned();
    Some(if o.trim().is_empty() {
        String::from_utf8_lossy(&e?).into_owned()
    } else {
        o
    })
}

fn check_dir(dir: &Path) -> Option<CheckStatus> {
    match std::fs::metadata(dir) {
        Ok(m) if m.is_dir() => {
            let mode = m.permissions().mode() & 0o777;
            (mode != 0o700).then(|| CheckStatus::BadPermissions {
                dir: dir.to_path_buf(),
                mode,
            })
        }
        _ => Some(CheckStatus::NotConfigured {
            reason: format!(
                "config dir {} is missing (run `herd profile add` / `herd profile login`)",
                dir.display()
            ),
        }),
    }
}

pub fn check_profile(_id: &ProfileId, p: &ProfileConfig) -> CheckStatus {
    if p.kind == ProfileKind::Exec {
        let Some(cmd) = p.command.first() else {
            return CheckStatus::NotConfigured {
                reason: "exec profile has an empty `command`".into(),
            };
        };
        return match resolve_binary(Path::new(cmd)) {
            Some(_) => CheckStatus::Ok {
                version: "-".into(),
            },
            None => CheckStatus::Missing {
                binary: cmd.clone(),
            },
        };
    }

    let bin = p
        .binary
        .clone()
        .or_else(|| default_binary(p.kind).map(PathBuf::from))
        .expect("non-exec kinds have a default binary");
    let Some(resolved) = resolve_binary(&bin) else {
        return CheckStatus::Missing {
            binary: bin.display().to_string(),
        };
    };

    let Some(ver_out) = run_probe(&resolved, &["--version"]) else {
        return CheckStatus::NotConfigured {
            reason: "`--version` failed or timed out".into(),
        };
    };
    let version = ver_out.lines().next().unwrap_or("").trim().to_string();

    let Some(help) = run_probe(&resolved, &["--help"]) else {
        return CheckStatus::NotConfigured {
            reason: "`--help` failed or timed out".into(),
        };
    };
    let missing: Vec<String> = required_features(p.kind)
        .iter()
        .filter(|f| !help.contains(**f))
        .map(|f| (*f).to_string())
        .collect();
    if !missing.is_empty() {
        return CheckStatus::Unsupported { version, missing };
    }

    if p.kind == ProfileKind::Antigravity && p.home.is_some() {
        let Some(acp_help) = run_probe(&resolved, &["acp", "--help"]) else {
            return CheckStatus::NotConfigured {
                reason: "`acp --help` failed or timed out".into(),
            };
        };
        let missing: Vec<String> = ["--app-data-dir", "--gemini-dir"]
            .iter()
            .filter(|f| !acp_help.contains(**f))
            .map(|f| (*f).to_string())
            .collect();
        if !missing.is_empty() {
            return CheckStatus::Unsupported { version, missing };
        }
    }

    if let Some(dir) = p.config_dir.as_ref().or(p.home.as_ref())
        && let Some(bad) = check_dir(dir)
    {
        return bad;
    }
    if p.kind == ProfileKind::Antigravity
        && let Some(home) = &p.home
    {
        for sub in ["app-data", "gemini"] {
            if let Some(bad) = check_dir(&home.join(sub)) {
                return bad;
            }
        }
    }

    if p.kind == ProfileKind::Local && (p.endpoint.is_none() || p.model.is_none()) {
        return CheckStatus::NotConfigured {
            reason: "local profile needs both `endpoint` and `model`".into(),
        };
    }
    CheckStatus::Ok { version }
}

fn describe(s: &CheckStatus) -> (String, &'static str, String) {
    // (version, status, note)
    match s {
        CheckStatus::Ok { version } => (version.clone(), "ok", String::new()),
        CheckStatus::Missing { binary } => {
            ("-".into(), "missing", format!("binary not found: {binary}"))
        }
        CheckStatus::Unsupported { version, missing } => (
            version.clone(),
            "unsupported",
            format!("missing: {}", missing.join(", ")),
        ),
        CheckStatus::BadPermissions { dir, mode } => (
            "-".into(),
            "bad-permissions",
            format!("{} has mode {mode:04o}, expected 0700", dir.display()),
        ),
        CheckStatus::NotConfigured { reason } => ("-".into(), "not-configured", reason.clone()),
    }
}

/// Why a profile's CLI cannot be started: `None` when the static check passes, else
/// `"{status}: {note}"`.
pub(crate) fn unavailable_reason(s: &CheckStatus) -> Option<String> {
    if s.is_ok() {
        return None;
    }
    let (_, status, note) = describe(s);
    Some(format!("{status}: {note}"))
}

/// Error of a run whose profile failed the static check at start-up; the
/// supervisor records `Failed(ProfileUnavailable)` and the profile status.
#[derive(Debug)]
pub(crate) struct ProfileUnavailable(pub String);

impl std::fmt::Display for ProfileUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "profile unavailable: {}", self.0)
    }
}

impl std::error::Error for ProfileUnavailable {}

/// Records `Unavailable` (with `reason`) only when the profile's current status is usable
/// now (`Ok`, an expired `Cooldown`) or already `Unavailable`. `NeedsLogin`,
/// `UnsafeAutoApprove` and an active `Cooldown` are kept: only a probe or login clears them.
pub(crate) async fn mark_unavailable(
    store: &herd_store::Store,
    id: &ProfileId,
    reason: &str,
) -> Result<()> {
    store
        .set_profile_status_if(
            id,
            false,
            &ProfileStatus::Unavailable,
            reason,
            crate::lifecycle::now_ms(),
        )
        .await?;
    Ok(())
}

/// Run the check for one profile (or all); returns the table and whether every
/// profile passed (static checks ok, and approval `verified` or `skipped`).
///
/// With `probe`, profiles of every kind but `exec` that pass the static checks also run the
/// approval probe and the outcome is recorded as the profile's status, which
/// needs the DB (created if missing). The static result alone also updates
/// the status when the DB already exists: a failing check records `unavailable` only from a
/// usable status (`ok`, an expired `cooldown`) or `unavailable`, a passing one clears an
/// earlier `unavailable`; both are single conditional writes.
pub async fn check_command(
    paths: &HerdPaths,
    only: Option<&ProfileId>,
    probe: bool,
) -> Result<(String, bool)> {
    let cfg = if paths.config.exists() {
        HerdConfig::load(&paths.config)
            .with_context(|| format!("cannot load {}", paths.config.display()))?
    } else {
        HerdConfig::default()
    };
    if let Some(id) = only
        && !cfg.profiles.contains_key(id.as_str())
    {
        bail!("unknown profile \"{id}\"");
    }
    let mut out = String::from("ID  KIND  VERSION  STATUS  NOTE  APPROVAL\n");
    let mut all_ok = true;
    let mut store = None;
    for (id, p) in &cfg.profiles {
        if only.is_some_and(|o| o.as_str() != id.as_str()) {
            continue;
        }
        let pid = ProfileId::parse(id.as_str())?;
        let s = check_profile(&pid, p);
        if store.is_none() {
            store = crate::task::open_existing_store(paths).await?;
        }
        if let Some(store) = &store {
            if let Some(reason) = unavailable_reason(&s) {
                mark_unavailable(store, &pid, &reason).await?;
            } else {
                store
                    .set_profile_status_if(
                        &pid,
                        true,
                        &ProfileStatus::Ok,
                        "",
                        crate::lifecycle::now_ms(),
                    )
                    .await?;
            }
        }
        let mut approval = "skipped".to_string();
        let mut approval_ok = true;
        if probe && p.kind != ProfileKind::Exec && s.is_ok() {
            let result = probe_profile(&pid, p, paths, probe_timeout()).await;
            let (status, reason) = match &result {
                ProbeResult::Verified => {
                    approval = "verified".into();
                    (Some(ProfileStatus::Ok), String::new())
                }
                ProbeResult::UnsafeAutoApprove => {
                    approval = "unsafe-auto-approve".into();
                    approval_ok = false;
                    (
                        Some(ProfileStatus::UnsafeAutoApprove),
                        format!(
                            "{} ran the probe command without asking herd; check the profile's \
                             approval and sandbox settings",
                            kind_str(p.kind)
                        ),
                    )
                }
                ProbeResult::NeedsLogin => {
                    approval = "needs-login".into();
                    approval_ok = false;
                    (Some(ProfileStatus::NeedsLogin), "login expired".into())
                }
                ProbeResult::Failed(why) => {
                    approval = format!("failed: {why}");
                    approval_ok = false;
                    (None, String::new())
                }
            };
            if let Some(status) = status {
                if store.is_none() {
                    store = Some(crate::task::open_store(paths).await?);
                }
                if let Some(store) = &store {
                    store
                        .set_profile_status(&pid, &status, &reason, crate::lifecycle::now_ms())
                        .await?;
                }
            }
        }
        all_ok &= s.is_ok() && approval_ok;
        let (version, status, note) = describe(&s);
        out.push_str(&format!(
            "{id}  {}  {version}  {status}  {note}  approval: {approval}\n",
            kind_str(p.kind)
        ));
    }
    out.push_str(&sandbox_lines(&cfg, only, paths));
    Ok((out, all_ok))
}

/// One line per checked profile with `sandbox = true`, in id order: whether
/// the sandbox is on (and its Landlock ABI) or why it is unavailable (incl. a
/// writable directory that overlaps the repository).
fn sandbox_lines(cfg: &HerdConfig, only: Option<&ProfileId>, paths: &HerdPaths) -> String {
    let mut out = String::new();
    let mut availability = None;
    for (id, p) in &cfg.profiles {
        if !p.sandbox || only.is_some_and(|o| o.as_str() != id.as_str()) {
            continue;
        }
        let available = availability
            .get_or_insert_with(crate::sandbox::availability)
            .clone()
            .and_then(|abi| crate::sandbox::check_profile(p, paths).map(|()| abi));
        let line = match &available {
            Ok(abi) if *abi < 3 => format!(
                "sandbox on (Landlock ABI {abi}); truncate(2) outside the allowed paths is not \
                 blocked below ABI 3"
            ),
            Ok(abi) => format!("sandbox on (Landlock ABI {abi})"),
            Err(reason) => format!("sandbox unavailable: {}", herd_core::text::sanitise(reason)),
        };
        out.push_str(&format!("{id}: {line}\n"));
    }
    out
}

#[cfg(test)]
mod spawn_tests {
    use super::spawn_retrying;

    #[test]
    fn retries_once_on_etxtbsy_only() {
        let busy = || std::io::Error::from_raw_os_error(libc::ETXTBSY);
        let mut calls = 0;
        let r = spawn_retrying(|| {
            calls += 1;
            if calls == 1 { Err(busy()) } else { Ok(calls) }
        });
        assert_eq!(r.unwrap(), 2);
        let mut calls = 0;
        let r: std::io::Result<()> = spawn_retrying(|| {
            calls += 1;
            Err(busy())
        });
        assert!(r.is_err());
        assert_eq!(calls, 2);
        let mut calls = 0;
        let r: std::io::Result<()> = spawn_retrying(|| {
            calls += 1;
            Err(std::io::Error::from_raw_os_error(libc::ENOENT))
        });
        assert!(r.is_err());
        assert_eq!(calls, 1);
    }
}
