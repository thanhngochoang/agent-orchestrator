mod common;

use common::TestEnv;
use predicates::prelude::*;
use predicates::str::contains;

#[tokio::test]
async fn task_add_runs_exec_agents_and_status_shows_them() {
    let env = TestEnv::with_exec_profiles(&[("e1", "echo one"), ("e2", "echo two")]);
    env.herd(["task", "add", "Demo", "--agents", "e1,e2"])
        .assert()
        .success()
        .stdout(contains("task-1"));
    env.wait_task_ready("task-1").await;
    env.herd(["status"]).assert().success().stdout(
        contains("task-1-e1")
            .and(contains("task-1-e2"))
            .and(contains("Ready"))
            .and(contains("Demo")),
    );
    env.herd(["logs", "task-1", "--agent", "e2"])
        .assert()
        .success()
        .stdout(contains("[stdout] two").and(contains("one").not()));
    // Without --agent: all runs, prefixed by profile.
    env.herd(["logs", "task-1"])
        .assert()
        .success()
        .stdout(contains("e1 [stdout] one").and(contains("e2 [stdout] two")));
}

#[tokio::test]
async fn capacity_is_enforced_without_side_effects() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nmax_parallel = 1\n",
        &[("e", "sleep 30")],
    ));
    env.herd(["task", "add", "One", "--agents", "e"])
        .assert()
        .success();
    env.herd(["task", "add", "Two", "--agents", "e"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("capacity exceeded").and(contains("queueing arrives in M2")));
    let store = env.store().await;
    assert_eq!(store.list_tasks().await.unwrap().len(), 1);
    assert_eq!(store.list_runs(None).await.unwrap().len(), 1);
    env.kill_runs().await;
}

#[tokio::test]
async fn per_profile_capacity_is_enforced() {
    // max_parallel is high enough that only the per-profile limit can trip.
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nmax_parallel = 10\n",
        &[("e", "sleep 30"), ("f", "sleep 30")],
    ));
    env.herd(["task", "add", "One", "--agents", "e"])
        .assert()
        .success();
    env.herd(["task", "add", "Two", "--agents", "e,f"])
        .assert()
        .failure()
        .code(1)
        .stderr(
            contains("capacity exceeded")
                .and(contains(
                    "profile 'e' has 1 active run(s), max_concurrent 1",
                ))
                .and(contains("max_parallel").not())
                .and(contains("profile 'f'").not()),
        );
    assert_eq!(env.store().await.list_tasks().await.unwrap().len(), 1);
    env.kill_runs().await;
}

#[tokio::test]
async fn unknown_profile_or_missing_main_branch_fails_before_creating_task() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.herd(["task", "add", "X", "--agents", "nope"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("nope"));
    assert!(!env.paths.db.exists() || env.store().await.list_tasks().await.unwrap().is_empty());

    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nmain_branch = \"develop\"\n",
        &[("e", "true")],
    ));
    env.herd(["task", "add", "X", "--agents", "e"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("develop"));
    assert!(!env.paths.db.exists() || env.store().await.list_tasks().await.unwrap().is_empty());
}

#[tokio::test]
async fn prompt_and_scope_are_stored() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.herd([
        "task", "add", "T", "--agents", "e", "--prompt", "do it", "--scope", "src/a", "--scope",
        "src/b",
    ])
    .assert()
    .success();
    let t = env.store().await.list_tasks().await.unwrap().remove(0);
    assert_eq!(t.prompt, "do it");
    assert_eq!(t.scope, vec!["src/a".to_string(), "src/b".to_string()]);
    env.wait_task_ready("task-1").await;
}

#[tokio::test]
async fn logs_errors_and_follow() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "echo a; sleep 1; echo b"]);
    env.herd(["logs", "task-9"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("task-9"));
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success();
    env.herd(["logs", "task-1", "--agent", "zzz"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("zzz"));
    // -f returns once the run has ended and everything was printed.
    env.herd(["logs", "task-1", "-f"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .success()
        .stdout(contains("[stdout] a").and(contains("[stdout] b")));
}

#[tokio::test]
async fn status_with_nothing_succeeds() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("TASK"));
}
