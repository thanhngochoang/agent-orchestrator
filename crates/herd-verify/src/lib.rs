//! Runs the `[verify].commands` of a run inside its worktree.

use std::fs::File;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub command: String,
    pub status: CommandStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// Log file name relative to `out_dir`; empty for skipped commands.
    pub log: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandStatus {
    Ok,
    Fail,
    Timeout,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    /// `None` when there were no commands.
    pub passed: Option<bool>,
    pub commands: Vec<CommandResult>,
    pub started_ms: i64,
    pub ended_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// SIGKILL process group `pgid` (the command's own group).
fn killpg(pgid: Option<u32>) {
    if let Some(pid) = pgid {
        // SAFETY: plain syscall; the group was created for this command only.
        unsafe {
            libc::killpg(pid as i32, libc::SIGKILL);
        }
    }
}

/// SIGKILL the whole process group, then reap the child.
async fn kill_group(child: &mut tokio::process::Child, pgid: Option<u32>) {
    killpg(pgid);
    let _ = child.wait().await;
}

/// Run `commands` one by one with `sh -c` in `worktree`, using exactly `env`.
/// `timeout` is the total budget for all commands; `cancel` is polled about
/// once per second while a command runs.
pub async fn run_verify(
    worktree: &Path,
    commands: &[String],
    timeout: Duration,
    env: &[(String, String)],
    out_dir: &Path,
    cancel: impl Fn() -> bool + Send,
) -> VerifyReport {
    let started_ms = now_ms();
    let deadline = Instant::now() + timeout;
    let mut results: Vec<CommandResult> = Vec::with_capacity(commands.len());
    let mut stopped = false;

    for (i, cmd) in commands.iter().enumerate() {
        if stopped {
            results.push(CommandResult {
                command: cmd.clone(),
                status: CommandStatus::Skipped,
                exit_code: None,
                duration_ms: 0,
                log: String::new(),
            });
            continue;
        }
        let log = format!("verify-{}.log", i + 1);
        let t0 = Instant::now();
        let (status, exit_code) =
            run_one(worktree, cmd, env, &out_dir.join(&log), deadline, &cancel).await;
        if status != CommandStatus::Ok {
            stopped = true;
        }
        results.push(CommandResult {
            command: cmd.clone(),
            status,
            exit_code,
            duration_ms: t0.elapsed().as_millis() as u64,
            log,
        });
    }

    let passed = if results.is_empty() {
        None
    } else {
        Some(results.iter().all(|c| c.status == CommandStatus::Ok))
    };
    VerifyReport {
        passed,
        commands: results,
        started_ms,
        ended_ms: now_ms(),
    }
}

async fn run_one(
    worktree: &Path,
    cmd: &str,
    env: &[(String, String)],
    log_path: &Path,
    deadline: Instant,
    cancel: &(impl Fn() -> bool + Send),
) -> (CommandStatus, Option<i32>) {
    let Ok(out) = File::create(log_path) else {
        return (CommandStatus::Fail, None);
    };
    let Ok(err) = out.try_clone() else {
        return (CommandStatus::Fail, None);
    };
    let spawned = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(worktree)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::write(log_path, format!("failed to spawn: {e}\n"));
            return (CommandStatus::Fail, None);
        }
    };

    // The group id (== the shell's pid): kept, since `child.id()` is gone once reaped.
    let pgid = child.id();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let timeout_at = tokio::time::Instant::from_std(deadline);
    loop {
        tokio::select! {
            r = child.wait() => {
                // Whatever the command left running in its group (success too)
                // must not keep writing into the worktree.
                killpg(pgid);
                return match r {
                    Ok(s) if s.success() => (CommandStatus::Ok, s.code()),
                    Ok(s) => (CommandStatus::Fail, s.code()),
                    Err(_) => (CommandStatus::Fail, None),
                };
            }
            _ = tokio::time::sleep_until(timeout_at) => {
                kill_group(&mut child, pgid).await;
                return (CommandStatus::Timeout, None);
            }
            _ = tick.tick() => {
                if cancel() {
                    kill_group(&mut child, pgid).await;
                    return (CommandStatus::Fail, None);
                }
            }
        }
    }
}

pub fn write_report(path: &Path, r: &VerifyReport) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(r).map_err(std::io::Error::other)?;
    std::fs::write(path, json)
}

pub fn read_report(path: &Path) -> Option<VerifyReport> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
