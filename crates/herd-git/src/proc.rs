//! Running a child process with a deadline.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("timed out")]
    TimedOut,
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

fn kill_group(child: &mut Child) {
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: the child leads its own group (process_group(0)).
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Like `Command::output` (stdin null, stdout/stderr captured), but the child
/// runs in its own process group and the whole group is killed after `timeout`.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Output, RunError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn()?;
    let out = Reader::spawn(child.stdout.take().expect("piped"));
    let err = Reader::spawn(child.stderr.take().expect("piped"));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) => {}
            Err(e) => {
                kill_group(&mut child);
                break Err(RunError::Io(e));
            }
        }
        if Instant::now() >= deadline {
            kill_group(&mut child);
            timed_out = true;
            break Err(RunError::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // A descendant that left the process group (setsid, double fork) may keep
    // a pipe open: wait a bounded time for EOF, then detach the reader and
    // return what was collected so far.
    let stdout = out.finish(PIPE_GRACE);
    let stderr = err.finish(PIPE_GRACE);
    if timed_out {
        return Err(RunError::TimedOut);
    }
    Ok(Output {
        status: status?,
        stdout,
        stderr,
    })
}
