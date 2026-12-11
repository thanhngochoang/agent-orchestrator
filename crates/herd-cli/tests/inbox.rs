mod common;

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::{TestEnv, now_ms, pid, tid};
use herd_cli::inbox::{Verdict, decide, format_request, guard, untruncated_summary};
use herd_core::request::{Ask, RequestKind, RequestState};
use herd_store::{RequestRecord, Store};

fn ask(kind: RequestKind, summary: &str) -> Ask {
    Ask {
        kind,
        summary: summary.to_string(),
        detail: serde_json::json!({}),
        command: None,
        paths: vec![],
    }
}

/// Creates a run and one request of `kind` in a fresh store; returns the request id.
async fn one_request(env: &TestEnv, kind: RequestKind) -> (Store, i64) {
    let run = env.new_run("claude").await;
    let store = env.store().await;
    let id = store
        .create_request(&run, &ask(kind, "do it"), now_ms())
        .await
        .unwrap();
    (store, id)
}

/// Kills and reaps the child even when an assertion panics.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn guard_rules() {
    let e = guard(true, true).unwrap_err().to_string();
    assert!(e.contains("HERD_RUN_ID"), "{e}");
    let e = guard(false, false).unwrap_err().to_string();
    assert!(e.contains("terminal"), "{e}");
    assert!(guard(false, true).is_ok());
}

#[tokio::test]
async fn decide_rules() {
    let env = TestEnv::new();
    let (store, q) = one_request(&env, RequestKind::Question).await;
    let e = decide(&store, q, Verdict::Approve, now_ms())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(e, format!("request #{q} is a question; use herd answer"));

    let run = env.new_run("claude").await;
    let c = store
        .create_request(&run, &ask(RequestKind::Command, "ls"), now_ms())
        .await
        .unwrap();
    let e = decide(&store, c, Verdict::Answer("x".into()), now_ms())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        e,
        format!("request #{c} is a command; use herd approve/deny")
    );

    decide(&store, c, Verdict::Approve, now_ms()).await.unwrap();
    assert_eq!(
        store.get_request(c).await.unwrap().unwrap().state,
        RequestState::Approved
    );
    let e = decide(&store, c, Verdict::Approve, now_ms())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(e, format!("request #{c} is already approved"));

    // answer and deny record their text
    decide(&store, q, Verdict::Answer("blue".into()), now_ms())
        .await
        .unwrap();
    let r = store.get_request(q).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.answer.as_deref()),
        (RequestState::Answered, Some("blue"))
    );
    let d = store
        .create_request(&run, &ask(RequestKind::Permission, "p"), now_ms())
        .await
        .unwrap();
    decide(&store, d, Verdict::Deny(Some("no".into())), now_ms())
        .await
        .unwrap();
    let r = store.get_request(d).await.unwrap().unwrap();
    assert_eq!(
        (r.state, r.answer.as_deref()),
        (RequestState::Denied, Some("no"))
    );

    // expired request cannot be approved
    let x = store
        .create_request(&run, &ask(RequestKind::Command, "x"), now_ms())
        .await
        .unwrap();
    assert!(
        store
            .decide_request(x, RequestState::Expired, None, now_ms())
            .await
            .unwrap()
    );
    let e = decide(&store, x, Verdict::Approve, now_ms())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(e, format!("request #{x} is already expired"));

    let e = decide(&store, 999, Verdict::Approve, now_ms())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(e, "no such request #999");
}

#[tokio::test]
async fn format_truncates_and_flattens() {
    let rec = |summary: String| RequestRecord {
        id: 7,
        run: herd_core::ids::RunId::parse("task-1-claude").unwrap(),
        kind: RequestKind::Command,
        summary,
        detail: serde_json::json!({}),
        state: RequestState::Pending,
        answer: None,
        created_ms: 0,
        decided_ms: None,
    };
    let line = format_request(&rec("ls\n-la".into()), &tid(1), &pid("claude"));
    assert_eq!(line, "#7  task-1  claude  COMMAND  ls⏎-la");
    let prefix = "#7  task-1  claude  COMMAND  ";
    let line = format_request(&rec("a".repeat(300)), &tid(1), &pid("claude"));
    assert_eq!(line, format!("{prefix}{}…", "a".repeat(120)));
    // exactly at the limit: nothing hidden, no marker
    let line = format_request(&rec("a".repeat(120)), &tid(1), &pid("claude"));
    assert_eq!(line, format!("{prefix}{}", "a".repeat(120)));
    let line = format_request(&rec("short".into()), &tid(1), &pid("claude"));
    assert_eq!(line, format!("{prefix}short"));
}

