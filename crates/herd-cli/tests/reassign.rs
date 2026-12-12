mod common;

use std::path::PathBuf;

use common::{TestEnv, pid, tid};
use herd_core::ids::RunId;
use herd_core::state::{FailureKind, RunState, TaskState};
use predicates::prelude::*;
use predicates::str::contains;

/// File where the `f` profile writes the prompt it received.
fn prompt_file(env: &TestEnv) -> PathBuf {
    env.root().join("prompt-f.txt")
}

/// `sh -c` command of an exec agent that records `$HERD_PROMPT` in `path`.
fn record_prompt(path: &std::path::Path) -> String {
    format!("printf '%s' \"$HERD_PROMPT\" > '{}'", path.display())
}

/// A repo with profiles `e` (running `e_cmd`) and `f` (recording its prompt),
/// `head` prepended to `herd.toml`.
fn env_with(head: &str, e_cmd: &str) -> TestEnv {
    let env = TestEnv::new();
    let f_cmd = record_prompt(&prompt_file(&env));
    std::fs::write(
        &env.paths.config,
        TestEnv::exec_profiles_toml(head, &[("e", e_cmd), ("f", &f_cmd)]),
    )
    .unwrap();
    env
}

fn run(id: &str) -> RunId {
    RunId::parse(id).unwrap()
}

async fn add_and_finish(env: &TestEnv, agents: &str) {
    env.herd([
        "task",
        "add",
        "Export",
        "--agents",
        agents,
        "--prompt",
        "original prompt text",
    ])
    .assert()
    .success();
    env.wait_task_ready("task-1").await;
}

#[tokio::test]
async fn reassign_after_failure_carries_context() {
    let env = env_with(
        "",
        "echo changed-by-e > work.txt; echo e-out-line; echo e-err-line >&2; exit 1",
    );
    add_and_finish(&env, "e").await;
    let store = env.store().await;
    assert!(matches!(
        store
            .get_run(&run("task-1-e"))
            .await
            .unwrap()
            .unwrap()
            .state,
        RunState::Failed(_)
    ));

    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .success()
        .stdout("started task-1-f (f)\n");
    let new = env.wait_terminal(&run("task-1-f")).await;
    assert!(matches!(new.state, RunState::Done { .. }), "{new:?}");
    let got = std::fs::read_to_string(prompt_file(&env)).unwrap();
    assert!(got.starts_with("original prompt text\n\n[herd] "), "{got}");
    assert!(
        got.contains(
            "An earlier attempt at this task by the agent \"e\" ended as failed:task-failed."
        ),
        "{got}"
    );
    assert!(got.contains("```diff\n"), "{got}");
    assert!(got.contains("+changed-by-e"), "{got}");
    assert!(
        got.contains("The last lines of its transcript:\n\n"),
        "{got}"
    );
    assert!(got.contains("e-out-line"), "{got}");
    assert!(
        !got.contains("e-err-line"),
        "stderr is not in the tail: {got}"
    );
    assert!(!got.contains("[truncated]"), "{got}");
    assert_eq!(new.prompt.as_deref(), Some(got.as_str()));
    // The source run keeps the task's prompt.
    assert_eq!(
        store
            .get_run(&run("task-1-e"))
            .await
            .unwrap()
            .unwrap()
            .prompt,
        None
    );
}

#[tokio::test]
async fn large_diff_truncated() {
    // One 200 KiB line: the diff is cut at 100 KiB.
    let env = env_with(
        "",
        "head -c 204800 /dev/zero | tr '\\0' x > big.txt; echo >> big.txt; exit 1",
    );
    add_and_finish(&env, "e").await;
    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .success();
    env.wait_terminal(&run("task-1-f")).await;
    let got = std::fs::read_to_string(prompt_file(&env)).unwrap();
    assert!(got.contains("\n[truncated]\n```\n"), "truncated marker");
    assert!(got.len() < 110 * 1024, "prompt is {} bytes", got.len());
    assert!(got.len() > 100 * 1024, "prompt is {} bytes", got.len());
}

