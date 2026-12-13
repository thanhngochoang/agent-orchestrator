//! Sandboxed profiles (`sandbox = true`): refusals and run failures where the
//! sandbox is unavailable, and real Landlock runs on Linux.
//!
//! The Linux tests skip on a kernel without Landlock (see
//! `common::landlock`); set HERD_REQUIRE_LANDLOCK=1 to make that a failure.

mod common;

use common::TestEnv;
#[cfg(not(target_os = "linux"))]
use herd_core::state::FailureKind;
use herd_core::state::RunState;
#[cfg(not(target_os = "linux"))]
use predicates::str::contains;

/// Text of every transcript line of `stream`.
fn stream_lines(env: &TestEnv, run: &herd_core::ids::RunId, stream: &str) -> Vec<String> {
    env.transcript(run)
        .iter()
        .filter(|l| l["stream"] == stream)
        .map(|l| l["line"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn task_add_refuses_sandbox_off_linux() {
    let env = TestEnv::with_config(
        "[profiles.e]\nkind = \"exec\"\ncommand = [\"true\"]\nsandbox = true\n",
    );
    env.herd(["task", "add", "T", "--agents", "e"])
        .assert()
        .failure()
        .stderr(contains(format!(
            "profile \"e\" has sandbox = true, but the sandbox needs Linux (Landlock); this system is {}",
            std::env::consts::OS
        )));
    assert!(!env.paths.db.exists() || env.store().await.list_tasks().await.unwrap().is_empty());
}

/// Review Focus 4: `sandbox = true` set after the task was queued (so no
/// refusal at `task add`) fails the run instead of running it unsandboxed.
#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn run_fails_when_sandbox_unavailable() {
    let env = TestEnv::new();
    let gate = env.root().join("gate");
    let profile = |sandbox: bool| {
        format!(
            "[project]\nmax_parallel = 1\n\n[profiles.e]\nkind = \"exec\"\n\
             command = [\"sh\", \"-c\", \"while [ ! -e '{}' ]; do sleep 0.05; done; echo ran > ran.txt\"]\n\
             sandbox = {sandbox}\n",
            gate.display()
        )
    };
    std::fs::write(&env.paths.config, profile(false)).unwrap();
    env.herd(["task", "add", "One", "--agents", "e", "--allow-overlap"])
        .assert()
        .success();
    env.herd(["task", "add", "Two", "--agents", "e", "--allow-overlap"])
        .assert()
        .success()
        .stdout(contains("task-2 queued"));
    // task-2 starts when task-1 ends, with the edited config.
    std::fs::write(&env.paths.config, profile(true)).unwrap();
    std::fs::write(&gate, "").unwrap();

    let store = env.store().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let run = loop {
        let runs = store.list_runs(Some(&common::tid(2))).await.unwrap();
        if let Some(r) = runs.first() {
            break r.id.clone();
        }
        assert!(std::time::Instant::now() < deadline, "task-2 never started");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let r = env.wait_terminal(&run).await;
    assert_eq!(
        r.state,
        RunState::Failed(FailureKind::SandboxUnavailable),
        "{}",
        env.supervisor_log(&run)
    );
    let herd_lines = stream_lines(&env, &run, "herd");
    assert!(
        herd_lines
            .iter()
            .any(|l| l.starts_with("cannot sandbox the agent: the sandbox needs Linux")),
        "{herd_lines:?}"
    );
    assert!(
        env.supervisor_log(&run)
            .contains("cannot sandbox the agent: the sandbox needs Linux")
    );
    // The agent never ran, and the profile status is untouched.
    let wt = r.worktree.clone().unwrap();
    assert!(!wt.join("ran.txt").exists());
    assert!(
        store
            .find_profile_status(&common::pid("e"))
            .await
            .unwrap()
            .is_none()
    );
    env.herd(["status"])
        .assert()
        .success()
        .stdout(contains("sandbox-unavailable"));
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use common::landlock;
    use herd_cli::sandbox;
    use herd_core::config::HerdConfig;
    use std::path::Path;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn sh_profile(id: &str, script: &str, extra: &str) -> String {
        let mut argv = toml_edit::Array::new();
        for a in ["sh", "-c", script] {
            argv.push(a);
        }
        format!("[profiles.{id}]\nkind = \"exec\"\ncommand = {argv}\nsandbox = true\n{extra}")
    }

    fn done(r: &herd_store::RunRecord) -> bool {
        matches!(r.state, RunState::Done { .. })
    }

    #[tokio::test]
    async fn sandboxed_exec_run_cannot_write_main_tree() {
        let Some(_) = landlock() else { return };
        let env = TestEnv::outside_tmp();
        let outside = env.repo.join("outside.txt");
        let script = format!(
            "echo in > inside.txt; echo out > '{}'; echo t > /tmp/herd-sbx-$$ && rm -f /tmp/herd-sbx-$$",
            outside.display()
        );
        std::fs::write(&env.paths.config, sh_profile("e", &script, "")).unwrap();
        let run = env.start_run("e").await;
        let r = env.wait_terminal(&run).await;
        assert!(done(&r), "{r:?}\n{}", env.supervisor_log(&run));
        assert!(env.diff(&run).contains("inside.txt"), "{}", env.diff(&run));
        assert!(!outside.exists());
        let err = stream_lines(&env, &run, "stderr").join("\n");
        assert!(err.contains("Permission denied"), "{err}");
    }

    #[tokio::test]
    async fn sandbox_write_entry_is_writable() {
        let Some(_) = landlock() else { return };
        let env = TestEnv::outside_tmp();
        let extra = env.root().join("extra");
        std::fs::create_dir(&extra).unwrap();
        let script = format!("echo x > '{}/x'", extra.display());
        let toml = sh_profile(
            "e",
            &script,
            &format!(
                "sandbox_write = [{}]\n",
                toml_edit::Value::from(extra.to_str().unwrap())
            ),
        );
        std::fs::write(&env.paths.config, toml).unwrap();
        let run = env.start_run("e").await;
        let r = env.wait_terminal(&run).await;
        assert!(done(&r), "{r:?}\n{}", env.supervisor_log(&run));
        assert_eq!(std::fs::read_to_string(extra.join("x")).unwrap(), "x\n");
    }

    /// A writable directory containing the repo would let the agent write the
    /// main tree, the git dir and the DB: the run fails instead.
    #[tokio::test]
    async fn sandbox_write_above_repo_fails_run() {
        let Some(_) = landlock() else { return };
        let env = TestEnv::outside_tmp();
        let root = env.root();
        let outside = env.repo.join("outside.txt");
        let script = format!("echo out > '{}'", outside.display());
        let toml = sh_profile(
            "e",
            &script,
            &format!(
                "sandbox_write = [{}]\n",
                toml_edit::Value::from(root.to_str().unwrap())
            ),
        );
        std::fs::write(&env.paths.config, &toml).unwrap();
        let reason = format!(
            "{} contains or is inside the repository {}; the agent could write the main working tree",
            root.display(),
            env.repo.display()
        );
        let run = env.start_run("e").await;
        let r = env.wait_terminal(&run).await;
        assert_eq!(
            r.state,
            RunState::Failed(herd_core::state::FailureKind::SandboxUnavailable),
            "{}",
            env.supervisor_log(&run)
        );
        let want = format!("cannot sandbox the agent: {reason}");
        let herd_lines = stream_lines(&env, &run, "herd");
        assert!(herd_lines.contains(&want), "{herd_lines:?}");
        assert!(env.supervisor_log(&run).contains(&want));
        assert!(!outside.exists());
        // Refused up front too, and `profile check` names the reason.
        env.herd(["task", "add", "T", "--agents", "e", "--allow-overlap"])
            .assert()
            .failure()
            .stderr(predicates::str::contains(format!(
                "profile \"e\" has sandbox = true, but {reason}"
            )));
        env.herd(["profile", "check", "--no-probe", "e"])
            .assert()
            .stdout(predicates::str::contains(format!(
                "e: sandbox unavailable: {reason}\n"
            )));
    }

    #[tokio::test]
    async fn sandboxed_run_cannot_write_herd_db() {
        let Some(_) = landlock() else { return };
        let env = TestEnv::outside_tmp();
        let db = env.paths.db.clone();
        let script = format!(
            "if echo x >> '{}'; then echo WROTE; else echo DENIED; fi",
            db.display()
        );
        std::fs::write(&env.paths.config, sh_profile("e", &script, "")).unwrap();
        let run = env.start_run("e").await;
        let r = env.wait_terminal(&run).await;
        assert!(done(&r), "{r:?}\n{}", env.supervisor_log(&run));
        let out = stream_lines(&env, &run, "stdout");
        assert_eq!(out, ["DENIED"], "{out:?}");
        // The DB itself is intact: nothing was appended and it still opens.
        // (Its size may change: the supervisor checkpoints its own WAL.)
        let bytes = std::fs::read(&db).unwrap();
        assert!(!bytes.ends_with(b"x\n"));
        env.store().await.get_run(&run).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mcp_ask_user_works_under_antigravity_sandbox() {
        let Some(_) = landlock() else { return };
        const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let env = TestEnv::outside_tmp();
        std::fs::write(
            &env.paths.config,
            TestEnv::exec_profiles_toml("", &[("agy", "true")]),
        )
        .unwrap();
        let run = env.new_run("agy").await;
        // Held open like the supervisor's connection: `-wal`/`-shm` exist.
        let store = env.store().await;
        store.set_run_state(&run, &RunState::Running).await.unwrap();
        store.set_mcp_token(&run, TOKEN).await.unwrap();

        let home = env.root().join("agy-home");
        let worktree = env.root().join("wt");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        let cfg = HerdConfig::from_toml_str(&format!(
            "[profiles.agy]\nkind = \"antigravity\"\nhome = {}\nsandbox = true\n",
            toml_edit::Value::from(home.to_str().unwrap())
        ))
        .unwrap();
        let spec = sandbox::spec_for(&cfg.profiles["agy"], &worktree, &env.paths, None);
        let prepared = sandbox::prepare(&spec).expect("prepare");

        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_herd"));
        cmd.args(["__mcp", "--run", run.as_str(), "--repo"])
            .arg(&env.repo)
            .current_dir(&worktree)
            .env("HERD_HOME", &env.herd_home)
            .env("HERD_MCP_TOKEN", TOKEN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        sandbox::apply(&mut cmd, &prepared);
        let mut child = cmd.spawn().unwrap();
        drop(prepared);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let call = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"ask_user","arguments":{"question":"Which db?"}}});
        stdin
            .write_all(format!("{call}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let req = loop {
            let pending = store
                .list_requests(Some(herd_core::request::RequestState::Pending), 0)
                .await
                .unwrap();
            if let Some(r) = pending.into_iter().next() {
                break r;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.start_kill();
                let out = child.wait_with_output().await.unwrap();
                panic!(
                    "no pending request; herd __mcp stderr: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(req.run, run);
        assert_eq!(req.kind, herd_core::request::RequestKind::Question);
        assert_eq!(req.summary, "Which db?");

        // The answer travels back through the DB as well.
        herd_cli::inbox::decide(
            &store,
            req.id,
            herd_cli::inbox::Verdict::Answer("sqlite".into()),
            common::now_ms(),
        )
        .await
        .unwrap();
        let line = tokio::time::timeout(Duration::from_secs(20), stdout.next_line())
            .await
            .expect("no reply")
            .unwrap()
            .expect("stdout closed");
        assert!(line.contains("sqlite"), "{line}");
        drop(stdin);
        let _ = tokio::time::timeout(Duration::from_secs(20), child.wait()).await;
        assert!(Path::new(&env.paths.db).exists());
    }

    #[tokio::test]
    async fn sandboxed_claude_run_still_completes() {
        let Some(_) = landlock() else { return };
        const RESULT_OK: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1"}"#;
        let env = TestEnv::outside_tmp();
        let toml = env.fake_profile_toml(
            "c",
            "claude",
            &format!("read\nread\nemit {RESULT_OK}\nwait-eof\n"),
        );
        std::fs::write(&env.paths.config, format!("{toml}sandbox = true\n")).unwrap();
        let run = env.start_run("c").await;
        let r = env.wait_terminal(&run).await;
        assert_eq!(
            r.state,
            RunState::Done {
                verify_passed: None
            },
            "{}",
            env.supervisor_log(&run)
        );
        assert_eq!(env.claude_received("c").len(), 2);
    }
}