#[test]
fn format_neutralises_control_characters() {
    let rec = |summary: &str| RequestRecord {
        id: 7,
        run: herd_core::ids::RunId::parse("task-1-claude").unwrap(),
        kind: RequestKind::Command,
        summary: summary.to_string(),
        detail: serde_json::json!({}),
        state: RequestState::Pending,
        answer: None,
        created_ms: 0,
        decided_ms: None,
    };
    let prefix = "#7  task-1  claude  COMMAND  ";
    let f = |s: &str| format_request(&rec(s), &tid(1), &pid("claude"));
    assert_eq!(f("safe\rrm -rf /"), format!("{prefix}safe\u{FFFD}rm -rf /"));
    assert_eq!(f("a\tb"), format!("{prefix}a\u{FFFD}b"));
    assert_eq!(f("x\x1b[2Ky"), format!("{prefix}x\u{FFFD}[2Ky"));
    // sanitising happens before truncating, so the count is in visible chars
    let line = f(&"\r".repeat(130));
    assert_eq!(line, format!("{prefix}{}…", "\u{FFFD}".repeat(120)));
    assert!(!line.chars().any(|c| c.is_control()));
    // Unicode format characters (bidi overrides, zero-width) and line/paragraph
    // separators could reorder or hide text too.
    for c in [
        '\u{00AD}',
        '\u{200B}',
        '\u{200F}',
        '\u{202A}',
        '\u{202E}',
        '\u{2060}',
        '\u{2064}',
        '\u{2066}',
        '\u{2069}',
        '\u{FEFF}',
        '\u{2028}',
        '\u{2029}',
        '\u{E0041}',
    ] {
        assert_eq!(
            f(&format!("a{c}b")),
            format!("{prefix}a\u{FFFD}b"),
            "U+{:04X}",
            c as u32
        );
    }
}

#[test]
fn untruncated_summary_only_when_cut() {
    let rec = |summary: String| RequestRecord {
        id: 7,
        run: herd_core::ids::RunId::parse("task-1-claude").unwrap(),
        kind: RequestKind::Command,
        summary,
        detail: serde_json::json!({}),
        state: RequestState::Pending,
        answer: None,
        created_ms: 0,
        decided_ms: None,
    };
    assert_eq!(untruncated_summary(&rec("a".repeat(120))), None);
    let long = format!("{}\u{202E}\nend", "a".repeat(130));
    assert_eq!(
        untruncated_summary(&rec(long)),
        Some(format!("{}\u{FFFD}⏎end", "a".repeat(130)))
    );
}

#[tokio::test]
async fn show_prints_full_sanitised_request() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    let store = env.store().await;
    let summary = format!("{} rm\x1b[2J -rf \u{202E}x", "a".repeat(200));
    let a = Ask {
        kind: RequestKind::Command,
        summary: summary.clone(),
        detail: serde_json::json!({"command": "rm\u{202E} -rf", "nested": {"k\u{200B}": ["x\ny"]}}),
        command: Some("rm -rf".into()),
        paths: vec![],
    };
    let id = store.create_request(&run, &a, now_ms()).await.unwrap();
    let out = env.herd(["show", &id.to_string()]).assert().success();
    let out = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(out.contains("kind:    COMMAND\n"), "{out}");
    assert!(out.contains("run:     task-1-claude\n"), "{out}");
    assert!(out.contains("state:   pending\n"), "{out}");
    let full = format!("{} rm\u{FFFD}[2J -rf \u{FFFD}x", "a".repeat(200));
    assert!(out.contains(&format!("summary: {full}\n")), "{out}");
    assert!(out.contains("\"command\": \"rm\u{FFFD} -rf\""), "{out}");
    assert!(out.contains("\"k\u{FFFD}\""), "{out}");
    assert!(out.contains("\"x⏎y\""), "{out}");
    assert!(
        !out.chars()
            .any(|c| c == '\u{1b}' || c == '\u{202E}' || c == '\u{200B}')
    );
    env.herd(["show", "999"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("no such request #999"));
}