#[tokio::test]
async fn refused_inside_agent() {
    let env = env_with("", "exit 1");
    add_and_finish(&env, "e").await;
    env.herd(["reassign", "task-1", "--to", "f"])
        .env("HERD_RUN_ID", "task-9-x")
        .assert()
        .failure()
        .stderr(contains("refusing to reassign from inside an agent run"));
    assert_eq!(
        env.store()
            .await
            .list_runs(Some(&tid(1)))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn refused_while_active() {
    let env = TestEnv::new();
    let gate = env.root().join("gate");
    let e_cmd = format!("while [ ! -e '{}' ]; do sleep 0.05; done", gate.display());
    let f_cmd = record_prompt(&prompt_file(&env));
    std::fs::write(
        &env.paths.config,
        TestEnv::exec_profiles_toml("", &[("e", &e_cmd), ("f", &f_cmd)]),
    )
    .unwrap();
    env.herd(["task", "add", "Export", "--agents", "e"])
        .assert()
        .success();
    env.wait_state(&run("task-1-e"), RunState::Running).await;

    env.herd(["reassign", "task-1", "--to", "f", "--from", "e"])
        .assert()
        .failure()
        .stderr(contains(
            "run task-1-e is still active; herd abort it first",
        ));
    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .failure()
        .stderr(contains(
            "task-1 has no finished run to reassign; pass --from",
        ));
    let store = env.store().await;
    assert_eq!(store.list_runs(Some(&tid(1))).await.unwrap().len(), 1);
    std::fs::write(&gate, "").unwrap();
    env.wait_task_ready("task-1").await;
}

#[tokio::test]
async fn refused_existing_profile() {
    let env = env_with("", "exit 1");
    add_and_finish(&env, "e,f").await;
    env.herd(["reassign", "task-1", "--to", "f", "--from", "e"])
        .assert()
        .failure()
        .stderr(contains(
            "task-1 already has a run on f; choose another profile",
        ));
    env.herd(["reassign", "task-1", "--to", "nope"])
        .assert()
        .failure()
        .stderr(contains("unknown profile 'nope'"));
    assert_eq!(
        env.store()
            .await
            .list_runs(Some(&tid(1)))
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn refused_without_capacity() {
    let env = TestEnv::new();
    let gate = env.root().join("gate");
    let g_cmd = format!("while [ ! -e '{}' ]; do sleep 0.05; done", gate.display());
    let f_cmd = record_prompt(&prompt_file(&env));
    std::fs::write(
        &env.paths.config,
        TestEnv::exec_profiles_toml(
            "[project]\nmax_parallel = 1\n",
            &[("e", "exit 1"), ("f", &f_cmd), ("g", &g_cmd)],
        ),
    )
    .unwrap();
    add_and_finish(&env, "e").await;
    env.herd(["task", "add", "Other", "--agents", "g", "--scope", "other"])
        .assert()
        .success();
    env.wait_state(&run("task-2-g"), RunState::Running).await;

    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .failure()
        .stderr(contains(
            "cannot start now: max_parallel reached; try again later",
        ));
    let store = env.store().await;
    assert_eq!(store.list_runs(Some(&tid(1))).await.unwrap().len(), 1);
    assert_eq!(
        store.get_task(&tid(1)).await.unwrap().unwrap().state,
        TaskState::Ready
    );
    std::fs::write(&gate, "").unwrap();
    env.wait_task_ready("task-2").await;
}

#[tokio::test]
async fn picked_conflict_reassign() {
    let env = env_with("", "echo picked-work > a.txt; echo e-done");
    add_and_finish(&env, "e").await;
    let store = env.store().await;
    let src = run("task-1-e");
    assert!(matches!(
        store.get_run(&src).await.unwrap().unwrap().state,
        RunState::Done { .. }
    ));
    store.set_task_picked(&tid(1), Some(&src)).await.unwrap();
    // Picked without a conflict: refused.
    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .failure()
        .stderr(contains("cannot reassign task-1 in state picked"));
    store.set_task_conflict(&tid(1), true).await.unwrap();

    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .success()
        .stdout("started task-1-f (f)\n");
    let task = store.get_task(&tid(1)).await.unwrap().unwrap();
    assert_eq!(task.picked_run, None);
    assert!(!task.conflict);
    env.wait_terminal(&run("task-1-f")).await;
    env.wait_task_ready("task-1").await;
    let got = std::fs::read_to_string(prompt_file(&env)).unwrap();
    assert!(got.contains("by the agent \"e\" ended as done."), "{got}");
    assert!(got.contains("+picked-work"), "{got}");
    assert!(got.contains("e-done"), "{got}");
}

#[tokio::test]
async fn status_suggests_reassign_on_quota() {
    let env = TestEnv::with_exec_profiles(&[("e", "true"), ("f", "true"), ("g", "true")]);
    let store = env.store().await;
    let t = store.create_task("t", "p", &[]).await.unwrap();
    let quota = RunState::Failed(FailureKind::QuotaExhausted {
        retry_after_secs: None,
    });
    let r = store.create_run(&t, &pid("e")).await.unwrap().id;
    store.set_run_state(&r, &RunState::Running).await.unwrap();
    store.set_run_state(&r, &quota).await.unwrap();
    let r = store.create_run(&t, &pid("f")).await.unwrap().id;
    store.set_run_state(&r, &RunState::Running).await.unwrap();
    store.set_run_state(&r, &quota).await.unwrap();
    // The first usable profile without a run on the task, in config order.
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("herd reassign task-1 --to g"));

    let env = TestEnv::with_exec_profiles(&[("e", "true")]);
    let store = env.store().await;
    let t = store.create_task("t", "p", &[]).await.unwrap();
    let r = store.create_run(&t, &pid("e")).await.unwrap().id;
    store.set_run_state(&r, &RunState::Running).await.unwrap();
    store.set_run_state(&r, &quota).await.unwrap();
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("herd reassign task-1 --to <profile>").and(contains("--to e").not()));
}

#[tokio::test]
async fn refused_target_in_cooldown() {
    let env = env_with("", "exit 1");
    add_and_finish(&env, "e").await;
    let store = env.store().await;
    let until = common::now_ms() + 3_600_000;
    store
        .set_profile_status(
            &pid("f"),
            &herd_core::request::ProfileStatus::Cooldown { until_ms: until },
            "quota",
            common::now_ms(),
        )
        .await
        .unwrap();
    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .failure()
        .stderr(contains(
            "cannot start now: profile f unusable; try again later",
        ));
    assert_eq!(store.list_runs(Some(&tid(1))).await.unwrap().len(), 1);
    assert_eq!(
        store.get_task(&tid(1)).await.unwrap().unwrap().state,
        TaskState::Ready
    );
}

#[tokio::test]
async fn reassign_note_printed_when_start_fails() {
    let env = env_with("", "echo picked-work > a.txt; echo e-done");
    add_and_finish(&env, "e").await;
    let store = env.store().await;
    let src = run("task-1-e");
    store.set_task_picked(&tid(1), Some(&src)).await.unwrap();
    store.set_task_conflict(&tid(1), true).await.unwrap();
    store
        .set_task_pr_url(&tid(1), Some("https://example.invalid/o/r/pull/9"))
        .await
        .unwrap();
    // The run directory cannot be created: the supervisor cannot be spawned.
    std::fs::write(env.paths.runs.join("task-1-f"), "").unwrap();
    env.herd(["reassign", "task-1", "--to", "f"])
        .assert()
        .failure()
        .stdout(contains(
            "note: pull request https://example.invalid/o/r/pull/9 is still open;",
        ))
        .stderr(contains("could not start task-1-f"));
    assert_eq!(store.get_task(&tid(1)).await.unwrap().unwrap().pr_url, None);
}

#[tokio::test]
async fn cli_errors_are_sanitised() {
    let env = env_with("", "true");
    // A config error that quotes the offending text, escape sequence included.
    std::fs::write(&env.paths.config, "[verify]\ncommands = \"\u{1b}[2J\"\n").unwrap();
    env.herd(["dispatch"])
        .assert()
        .failure()
        .stderr(contains("\u{1b}").not())
        .stderr(contains("\u{fffd}"));
}
