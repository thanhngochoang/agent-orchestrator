mod common;

use common::{TestEnv, now_ms, pid};
use herd_cli::tui::snapshot::{Snapshot, run_diff, transcript_tail};
use herd_core::request::{Ask, RequestKind};
use herd_core::state::RunState;

fn ask(summary: &str) -> Ask {
    Ask {
        kind: RequestKind::Command,
        summary: summary.to_string(),
        detail: serde_json::json!({}),
        command: None,
        paths: vec![],
    }
}

#[tokio::test]
async fn status_output_unchanged() {
    let env = TestEnv::new();
    let store = env.store().await;
    let t1 = store.create_task("first", "p", &[]).await.unwrap();
    store
        .create_task("second \x1b[31m", "p", &[])
        .await
        .unwrap();
    store.create_run(&t1, &pid("claude")).await.unwrap();
    drop(store);
    let out = env.herd(["status"]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["TASK", "STATE", "TITLE", "NOTE"]
    );
    assert!(lines[1].contains("first"), "{text}");
    assert!(lines[2].contains("second \u{FFFD}[31m"), "{text}");
    assert_eq!(lines[3], "");
    assert_eq!(
        lines[4].split_whitespace().collect::<Vec<_>>(),
        ["RUN", "PROFILE", "STATE", "ELAPSED", "NOTE"]
    );
    assert!(
        lines[5].contains("claude") && lines[5].contains("Starting"),
        "{text}"
    );
}

#[tokio::test]
async fn snapshot_lists_pending_requests() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    let store = env.store().await;
    store
        .create_request(&run, &ask("a"), now_ms())
        .await
        .unwrap();
    store
        .create_request(&run, &ask("b"), now_ms())
        .await
        .unwrap();
    let snap = Snapshot::load(&env.paths, &store).await.unwrap();
    assert_eq!(snap.requests.len(), 2);
    for r in &snap.requests {
        assert!(r.line.starts_with(&format!("#{}", r.id)), "{}", r.line);
        assert_eq!(r.run, run);
    }
    assert_eq!(snap.view.tasks.len(), 1);
    assert_eq!(snap.view.runs.len(), 1);
}

#[tokio::test]
async fn snapshot_is_read_only() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    let store = env.store().await;
    store.heartbeat(&run, now_ms() - 120_000).await.unwrap();
    let before = store.get_run(&run).await.unwrap().unwrap().state;
    assert!(!before.is_terminal());
    Snapshot::load(&env.paths, &store).await.unwrap();
    let after = store.get_run(&run).await.unwrap().unwrap().state;
    assert_eq!(after, before);
    assert_ne!(after, RunState::Aborted);
}

#[tokio::test]
async fn transcript_tail_returns_last_lines() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    assert!(transcript_tail(&env.paths, &run, 200).unwrap().is_empty());
    std::fs::create_dir_all(env.run_dir(&run)).unwrap();
    let mut text = String::new();
    for i in 1..=300 {
        let line = if i == 5 {
            "\x1b[31m".to_string()
        } else {
            format!("line {i}")
        };
        text.push_str(
            &serde_json::json!({"t_ms": i, "stream": "stdout", "line": line}).to_string(),
        );
        text.push('\n');
    }
    std::fs::write(env.run_dir(&run).join("transcript.jsonl"), text).unwrap();
    let tail = transcript_tail(&env.paths, &run, 200).unwrap();
    assert_eq!(tail.len(), 200);
    assert_eq!(tail.last().unwrap(), "stdout: line 300");
    assert_eq!(tail[0], "stdout: line 101");
    let all = transcript_tail(&env.paths, &run, 300).unwrap();
    assert_eq!(all[4], "stdout: \u{FFFD}[31m");
}

#[tokio::test]
async fn run_diff_none_before_finish() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    assert_eq!(run_diff(&env.paths, &run).unwrap(), None);
    std::fs::create_dir_all(env.run_dir(&run)).unwrap();
    std::fs::write(env.run_dir(&run).join("diff.patch"), "+a\x1b[1m\n+b\n").unwrap();
    assert_eq!(
        run_diff(&env.paths, &run).unwrap().unwrap(),
        "+a\u{FFFD}[1m\n+b"
    );
}

#[tokio::test]
async fn transcript_tail_reads_only_the_end() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    std::fs::create_dir_all(env.run_dir(&run)).unwrap();
    let mut text = String::new();
    let mut i = 0;
    while text.len() < 2 * 1024 * 1024 {
        i += 1;
        text.push_str(
            &serde_json::json!({"t_ms": i, "stream": "stdout", "line": format!("line {i}")})
                .to_string(),
        );
        text.push('\n');
    }
    std::fs::write(env.run_dir(&run).join("transcript.jsonl"), text).unwrap();
    let tail = transcript_tail(&env.paths, &run, 200).unwrap();
    assert_eq!(tail.len(), 200);
    assert_eq!(tail.last().unwrap(), &format!("stdout: line {i}"));
    assert_eq!(tail[0], format!("stdout: line {}", i - 199));
    // A request for more lines than the window holds is capped to the window.
    let many = transcript_tail(&env.paths, &run, 1_000_000).unwrap();
    assert!(many.len() < i, "read the whole 2 MiB file");
    assert!(many.len() * 40 <= 300 * 1024, "{}", many.len());
    assert_eq!(many.last().unwrap(), &format!("stdout: line {i}"));
}

#[tokio::test]
async fn request_without_run_is_kept() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    let store = env.store().await;
    store
        .create_request(&run, &ask("orphan"), now_ms())
        .await
        .unwrap();
    // With foreign keys off on a raw connection, the run can go.
    {
        use sqlx::Connection;
        let mut conn =
            sqlx::SqliteConnection::connect(&format!("sqlite://{}", env.paths.db.display()))
                .await
                .unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("DELETE FROM runs WHERE id = ?")
            .bind(run.as_str())
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
    }
    let snap = Snapshot::load(&env.paths, &store).await.unwrap();
    assert_eq!(snap.requests.len(), 1);
    assert!(
        snap.requests[0].line.contains("?  ?"),
        "{}",
        snap.requests[0].line
    );
    assert!(snap.requests[0].line.contains("orphan"));
}

#[tokio::test]
async fn tail_of_overlong_last_line() {
    let env = TestEnv::new();
    let run = env.new_run("claude").await;
    std::fs::create_dir_all(env.run_dir(&run)).unwrap();
    let mut text = serde_json::json!({"t_ms": 1, "stream": "stdout", "line": "short"}).to_string();
    text.push('\n');
    text.push_str(
        &serde_json::json!({"t_ms": 2, "stream": "stdout", "line": "a".repeat(300 * 1024)})
            .to_string(),
    );
    text.push('\n');
    std::fs::write(env.run_dir(&run).join("transcript.jsonl"), text).unwrap();
    assert_eq!(
        transcript_tail(&env.paths, &run, 200).unwrap(),
        vec!["herd: the last transcript line is longer than 256 KiB; see herd logs".to_string()]
    );
}
