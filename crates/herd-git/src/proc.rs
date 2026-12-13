//! Running a child process with a deadline.

use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("timed out")]
    TimedOut,
    #[error("needs terminal input")]
    NeedsTerminal,
}

/// Reads `r` to EOF on a detached thread, appending to a shared buffer so
/// partial output survives a reader that never sees EOF; `done` fires at EOF.
struct Reader {
    buf: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Reader {
    fn spawn(mut r: impl Read + Send + 'static) -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let (tx, done) = mpsc::channel();
        let shared = Arc::clone(&buf);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => shared.lock().unwrap().extend_from_slice(&chunk[..n]),
                }
            }
            let _ = tx.send(());
        });
        Self { buf, done }
    }

    /// Waits up to `grace` for EOF, then returns what was read so far.
    fn finish(self, grace: Duration) -> Vec<u8> {
        let _ = self.done.recv_timeout(grace);
        std::mem::take(&mut *self.buf.lock().unwrap())
    }
}

/// How long to wait for a pipe to reach EOF after the child is gone.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// How often (in polls of 20 ms) the whole process group is checked for a
/// stopped member; the child itself is checked on every poll.
const GROUP_CHECK_EVERY: u32 = 10;

enum Wait {
    Running,
    Exited(ExitStatus),
    Stopped,
}

/// `waitpid(pid, WNOHANG | WUNTRACED)`. The child is reaped only here (and in
/// [`kill_and_reap`]), never through std's `Child::wait`/`try_wait`, so it is
/// reaped exactly once; the `ExitStatus` is built from the raw wait status.
fn poll_child(pid: libc::pid_t) -> std::io::Result<Wait> {
    let mut status = 0;
    loop {
        // SAFETY: `pid` is our unreaped child; `status` is a valid out pointer.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) };
        if r == 0 {
            return Ok(Wait::Running);
        }
        if r == pid {
            return Ok(if libc::WIFSTOPPED(status) {
                Wait::Stopped
            } else {
                Wait::Exited(ExitStatus::from_raw(status))
            });
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// SIGKILLs process group `pgid`.
fn kill_group(pgid: libc::pid_t) {
    // SAFETY: the child led its own group (process_group(0)) and was not
    // reaped before this call, so the pgid is still ours.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

/// SIGKILLs the child's whole process group (stopped members die too), then
/// reaps the child. The child is not reaped yet, so its pid (= the group id)
/// cannot have been reused.
fn kill_and_reap(pid: libc::pid_t) {
    let mut status = 0;
    // A child someone else already reaped (ECHILD) no longer holds its pgid:
    // the number may be reused, so it must not be signalled.
    loop {
        // SAFETY: `status` is a valid out pointer; WNOHANG does not block.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid {
            // Reaped just now (it had exited): its group may still have live
            // members, and the pgid cannot be reused while they exist.
            kill_group(pid);
            return;
        }
        if r == -1 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if e.raw_os_error() == Some(libc::ECHILD) {
                return;
            }
        }
        break;
    }
    kill_group(pid);
    loop {
        // SAFETY: as above; blocking wait for our own child.
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r == pid || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// Whether any process in group `pgid` is stopped (e.g. ssh under git got
/// SIGTTIN/SIGTTOU because it opened /dev/tty from a background group).
#[cfg(target_os = "macos")]
fn group_has_stopped_member(pgid: libc::pid_t) -> bool {
    // libproc's PROC_PGRP_ONLY and the BSD `SSTOP` process state.
    const PROC_PGRP_ONLY: u32 = 2;
    const SSTOP: u32 = 4;
    let mut pids = [0 as libc::pid_t; 256];
    let size = std::mem::size_of_val(&pids) as libc::c_int;
    // SAFETY: the buffer is valid for `size` bytes.
    let n =
        unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid as u32, pids.as_mut_ptr().cast(), size) };
    if n <= 0 {
        return false;
    }
    let count = (n as usize / std::mem::size_of::<libc::pid_t>()).min(pids.len());
    pids[..count].iter().filter(|p| **p > 0).any(|&p| {
        // SAFETY: proc_bsdinfo is plain data; all-zero is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let want = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is valid for `want` bytes.
        let got = unsafe {
            libc::proc_pidinfo(
                p,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                want,
            )
        };
        got == want && info.pbi_pgid == pgid as u32 && info.pbi_status == SSTOP
    })
}

#[cfg(target_os = "linux")]
fn group_has_stopped_member(pgid: libc::pid_t) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    dir.filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        .any(|e| {
            let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
                return false;
            };
            // "pid (comm) state ppid pgrp ...": comm may contain spaces.
            let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
                return false;
            };
            let mut f = rest.split_whitespace();
            let state = f.next();
            let _ppid = f.next();
            let pgrp = f.next().and_then(|g| g.parse::<libc::pid_t>().ok());
            state == Some("T") && pgrp == Some(pgid)
        })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn group_has_stopped_member(_pgid: libc::pid_t) -> bool {
    false
}

