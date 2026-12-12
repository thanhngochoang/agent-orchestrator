use std::process::Command;
use std::time::{Duration, Instant};

use herd_git::proc::{RunError, output_with_timeout};

#[test]
fn fast_command_returns_output() {
    let mut c = Command::new("sh");
    c.args(["-c", "printf hi; printf err >&2; exit 3"]);
    let o = output_with_timeout(&mut c, Duration::from_secs(5)).unwrap();
    assert_eq!(o.stdout, b"hi");
    assert_eq!(o.stderr, b"err");
    assert_eq!(o.status.code(), Some(3));
}

#[test]
fn timeout_kills_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut c = Command::new("sh");
    c.args([
        "-c",
        &format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
    ]);
    let start = Instant::now();
    let r = output_with_timeout(&mut c, Duration::from_millis(300));
    assert!(matches!(r, Err(RunError::TimedOut)));
    assert!(start.elapsed() < Duration::from_secs(3));
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        // SAFETY: signal 0 only checks existence.
        if unsafe { libc::kill(pid, 0) } != 0 {
            break;
        }
        assert!(Instant::now() < deadline, "child {pid} still alive");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn large_output_does_not_deadlock() {
    let mut c = Command::new("sh");
    c.args(["-c", "head -c 1000000 /dev/zero"]);
    let o = output_with_timeout(&mut c, Duration::from_secs(10)).unwrap();
    assert_eq!(o.stdout.len(), 1_000_000);
}

/// A shell snippet that sleeps 30 s in its own session, or None if no tool.
fn detached_sleep() -> Option<&'static str> {
    let has = |b: &str| Command::new(b).arg("--version").output().is_ok();
    if has("python3") {
        Some("python3 -c 'import os,time; os.setsid(); time.sleep(30)'")
    } else if has("perl") {
        Some("perl -e 'use POSIX; setsid(); sleep 30'")
    } else {
        None
    }
}

#[test]
fn detached_descendant_does_not_hang_normal_exit() {
    let Some(d) = detached_sleep() else { return };
    let mut c = Command::new("sh");
    c.args(["-c", &format!("({d}) & echo started")]);
    let start = Instant::now();
    let o = output_with_timeout(&mut c, Duration::from_secs(10)).unwrap();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(o.stdout, b"started\n");
}

#[test]
fn detached_descendant_does_not_hang_timeout() {
    let Some(d) = detached_sleep() else { return };
    let mut c = Command::new("sh");
    c.args(["-c", &format!("({d}) & sleep 30")]);
    let start = Instant::now();
    let r = output_with_timeout(&mut c, Duration::from_millis(300));
    assert!(matches!(r, Err(RunError::TimedOut)));
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[test]
fn signalled_child_reports_signal() {
    use std::os::unix::process::ExitStatusExt;
    let mut c = Command::new("sh");
    c.args(["-c", "kill -TERM $$"]);
    let o = output_with_timeout(&mut c, Duration::from_secs(5)).unwrap();
    assert_eq!(o.status.signal(), Some(libc::SIGTERM));
    assert_eq!(o.status.code(), None);
}

#[test]
fn stopped_child_needs_terminal() {
    let mut c = Command::new("sh");
    c.args(["-c", "kill -STOP $$"]);
    let start = Instant::now();
    let r = output_with_timeout(&mut c, Duration::from_secs(30));
    assert!(matches!(r, Err(RunError::NeedsTerminal)), "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(2));
}

/// Like ssh under git: a grandchild stops while its parent waits for it.
#[test]
fn stopped_descendant_needs_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut c = Command::new("sh");
    c.args([
        "-c",
        &format!(
            "sh -c 'echo $$ > {}; kill -STOP $$'; echo resumed",
            pidfile.display()
        ),
    ]);
    let start = Instant::now();
    let r = output_with_timeout(&mut c, Duration::from_secs(30));
    assert!(matches!(r, Err(RunError::NeedsTerminal)), "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(3));
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    // SAFETY: signal 0 only checks existence.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "stopped child {pid} still alive");
        std::thread::sleep(Duration::from_millis(50));
    }
}
