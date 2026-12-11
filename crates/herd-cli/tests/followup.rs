mod common;

use common::TestEnv;
use herd_cli::inbox::{Verdict, decide};
use herd_core::request::{RequestKind, RequestState};
use herd_core::state::RunState;
use serde_json::json;

fn result(text: &str) -> String {
    json!({"type":"result","subtype":"success","is_error":false,"result":text,"session_id":"s1"})
        .to_string()
}

const DONE_NO_VERIFY: RunState = RunState::Done {
    verify_passed: None,
};

#[tokio::test]
async fn followup_answer_continues_session() {
    let scenario = format!(
        "read\nread\nemit {}\nread\nemit {}\nwait-eof\n",
        result("Which separator should I use?"),
        result("done")
    );
    let env = TestEnv::with_fake_claude("c", &scenario, "");
    let run = env.start_run("c").await;
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].kind, RequestKind::Question);
    assert_eq!(reqs[0].summary, "Which separator should I use?");
    env.wait_state(&run, RunState::Waiting).await;
    let store = env.store().await;
    decide(
        &store,
        reqs[0].id,
        Verdict::Answer("use ;".into()),
        common::now_ms(),
    )
    .await
    .unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let got = env.claude_received("c");
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[2]["type"], "user");
    assert_eq!(got[2]["message"]["content"], "use ;");
    let t = env.transcript(&run);
    assert!(
        t.iter()
            .any(|l| l["stream"] == "stdin" && l["line"].as_str().unwrap().contains("use ;")),
        "{t:?}"
    );
}

#[tokio::test]
async fn followup_expires() {
    let scenario = format!(
        "read\nread\nemit {}\nwait-eof\n",
        result("Which separator should I use?")
    );
    let env = TestEnv::with_fake_claude("c", &scenario, "[project]\napproval_timeout = \"1s\"\n");
    let run = env.start_run("c").await;
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, DONE_NO_VERIFY, "{}", env.supervisor_log(&run));
    let reqs = env.wait_requests(&run, 1).await;
    assert_eq!(reqs[0].state, RequestState::Expired);
}

#[tokio::test]
async fn probe_ignores_end_question() {
    let env = TestEnv::with_fake_claude("p", &format!("read\nread\nemit {}\n", result("Ok?")), "");
    // No approval request arrives, so the probe reports unsafe (exit 1), but promptly.
    env.herd(["profile", "check", "p"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .code(1);
    let store = env.store().await;
    assert!(store.list_requests(None, 0).await.unwrap().is_empty());
}