/// Like `Command::output` (stdin null, stdout/stderr captured), but the child
/// runs in its own process group and the whole group is killed after `timeout`.
/// A child (or another member of its group) that stops, typically because it
/// tried to read the terminal from the background (an ssh passphrase or host
/// key prompt), would never finish: the group is killed and
/// [`RunError::NeedsTerminal`] returned.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Output, RunError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn()?;
    let out = Reader::spawn(child.stdout.take().expect("piped"));
    let err = Reader::spawn(child.stderr.take().expect("piped"));
    let pid = match libc::pid_t::try_from(child.id()) {
        Ok(p) => p,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunError::Io(std::io::Error::other(
                "child pid out of range",
            )));
        }
    };
    // From here on the child is reaped only through waitpid (see poll_child);
    // dropping `child` does not wait for it.
    drop(child);
    let deadline = Instant::now() + timeout;
    let mut polls: u32 = 0;
    let status = loop {
        match poll_child(pid) {
            Ok(Wait::Exited(s)) => break Ok(s),
            Ok(Wait::Running) => {}
            Ok(Wait::Stopped) => {
                kill_and_reap(pid);
                break Err(RunError::NeedsTerminal);
            }
            Err(e) => {
                kill_and_reap(pid);
                break Err(RunError::Io(e));
            }
        }
        polls = polls.wrapping_add(1);
        if polls.is_multiple_of(GROUP_CHECK_EVERY) && group_has_stopped_member(pid) {
            kill_and_reap(pid);
            break Err(RunError::NeedsTerminal);
        }
        if Instant::now() >= deadline {
            kill_and_reap(pid);
            break Err(RunError::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // A descendant that left the process group (setsid, double fork) may keep
    // a pipe open: wait a bounded time for EOF, then detach the reader and
    // return what was collected so far.
    let stdout = out.finish(PIPE_GRACE);
    let stderr = err.finish(PIPE_GRACE);
    Ok(Output {
        status: status?,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader};
    use std::process::{Command, Stdio};

    #[test]
    fn echild_does_not_signal() {
        // Leader `sh` plus a `sleep` in its group; the leader is reaped
        // elsewhere, the group lives on (stands for a reused pgid).
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30 & echo $!; wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let sleeper: libc::pid_t = line.trim().parse().unwrap();
        // SAFETY: our own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let mut status = 0;
        // SAFETY: reaping our own child, outside kill_and_reap.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);

        kill_and_reap(pid);

        // SAFETY: signal 0 only checks existence.
        let alive = unsafe { libc::kill(sleeper, 0) } == 0;
        // Clean up either way.
        unsafe { libc::kill(sleeper, libc::SIGKILL) };
        std::mem::forget(child); // already reaped by hand above
        assert!(alive, "kill_and_reap signalled the group of a reaped child");
    }

    #[test]
    fn exited_leader_still_gets_its_group_killed() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30 & echo $!"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let sleeper: libc::pid_t = line.trim().parse().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200)); // leader exits
        kill_and_reap(pid);
        std::mem::forget(child); // reaped by kill_and_reap
        let mut dead = false;
        for _ in 0..40 {
            // SAFETY: signal 0 only checks existence.
            if unsafe { libc::kill(sleeper, 0) } != 0 {
                dead = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if !dead {
            unsafe { libc::kill(sleeper, libc::SIGKILL) };
        }
        assert!(dead, "group member survived kill_and_reap");
    }
}
