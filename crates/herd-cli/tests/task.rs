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
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success();
    env.herd(["logs", "task-9"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("task-9"));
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
async fn status_with_empty_state_succeeds() {
    let env = TestEnv::with_exec_profile("e", &["true"]);
    env.store().await; // state exists but holds no task
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("TASK"));
}

fn git_status_porcelain(dir: &std::path::Path) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test]
async fn status_inside_a_run_worktree_uses_the_main_repo() {
    let env = TestEnv::with_exec_profile("e", &["echo", "hi"]);
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;
    let store = env.store().await;
    let wt = store.list_runs(None).await.unwrap()[0]
        .worktree
        .clone()
        .unwrap();
    env.herd(["status"])
        .current_dir(&wt)
        .assert()
        .success()
        .stdout(contains("task-1-e").and(contains("Ready")));
    assert!(
        !wt.join(".herd").exists(),
        "stray .herd/ inside the worktree"
    );
}

#[tokio::test]
async fn herd_state_is_git_ignored() {
    let env = TestEnv::with_exec_profile("e", &["echo", "hi"]);
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success()
        .stderr(contains("worktree_root").not());
    env.wait_task_ready("task-1").await;
    let st = git_status_porcelain(&env.repo);
    assert!(!st.contains(".herd"), "{st}");
}

#[tokio::test]
async fn worktree_root_outside_herd_dir_warns() {
    let env = TestEnv::with_config(&TestEnv::exec_profiles_toml(
        "[project]\nworktree_root = \"wt\"\n",
        &[("e", "echo hi")],
    ));
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .success()
        .stderr(contains("worktree_root").and(contains("git-ignore")));
    env.wait_task_ready("task-1").await;
}

#[tokio::test]
async fn read_only_commands_create_no_state() {
    let env = TestEnv::with_exec_profile("e", &["echo", "hi"]);
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("no herd state in this repo"));
    env.herd(["logs", "task-1"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("no herd state in this repo"));
    env.herd(["abort", "task-1"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("no herd state in this repo"));
    env.herd(["clean"])
        .assert()
        .success()
        .stdout(contains("removed 0 worktree"));
    assert!(!env.repo.join(".herd").exists());
}

#[tokio::test]
async fn task_add_refuses_unusable_profiles_until_cooldown_expires() {
    use herd_core::request::ProfileStatus;
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "true"]);
    let store = env.store().await;
    let p = common::pid("e");
    let future = common::now_ms() + 3_600_000;
    store
        .set_profile_status(
            &p,
            &ProfileStatus::Cooldown { until_ms: future },
            "quota",
            0,
        )
        .await
        .unwrap();
    env.herd(["task", "add", "x", "--agents", "e"])
        .assert()
        .failure()
        .stderr(contains("profile \"e\" is cooldown: quota"));
    assert!(store.list_tasks().await.unwrap().is_empty());

    store
        .set_profile_status(
            &p,
            &ProfileStatus::Cooldown {
                until_ms: common::now_ms() - 1,
            },
            "quota",
            0,
        )
        .await
        .unwrap();
    env.herd(["task", "add", "x", "--agents", "e"])
        .assert()
        .success();
    env.wait_task_ready("task-1").await;

    store
        .set_profile_status(&p, &ProfileStatus::NeedsLogin, "expired", 0)
        .await
        .unwrap();
    env.herd(["task", "add", "y", "--agents", "e"])
        .assert()
        .failure()
        .stderr(contains("is needs-login: expired").and(contains("herd profile login e")));
}
