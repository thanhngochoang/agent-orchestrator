use std::time::Duration;

use herd_verify::*;

fn path_env() -> Vec<(String, String)> {
    vec![("PATH".into(), std::env::var("PATH").unwrap())]
}

fn cmds(c: &[&str]) -> Vec<String> {
    c.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn empty_is_none() {
    let d = tempfile::tempdir().unwrap();
    let r = run_verify(
        d.path(),
        &[],
        Duration::from_secs(5),
        &path_env(),
        d.path(),
        || false,
    )
    .await;
    assert_eq!(r.passed, None);
    assert!(r.commands.is_empty());
}

#[tokio::test]
async fn stops_at_first_failure() {
    let d = tempfile::tempdir().unwrap();
    let r = run_verify(
        d.path(),
        &cmds(&["true", "false", "true"]),
        Duration::from_secs(5),
        &path_env(),
        d.path(),
        || false,
    )
    .await;
    let st: Vec<_> = r.commands.iter().map(|c| c.status).collect();
    assert_eq!(
        st,
        [
            CommandStatus::Ok,
            CommandStatus::Fail,
            CommandStatus::Skipped
        ]
    );
    assert_eq!(r.passed, Some(false));
    assert_eq!(r.commands[1].exit_code, Some(1));
    assert_eq!(r.commands[0].log, "verify-1.log");
    assert_eq!(r.commands[2].log, "");
    assert_eq!(r.commands[2].exit_code, None);
    assert_eq!(r.commands[2].duration_ms, 0);
}

#[tokio::test]
async fn all_pass() {
    let d = tempfile::tempdir().unwrap();
    let r = run_verify(
        d.path(),
        &cmds(&["echo hi", "true"]),
        Duration::from_secs(5),
        &path_env(),
        d.path(),
        || false,
    )
    .await;
    assert_eq!(r.passed, Some(true));
    assert_eq!(
        std::fs::read_to_string(d.path().join("verify-1.log")).unwrap(),
        "hi\n"
    );
}

#[tokio::test]
async fn timeout_kills_group() {
    let d = tempfile::tempdir().unwrap();
    let w = d.path().join("w");
    std::fs::create_dir(&w).unwrap();
    // The shell records its own pid (== pgid) so the test can probe the group.
    let r = run_verify(
        &w,
        &cmds(&["echo $$ > pgid.txt; sleep 30 & sleep 30", "true"]),
        Duration::from_millis(500),
        &path_env(),
        d.path(),
        || false,
    )
    .await;
    assert_eq!(r.commands[0].status, CommandStatus::Timeout);
    assert_eq!(r.commands[1].status, CommandStatus::Skipped);
    assert_eq!(r.passed, Some(false));
    let pgid: i32 = std::fs::read_to_string(w.join("pgid.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The killed members are orphans reaped by init (or a subreaper) on its
    // own schedule; until then `kill(-pgid, 0)` still finds the zombies.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let err = loop {
        let rc = unsafe { libc::kill(-pgid, 0) };
        let err = std::io::Error::last_os_error().raw_os_error();
        if rc == -1 || std::time::Instant::now() > deadline {
            assert_eq!(rc, -1);
            break err;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(err, Some(libc::ESRCH));
}

#[tokio::test]
async fn cancel_kills_and_fails() {
    let d = tempfile::tempdir().unwrap();
    let r = run_verify(
        d.path(),
        &cmds(&["sleep 30", "true"]),
        Duration::from_secs(60),
        &path_env(),
        d.path(),
        || true,
    )
    .await;
    assert_eq!(r.commands[0].status, CommandStatus::Fail);
    assert_eq!(r.commands[1].status, CommandStatus::Skipped);
    assert_eq!(r.passed, Some(false));
}

#[tokio::test]
async fn env_is_exactly_given() {
    let d = tempfile::tempdir().unwrap();
    let mut env = path_env();
    env.push(("HERD_RUN_ID".into(), "r".into()));
    let r = run_verify(
        d.path(),
        &cmds(&["env > out.txt"]),
        Duration::from_secs(5),
        &env,
        d.path(),
        || false,
    )
    .await;
    assert_eq!(r.passed, Some(true));
    let out = std::fs::read_to_string(d.path().join("out.txt")).unwrap();
    assert!(out.contains("HERD_RUN_ID=r"));
    assert!(!out.contains("HOME="));
}

#[test]
fn report_round_trip() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("verify.json");
    let r = VerifyReport {
        passed: Some(false),
        commands: vec![CommandResult {
            command: "x".into(),
            status: CommandStatus::Timeout,
            exit_code: None,
            duration_ms: 7,
            log: "verify-1.log".into(),
        }],
        started_ms: 1,
        ended_ms: 2,
    };
    write_report(&p, &r).unwrap();
    assert_eq!(read_report(&p), Some(r));
    assert_eq!(read_report(&d.path().join("nope.json")), None);
}

#[tokio::test]
async fn background_processes_are_killed_after_each_command() {
    let d = tempfile::tempdir().unwrap();
    let late = d.path().join("late.txt");
    let r = run_verify(
        d.path(),
        &cmds(&["(sleep 1; echo late > late.txt) >/dev/null 2>&1 & true"]),
        Duration::from_secs(10),
        &path_env(),
        d.path(),
        || false,
    )
    .await;
    assert_eq!(r.passed, Some(true));
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(!late.exists(), "a verify background process kept writing");
}