#[test]
fn show_on_empty_repo_creates_no_state() {
    let env = TestEnv::new();
    env.herd(["show", "1"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("no such request #1"));
    assert!(!env.paths.herd_dir.exists());
}

#[test]
fn cli_refuses_inside_agent_and_without_tty() {
    let env = TestEnv::new();
    env.herd(["approve", "1"])
        .env("HERD_RUN_ID", "x")
        .assert()
        .failure()
        .stderr(predicates::str::contains("HERD_RUN_ID"));
    env.herd(["approve", "1"])
        .env_remove("HERD_RUN_ID")
        .write_stdin("")
        .assert()
        .failure()
        .stderr(predicates::str::contains("terminal"));
}

#[test]
fn approvals_on_empty_repo_creates_no_state() {
    let env = TestEnv::new();
    env.herd(["approvals"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no pending requests"));
    assert!(!env.paths.herd_dir.exists());
}

#[tokio::test]
async fn approvals_lists_pending_only() {
    let env = TestEnv::new();
    let (store, id) = one_request(&env, RequestKind::Command).await;
    let run = env.new_run("claude").await;
    let done = store
        .create_request(&run, &ask(RequestKind::Notice, "old"), now_ms())
        .await
        .unwrap();
    decide(&store, done, Verdict::Approve, now_ms())
        .await
        .unwrap();
    let out = env.herd(["approvals"]).assert().success();
    let out = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
    assert!(
        out.contains(&format!("#{id}  task-1  claude  COMMAND  do it")),
        "{out}"
    );
    assert!(!out.contains("old"), "{out}");
}

#[tokio::test]
async fn watch_streams_new_requests() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    let store = env.store().await;

    let mut child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_herd"))
            .args(["watch", "--no-prompt"])
            .current_dir(&env.repo)
            .env("HERD_HOME", &env.herd_home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let result = async {
        // let the watcher start, then create the request
        tokio::time::sleep(Duration::from_millis(700)).await;
        store
            .create_request(&run, &ask(RequestKind::Command, "cargo test"), now_ms())
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut seen = vec![];
        while std::time::Instant::now() < deadline {
            if let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
                if line.contains("#1") && line.contains("COMMAND") {
                    return Ok(line);
                }
                seen.push(line);
            }
        }
        Err(seen)
    }
    .await;
    drop(child);
    let line = result.unwrap_or_else(|seen| panic!("no #1 COMMAND line; saw {seen:?}"));
    assert!(line.contains("cargo test"), "{line}");
}

fn planned(local: &str, agent: &str, scope: &str) -> herd_store::PlannedTask {
    herd_store::PlannedTask {
        local_id: local.into(),
        task: herd_store::NewTask {
            title: local.into(),
            prompt: local.into(),
            scope: vec![scope.into()],
            agents: vec![common::pid(agent)],
            verify: None,
            allow_overlap: false,
            kind: herd_core::state::TaskKind::Work,
        },
        depends_on: vec![],
    }
}

const EXEC_E: &str = "[profiles.e]\nkind = \"exec\"\ncommand = [\"true\"]\n";

#[tokio::test]
async fn answer_all_requires_plan() {
    let env = TestEnv::with_fake_claudes(&[("c", "")], "");
    let (store, q) = one_request(&env, RequestKind::Question).await;
    let e = herd_cli::inbox::answer_all(&env.paths, &store, q, "x", now_ms())
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        e,
        format!("request #{q} is not part of a plan; --all needs a plan")
    );
    assert_eq!(
        store.get_request(q).await.unwrap().unwrap().state,
        RequestState::Pending
    );
}

#[tokio::test]
async fn answer_all_skips_exec() {
    use herd_core::state::{PlanState, RunState};
    let env = TestEnv::with_fake_claudes(&[("c", ""), ("d", "")], EXEC_E);
    let store = env.store().await;
    let plan = store.create_plan("goal", now_ms()).await.unwrap();
    store
        .set_plan_state(&plan, &[PlanState::Drafting], PlanState::Draft, now_ms())
        .await
        .unwrap();
    let ids = store
        .approve_plan(
            &plan,
            &[
                planned("a", "c", "src/a"),
                planned("b", "d", "src/b"),
                planned("x", "e", "src/x"),
                planned("done", "d", "src/done"),
            ],
            now_ms(),
        )
        .await
        .unwrap();
    let task = |local: &str| ids.iter().find(|(l, _)| l == local).unwrap().1.clone();
    let asking = store.create_run(&task("a"), &pid("c")).await.unwrap();
    let other = store.create_run(&task("b"), &pid("d")).await.unwrap();
    let exec = store.create_run(&task("x"), &pid("e")).await.unwrap();
    let done = store.create_run(&task("done"), &pid("d")).await.unwrap();
    store
        .set_run_state(&done.id, &RunState::Running)
        .await
        .unwrap();
    store
        .set_run_state(&done.id, &RunState::Aborted)
        .await
        .unwrap();
    // A claude run of a task outside the plan.
    let outside = env.new_run("d").await;
    let q = store
        .create_request(&asking.id, &ask(RequestKind::Question, "Which?"), now_ms())
        .await
        .unwrap();

    let report = herd_cli::inbox::answer_all(&env.paths, &store, q, "use ;", now_ms())
        .await
        .unwrap();
    assert_eq!(
        report.summary(),
        "noted for 1 run(s); skipped 1 run(s) that cannot receive notes"
    );
    let got = store.get_request(q).await.unwrap().unwrap();
    assert_eq!(got.state, RequestState::Answered);
    let notes = store.undelivered_notes(&other.id).await.unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].1,
        "[herd] The user answered another agent's question in this plan.\nQuestion: Which?\nAnswer: use ;"
    );
    for r in [&asking.id, &exec.id, &done.id, &outside] {
        assert!(store.undelivered_notes(r).await.unwrap().is_empty(), "{r}");
    }
}
