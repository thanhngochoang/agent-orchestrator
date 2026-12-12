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
