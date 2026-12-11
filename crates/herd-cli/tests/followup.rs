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

#[tokio::test]
async fn answer_all_notes_other_runs() {
    use herd_core::state::{PlanState, TaskKind};
    use herd_store::{NewTask, PlannedTask};

    let asker = format!(
        "read\nread\nemit {}\nread\nemit {}\nwait-eof\n",
        result("Which separator should I use?"),
        result("done")
    );
    // B and C stay mid-turn until the gate opens, so the note must wait for
    // their first result and then start one more turn.
    let gate = std::env::temp_dir().join(format!("herd-gate-{}", std::process::id()));
    let _ = std::fs::remove_file(&gate);
    let waiter = format!(
        "read\nread\nsh while [ ! -e '{}' ]; do sleep 0.05; done\nemit {}\nread\nemit {}\nwait-eof\n",
        gate.display(),
        result("first"),
        result("done")
    );
    let env = TestEnv::with_fake_claudes(
        &[
            ("a", &asker),
            ("b", &waiter),
            ("c", &waiter),
            (
                "d",
                "read\nread\nemit {\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\",\"session_id\":\"s\"}\nwait-eof\n",
            ),
        ],
        "[project]\nmax_parallel = 8\n",
    );
    let store = env.store().await;
    let plan = store.create_plan("goal", common::now_ms()).await.unwrap();
    store
        .set_plan_state(
            &plan,
            &[PlanState::Drafting],
            PlanState::Draft,
            common::now_ms(),
        )
        .await
        .unwrap();
    let planned = |local: &str, agent: &str| PlannedTask {
        local_id: local.into(),
        task: NewTask {
            title: local.into(),
            prompt: local.into(),
            scope: vec![format!("src/{local}")],
            agents: vec![common::pid(agent)],
            verify: None,
            allow_overlap: false,
            kind: TaskKind::Work,
        },
        depends_on: vec![],
    };
    // D finishes quickly: a Done run of the plan must not get a note.
    store
        .approve_plan(
            &plan,
            &[
                planned("ta", "a"),
                planned("tb", "b"),
                planned("tc", "c"),
                planned("td", "d"),
            ],
            common::now_ms(),
        )
        .await
        .unwrap();
    env.herd(["dispatch"]).assert().success();
    let runs = store.list_runs(None).await.unwrap();
    assert_eq!(runs.len(), 4, "{runs:?}");
    let run_of = |p: &str| {
        runs.iter()
            .find(|r| r.profile.as_str() == p)
            .unwrap()
            .id
            .clone()
    };
    let (ra, rb, rc, rd) = (run_of("a"), run_of("b"), run_of("c"), run_of("d"));
    env.wait_terminal(&rd).await;
    let reqs = env.wait_requests(&ra, 1).await;
    env.wait_state(&ra, RunState::Waiting).await;

    let report =
        herd_cli::inbox::answer_all(&env.paths, &store, reqs[0].id, "use ;", common::now_ms())
            .await
            .unwrap();
    assert_eq!((report.noted, report.skipped), (2, 0));

    // Open the gate only once both notes sit in the supervisors' channels.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !(store.undelivered_notes(&rb).await.unwrap().is_empty()
        && store.undelivered_notes(&rc).await.unwrap().is_empty())
    {
        assert!(std::time::Instant::now() < deadline, "notes not picked up");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    std::fs::write(&gate, "").unwrap();
    for r in [&ra, &rb, &rc] {
        let t = env.wait_terminal(r).await;
        assert_eq!(t.state, DONE_NO_VERIFY, "{}", env.supervisor_log(r));
    }
    for p in ["b", "c"] {
        let got = env.claude_received(p);
        assert_eq!(got.len(), 3, "{p}: {got:?}");
        assert_eq!(got[2]["type"], "user");
        assert!(
            got[2]["message"]["content"]
                .as_str()
                .unwrap()
                .contains("Answer: use ;"),
            "{p}: {got:?}"
        );
    }
    let a = env.claude_received("a");
    assert_eq!(a.len(), 3, "{a:?}");
    assert_eq!(a[2]["message"]["content"], "use ;");
    assert!(env.claude_received("d").len() == 2);
    // Delivered notes are marked; the Done run never got one.
    for r in [&rb, &rc, &rd, &ra] {
        assert!(store.undelivered_notes(r).await.unwrap().is_empty());
    }
    let _ = std::fs::remove_file(&gate);
}
