mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use common::{TestEnv, pid};
use herd_cli::check::{CheckStatus, check_profile};
use herd_core::config::{ProfileConfig, ProfileKind};
use predicates::prelude::*;
use tempfile::TempDir;

const CLAUDE_HELP_FULL: &str = include_str!("fixtures/fake-cli/claude-help.txt");

/// A fake CLI script; keep the TempDir alive for as long as the binary is used.
struct Fake {
    _dir: TempDir,
    bin: PathBuf,
}

fn fake_cli(version: &str, help: &str) -> Fake {
    let dir = tempfile::tempdir().unwrap();
    let help_file = dir.path().join("help.txt");
    std::fs::write(&help_file, help).unwrap();
    let bin = dir.path().join("fakecli");
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo '{version}' ;;\n  --help) cat '{}' ;;\nesac\n",
        help_file.display()
    );
    common::write_executable(&bin, &script);
    Fake { _dir: dir, bin }
}

fn dir_with_mode(mode: u32) -> TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    d
}

fn dir_0700() -> TempDir {
    dir_with_mode(0o700)
}

fn claude_profile(binary: Option<PathBuf>, dir: &TempDir) -> ProfileConfig {
    ProfileConfig {
        kind: ProfileKind::Claude,
        config_dir: Some(dir.path().to_path_buf()),
        home: None,
        binary,
        model: None,
        endpoint: None,
        command: vec![],
        max_concurrent: 1,
        auto_approve: vec![],
        blocking_approval: true,
        sandbox: false,
        sandbox_write: vec![],
    }
}

#[test]
fn ok_when_all_features_present() {
    let f = fake_cli("2.1.319 (Claude Code)", CLAUDE_HELP_FULL);
    let d = dir_0700();
    let s = check_profile(&pid("c"), &claude_profile(Some(f.bin.clone()), &d));
    assert!(
        matches!(s, CheckStatus::Ok { ref version } if version.starts_with("2.1.319")),
        "{s:?}"
    );
}

#[test]
fn unsupported_lists_missing_flags() {
    let f = fake_cli("1.0.0", "--output-format\n--permission-mode\n");
    let d = dir_0700();
    match check_profile(&pid("c"), &claude_profile(Some(f.bin.clone()), &d)) {
        CheckStatus::Unsupported { missing, .. } => {
            assert!(missing.contains(&"--setting-sources".to_string()))
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn missing_binary_and_bad_permissions() {
    let d = dir_0700();
    assert!(matches!(
        check_profile(
            &pid("c"),
            &claude_profile(Some("/nonexistent/claude".into()), &d)
        ),
        CheckStatus::Missing { .. }
    ));
    let f = fake_cli("2.1.319", CLAUDE_HELP_FULL);
    let d = dir_with_mode(0o755);
    assert!(matches!(
        check_profile(&pid("c"), &claude_profile(Some(f.bin.clone()), &d)),
        CheckStatus::BadPermissions { mode: 0o755, .. }
    ));
}

#[test]
fn missing_config_dir_is_not_configured() {
    let f = fake_cli("2.1.319", CLAUDE_HELP_FULL);
    let d = dir_0700();
    let mut p = claude_profile(Some(f.bin.clone()), &d);
    p.config_dir = Some(d.path().join("nope"));
    assert!(matches!(
        check_profile(&pid("c"), &p),
        CheckStatus::NotConfigured { .. }
    ));
}

#[test]
fn exec_only_checks_command() {
    let mut p = claude_profile(None, &dir_0700());
    p.kind = ProfileKind::Exec;
    p.config_dir = None;
    p.command = vec!["/bin/sh".into(), "-c".into(), "true".into()];
    assert!(matches!(
        check_profile(&pid("e"), &p),
        CheckStatus::Ok { .. }
    ));
    p.command = vec!["/nonexistent/prog".into()];
    assert!(matches!(
        check_profile(&pid("e"), &p),
        CheckStatus::Missing { .. }
    ));
}

#[test]
fn cli_exit_code_reflects_status() {
    let env = TestEnv::new();
    let f = fake_cli("2.1.319", CLAUDE_HELP_FULL);
    let good = dir_0700();
    let bad = dir_0700();
    let toml = format!(
        "[profiles.good]\nkind = \"claude\"\nconfig_dir = \"{}\"\nbinary = \"{}\"\n\n\
         [profiles.bad]\nkind = \"claude\"\nconfig_dir = \"{}\"\nbinary = \"/nonexistent/claude\"\n",
        good.path().display(),
        f.bin.display(),
        bad.path().display()
    );
    std::fs::write(&env.paths.config, toml).unwrap();
    let out = env
        .herd(["profile", "check", "--no-probe"])
        .assert()
        .code(1);
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("good") && stdout.contains("bad"),
        "{stdout}"
    );
    env.herd(["profile", "check", "good", "--no-probe"])
        .assert()
        .code(0);
    env.herd(["profile", "check", "nope"]).assert().failure();
}

#[test]
fn probe_returns_when_grandchild_holds_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fakecli");
    common::write_executable(
        &bin,
        "#!/bin/sh\ncase \"$1\" in\n  --version) sleep 30 & echo 1.0 ;;\n  --help) echo help ;;\nesac\n",
    );
    let d = dir_0700();
    let started = std::time::Instant::now();
    let _ = check_profile(&pid("c"), &claude_profile(Some(bin), &d));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "took {:?}",
        started.elapsed()
    );
}

const RESULT_OK: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1"}"#;

fn bash_request() -> String {
    serde_json::json!({
        "type": "control_request",
        "request_id": "req-1",
        "request": {"subtype": "can_use_tool", "tool_name": "Bash",
                    "input": {"command": "python3 -c \"print(6*7)\""}}
    })
    .to_string()
}

async fn status_of(env: &TestEnv, p: &str) -> herd_core::request::ProfileStatus {
    env.store()
        .await
        .get_profile_status(&pid(p))
        .await
        .unwrap()
        .0
}

#[tokio::test]
async fn probe_verified() {
    let env = TestEnv::with_fake_claude(
        "p",
        &format!(
            "read\nread\nemit {}\nread\nemit {RESULT_OK}\n",
            bash_request()
        ),
        "",
    );
    let out = env.herd(["profile", "check", "p"]).assert().code(0);
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("approval: verified"), "{stdout}");
    let got = env.claude_received("p");
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[2]["response"]["response"]["behavior"], "deny");
    assert_eq!(
        got[2]["response"]["response"]["message"],
        "herd profile check: denied on purpose"
    );
    assert_eq!(got[1]["message"]["content"], herd_cli::probe::PROBE_PROMPT);
    assert_eq!(
        status_of(&env, "p").await,
        herd_core::request::ProfileStatus::Ok
    );
}

#[tokio::test]
async fn probe_unsafe() {
    let env = TestEnv::with_fake_claude("p", &format!("read\nread\nemit {RESULT_OK}\n"), "");
    let out = env.herd(["profile", "check", "p"]).assert().code(1);
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("unsafe-auto-approve"), "{stdout}");
    assert_eq!(
        status_of(&env, "p").await,
        herd_core::request::ProfileStatus::UnsafeAutoApprove
    );
    env.herd(["task", "add", "x", "--agents", "p"])
        .assert()
        .failure()
        .stderr(
            predicates::str::contains("unsafe-auto-approve")
                .and(predicates::str::contains("herd profile check p")),
        );
    // `profile list` shows it.
    env.herd(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("unsafe-auto-approve"));
}

#[tokio::test]
async fn probe_needs_login() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/m1/fixtures/claude/auth_expired_result.json"
    );
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(fixture).unwrap()).unwrap();
    let env = TestEnv::with_fake_claude("p", &format!("read\nread\nemit {v}\n"), "");
    let out = env.herd(["profile", "check", "p"]).assert().code(1);
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("approval: needs-login"), "{stdout}");
    assert_eq!(
        status_of(&env, "p").await,
        herd_core::request::ProfileStatus::NeedsLogin
    );
    env.herd(["task", "add", "x", "--agents", "p"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("herd profile login p"));
}

#[tokio::test]
async fn probe_timeout() {
    let env = TestEnv::with_fake_claude("p", "read\nread\nsleep 30\n", "");
    let started = std::time::Instant::now();
    let out = env
        .herd(["profile", "check", "p"])
        .env("HERD_TEST_PROBE_TIMEOUT_MS", "500")
        .assert()
        .code(1);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("approval: failed: timed out"), "{stdout}");
    // A failed probe leaves the status alone.
    assert_eq!(
        status_of(&env, "p").await,
        herd_core::request::ProfileStatus::Ok
    );
}

#[test]
fn no_probe_flag_skips() {
    let env = TestEnv::with_fake_claude("p", &format!("read\nread\nemit {RESULT_OK}\n"), "");
    let out = env
        .herd(["profile", "check", "p", "--no-probe"])
        .assert()
        .code(0);
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("approval: skipped"), "{stdout}");
    assert!(!env.claude_dir("p").join("received.jsonl").exists());
}

#[test]
fn probe_runs_in_scratch_dir_and_removes_it() {
    let env = TestEnv::with_fake_claude("p", &format!("read\nread\nemit {RESULT_OK}\n"), "");
    env.herd(["profile", "check", "p"]).assert().code(1);
    let cwd = std::fs::read_to_string(env.claude_dir("p").join("cwd.txt")).unwrap();
    let cwd = std::path::Path::new(cwd.trim());
    assert!(
        cwd.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("herd-probe-"),
        "{cwd:?}"
    );
    assert!(!cwd.exists(), "{cwd:?} was not removed");
}

#[tokio::test]
async fn login_success_clears_needs_login() {
    use herd_core::request::ProfileStatus;
    let env = TestEnv::with_fake_claude("p", "", "");
    env.store()
        .await
        .set_profile_status(&pid("p"), &ProfileStatus::NeedsLogin, "expired", 0)
        .await
        .unwrap();
    env.herd(["profile", "login", "p"]).assert().success();
    assert_eq!(status_of(&env, "p").await, ProfileStatus::Ok);
}

/// `profile login` does not run the deny-probe, so it never counts as a
/// check: a profile with no status row stays refused after it.
#[tokio::test]
async fn login_does_not_count_as_checked() {
    let env = TestEnv::with_fake_claude("p", "", "");
    // `with_fake_claude` records `ok`; drop that row (store kept).
    let store = env.store().await;
    drop(store);
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", env.paths.db.display()))
        .await
        .unwrap();
    sqlx::query("DELETE FROM profile_status WHERE profile = 'p'")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    env.herd(["profile", "login", "p"]).assert().success();
    assert!(
        env.store()
            .await
            .find_profile_status(&pid("p"))
            .await
            .unwrap()
            .is_none()
    );
    env.herd(["task", "add", "T", "--agents", "p"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "profile \"p\" has never been checked (run `herd profile check p`)",
        ));
}

#[test]
fn static_probe_timeout_is_overridable() {
    let env = TestEnv::with_fake_claude("p", "", "");
    // Replace the fake with one whose `--version` hangs.
    common::write_executable(
        &env.root().join("fake-claude"),
        "#!/bin/sh\ncase \"$1\" in\n  --version) exec sleep 30 ;;\n  --help) echo help ;;\nesac\n",
    );
    let started = std::time::Instant::now();
    let out = env
        .herd(["profile", "check", "p", "--no-probe"])
        .env("HERD_TEST_STATIC_PROBE_TIMEOUT_MS", "300")
        .assert()
        .code(1);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "took {:?}",
        started.elapsed()
    );
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("`--version` failed or timed out"),
        "{stdout}"
    );
}

// ---- antigravity with a home ----

fn agy_fake(acp_help: &str) -> Fake {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("agy");
    let script = format!(
        "#!/bin/sh\ncase \"$1 $2\" in\n  --version*) echo '1.5.28' ;;\n  --help*) echo 'acp  Start ACP' ;;\n  'acp --help') echo '{acp_help}' ;;\nesac\n"
    );
    common::write_executable(&bin, &script);
    Fake { _dir: dir, bin }
}

fn agy_profile(bin: PathBuf, home: &std::path::Path) -> ProfileConfig {
    ProfileConfig {
        kind: ProfileKind::Antigravity,
        config_dir: None,
        home: Some(home.to_path_buf()),
        binary: Some(bin),
        model: None,
        endpoint: None,
        command: vec![],
        max_concurrent: 1,
        auto_approve: vec![],
        blocking_approval: true,
        sandbox: false,
        sandbox_write: vec![],
    }
}

fn agy_home() -> TempDir {
    let h = dir_0700();
    for d in ["app-data", "gemini"] {
        std::fs::create_dir(h.path().join(d)).unwrap();
        std::fs::set_permissions(h.path().join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    h
}

#[test]
fn check_agy_home_ok() {
    let f = agy_fake("--app-data-dir --gemini-dir --login");
    let h = agy_home();
    assert!(check_profile(&pid("a"), &agy_profile(f.bin.clone(), h.path())).is_ok());
    std::fs::remove_dir(h.path().join("gemini")).unwrap();
    assert!(matches!(
        check_profile(&pid("a"), &agy_profile(f.bin.clone(), h.path())),
        CheckStatus::NotConfigured { .. }
    ));
}

#[test]
fn check_agy_home_bad_subdir_permissions() {
    let f = agy_fake("--app-data-dir --gemini-dir --login");
    let h = agy_home();
    std::fs::set_permissions(
        h.path().join("app-data"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(matches!(
        check_profile(&pid("a"), &agy_profile(f.bin.clone(), h.path())),
        CheckStatus::BadPermissions { mode: 0o755, .. }
    ));
}

#[test]
fn check_agy_home_missing_flags_unsupported() {
    let f = agy_fake("--app-data-dir --login");
    let h = agy_home();
    match check_profile(&pid("a"), &agy_profile(f.bin.clone(), h.path())) {
        CheckStatus::Unsupported { missing, .. } => assert_eq!(missing, ["--gemini-dir"]),
        other => panic!("{other:?}"),
    }
}

// ---- probes of antigravity, codex and local ----

mod server_probes {
    use super::*;
    use serde_json::{Value, json};

    fn acp_handshake() -> String {
        format!(
            "read\nemit {}\nread\nemit {}\nread\n",
            json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}),
            json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}),
        )
    }

    fn acp_end_turn() -> String {
        json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}).to_string()
    }

    fn acp_execute() -> String {
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/m1/fixtures/antigravity/acp_request_permission_execute.json"
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        v.to_string()
    }

    fn codex_handshake() -> String {
        format!(
            "read\nemit {}\nread\nread\nemit {}\nread\nemit {}\n",
            json!({"id":1,"result":{"userAgent":"fake"}}),
            json!({"id":2,"result":{"thread":{"id":"thr_1"}}}),
            json!({"id":3,"result":{"turn":{"id":"turn_1","status":"inProgress"}}}),
        )
    }

    fn codex_command() -> String {
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/m3/fixtures/codex/command_approval.json"
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        let mut m = v["messages"][0].clone();
        // Inside the (probe) working directory, so it is a `command` request.
        m["params"]["cwd"] = json!(".");
        m.to_string()
    }

    fn codex_completed(status: &str, error: Value) -> String {
        json!({"method":"turn/completed","params":{"threadId":"thr_1",
            "turn":{"id":"turn_1","items":[],"status":status,"error":error}}})
        .to_string()
    }

    fn stdout(out: &assert_cmd::assert::Assert) -> String {
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    }

    /// Nothing of the fake is left running: its state dir has no live process
    /// whose cwd is the probe scratch dir.
    fn scratch_gone(env: &TestEnv, p: &str) {
        let cwd = std::fs::read_to_string(env.cli_dir(p).join("cwd.txt")).unwrap();
        assert!(!std::path::Path::new(cwd.trim()).exists(), "{cwd}");
    }

    #[tokio::test]
    async fn probe_acp_ok_when_permission_requested() {
        let sc = format!(
            "{}emit {}\nread\nemit {}\nwait-eof\n",
            acp_handshake(),
            acp_execute(),
            acp_end_turn()
        );
        let env = TestEnv::with_fake_cli("ag", "antigravity", &sc, "");
        let out = env.herd(["profile", "check", "ag"]).assert().code(0);
        assert!(
            stdout(&out).contains("approval: verified"),
            "{}",
            stdout(&out)
        );
        let got = env.received("ag");
        // session/new has no MCP server; the request was denied.
        assert_eq!(got[1]["method"], "session/new");
        assert_eq!(got[1]["params"]["mcpServers"], json!([]));
        assert_eq!(
            got[3]["result"]["outcome"]["outcome"], "selected",
            "{got:?}"
        );
        assert_eq!(got[3]["result"]["outcome"]["optionId"], "deny", "{got:?}");
        assert_eq!(
            status_of(&env, "ag").await,
            herd_core::request::ProfileStatus::Ok
        );
        scratch_gone(&env, "ag");
    }

    #[tokio::test]
    async fn probe_acp_unsafe_when_no_request() {
        let sc = format!("{}emit {}\nwait-eof\n", acp_handshake(), acp_end_turn());
        let env = TestEnv::with_fake_cli("ag", "antigravity", &sc, "");
        let out = env.herd(["profile", "check", "ag"]).assert().code(1);
        assert!(
            stdout(&out).contains("unsafe-auto-approve"),
            "{}",
            stdout(&out)
        );
        assert_eq!(
            status_of(&env, "ag").await,
            herd_core::request::ProfileStatus::UnsafeAutoApprove
        );
    }

    #[tokio::test]
    async fn probe_acp_non_command_ask_does_not_verify() {
        // A file edit (not run_command, which is a command whatever its kind).
        let mut v: Value = serde_json::from_str(&acp_execute()).unwrap();
        v["params"]["toolCall"]["name"] = json!("write_to_file");
        v["params"]["toolCall"]["kind"] = json!("edit");
        let sc = format!(
            "{}emit {}\nread\nemit {}\nwait-eof\n",
            acp_handshake(),
            v,
            acp_end_turn()
        );
        let env = TestEnv::with_fake_cli("ag", "antigravity", &sc, "");
        let out = env.herd(["profile", "check", "ag"]).assert().code(1);
        assert!(
            stdout(&out).contains("unsafe-auto-approve"),
            "{}",
            stdout(&out)
        );
    }

    #[tokio::test]
    async fn probe_codex_ok() {
        let sc = format!(
            "{}emit {}\nread\nemit {}\nwait-eof\n",
            codex_handshake(),
            codex_command(),
            codex_completed("completed", Value::Null)
        );
        let env = TestEnv::with_fake_cli("cx", "codex", &sc, "");
        let out = env.herd(["profile", "check", "cx"]).assert().code(0);
        assert!(
            stdout(&out).contains("approval: verified"),
            "{}",
            stdout(&out)
        );
        let got = env.received("cx");
        assert_eq!(got[4]["result"]["decision"], "decline", "{got:?}");
        assert_eq!(
            status_of(&env, "cx").await,
            herd_core::request::ProfileStatus::Ok
        );
        scratch_gone(&env, "cx");
    }

    #[tokio::test]
    async fn probe_local_ok() {
        let sc = format!(
            "{}emit {}\nread\nemit {}\nwait-eof\n",
            codex_handshake(),
            codex_command(),
            codex_completed("completed", Value::Null)
        );
        let env = TestEnv::with_fake_cli("lo", "local", &sc, "");
        let out = env.herd(["profile", "check", "lo"]).assert().code(0);
        assert!(
            stdout(&out).contains("approval: verified"),
            "{}",
            stdout(&out)
        );
    }

    #[tokio::test]
    async fn probe_codex_unsafe() {
        let sc = format!(
            "{}emit {}\nwait-eof\n",
            codex_handshake(),
            codex_completed("completed", Value::Null)
        );
        let env = TestEnv::with_fake_cli("cx", "codex", &sc, "");
        let out = env.herd(["profile", "check", "cx"]).assert().code(1);
        assert!(
            stdout(&out).contains("unsafe-auto-approve"),
            "{}",
            stdout(&out)
        );
        assert_eq!(
            status_of(&env, "cx").await,
            herd_core::request::ProfileStatus::UnsafeAutoApprove
        );
    }

    #[tokio::test]
    async fn probe_codex_needs_login() {
        let err = json!({"message":"401","codexErrorInfo":"unauthorized"});
        let sc = format!(
            "{}emit {}\nwait-eof\n",
            codex_handshake(),
            codex_completed("failed", err)
        );
        let env = TestEnv::with_fake_cli("cx", "codex", &sc, "");
        let out = env.herd(["profile", "check", "cx"]).assert().code(1);
        assert!(
            stdout(&out).contains("approval: needs-login"),
            "{}",
            stdout(&out)
        );
        assert_eq!(
            status_of(&env, "cx").await,
            herd_core::request::ProfileStatus::NeedsLogin
        );
    }

    #[tokio::test]
    async fn probe_codex_failed_turn_is_failed() {
        let err = json!({"message":"limit reached","codexErrorInfo":"usageLimitExceeded"});
        let sc = format!(
            "{}emit {}\nwait-eof\n",
            codex_handshake(),
            codex_completed("failed", err)
        );
        let env = TestEnv::with_fake_cli("cx", "codex", &sc, "");
        let out = env.herd(["profile", "check", "cx"]).assert().code(1);
        let so = stdout(&out);
        assert!(
            so.contains("approval: failed: codex reported an error"),
            "{so}"
        );
        assert!(!so.contains("unsafe-auto-approve"), "{so}");
        assert_eq!(
            status_of(&env, "cx").await,
            herd_core::request::ProfileStatus::Ok
        );
    }

    #[tokio::test]
    async fn probe_codex_timeout_leaves_status() {
        let sc = format!("{}sleep 30\n", codex_handshake());
        let env = TestEnv::with_fake_cli("cx", "codex", &sc, "");
        let started = std::time::Instant::now();
        let out = env
            .herd(["profile", "check", "cx"])
            .env("HERD_TEST_PROBE_TIMEOUT_MS", "500")
            .assert()
            .code(1);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(
            stdout(&out).contains("approval: failed: timed out"),
            "{}",
            stdout(&out)
        );
    }
}

#[tokio::test]
async fn run_fails_when_binary_missing_and_profile_recovers() {
    use herd_core::request::ProfileStatus;
    use herd_core::state::{FailureKind, RunState};
    let env = TestEnv::with_fake_claude("p", "", "");
    let bin = env.root().join("fake-claude");
    let moved = env.root().join("fake-claude.away");
    std::fs::rename(&bin, &moved).unwrap();

    env.herd(["task", "add", "t", "--agents", "p"])
        .assert()
        .success();
    let store = env.store().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let run = loop {
        let runs = store.list_runs(None).await.unwrap();
        if let Some(r) = runs.into_iter().find(|r| r.state.is_terminal()) {
            break r;
        }
        assert!(std::time::Instant::now() < deadline, "run never ended");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(
        run.state,
        RunState::Failed(FailureKind::ProfileUnavailable),
        "{}",
        env.supervisor_log(&run.id)
    );
    assert!(run.worktree.is_none(), "{:?}", run.worktree);
    assert!(!env.repo.join(".herd/worktrees/task-1-p").exists());
    assert_eq!(status_of(&env, "p").await, ProfileStatus::Unavailable);
    env.herd(["profile", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("unavailable"));
    env.herd(["status"])
        .assert()
        .success()
        .stdout(predicates::str::contains("profile-unavailable"));

    env.herd(["task", "add", "t2", "--agents", "p"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("is unavailable"));

    std::fs::rename(&moved, &bin).unwrap();
    env.herd(["profile", "check", "--no-probe", "p"])
        .assert()
        .success()
        .stdout(predicates::str::contains("ok"));
    assert_eq!(status_of(&env, "p").await, ProfileStatus::Ok);
    env.herd(["task", "add", "t2", "--agents", "p"])
        .assert()
        .success();
}

#[tokio::test]
async fn unsafe_status_survives_missing_binary() {
    use herd_core::request::ProfileStatus;
    let env = TestEnv::with_fake_claude("p", "", "");
    env.store()
        .await
        .set_profile_status(&pid("p"), &ProfileStatus::UnsafeAutoApprove, "probe", 0)
        .await
        .unwrap();
    let bin = env.root().join("fake-claude");
    let moved = env.root().join("fake-claude.away");
    std::fs::rename(&bin, &moved).unwrap();
    env.herd(["profile", "check", "--no-probe", "p"])
        .assert()
        .code(1);
    assert_eq!(status_of(&env, "p").await, ProfileStatus::UnsafeAutoApprove);
    std::fs::rename(&moved, &bin).unwrap();
    env.herd(["profile", "check", "--no-probe", "p"])
        .assert()
        .success();
    assert_eq!(status_of(&env, "p").await, ProfileStatus::UnsafeAutoApprove);
}

/// The line `herd profile check` prints for a sandboxed profile `id`.
fn sandbox_line(id: &str) -> String {
    match herd_cli::sandbox::availability() {
        Ok(abi) if abi < 3 => format!(
            "{id}: sandbox on (Landlock ABI {abi}); truncate(2) outside the allowed paths is not blocked below ABI 3\n"
        ),
        Ok(abi) => format!("{id}: sandbox on (Landlock ABI {abi})\n"),
        Err(reason) => format!("{id}: sandbox unavailable: {reason}\n"),
    }
}

#[test]
fn profile_check_prints_sandbox_line() {
    // Outside /tmp: a repo beneath a directory the agent may write makes the
    // sandbox unavailable.
    let env = TestEnv::outside_tmp();
    std::fs::write(
        &env.paths.config,
        "[profiles.zz]\nkind = \"exec\"\ncommand = [\"true\"]\nsandbox = true\n\n\
         [profiles.plain]\nkind = \"exec\"\ncommand = [\"true\"]\n\n\
         [profiles.aa]\nkind = \"exec\"\ncommand = [\"true\"]\nsandbox = true\n",
    )
    .unwrap();
    if cfg!(target_os = "linux") {
        if let Ok(abi) = herd_cli::sandbox::availability() {
            assert!(sandbox_line("aa").starts_with(&format!("aa: sandbox on (Landlock ABI {abi}")));
        }
    } else {
        assert!(sandbox_line("aa").starts_with("aa: sandbox unavailable: the sandbox needs Linux"));
    }
    for args in [
        &["profile", "check"][..],
        &["profile", "check", "--no-probe"],
    ] {
        let out = env.herd(args).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        // After the table, one line per sandboxed profile, in id order.
        let want = format!("{}{}", sandbox_line("aa"), sandbox_line("zz"));
        assert!(stdout.ends_with(&want), "{stdout}");
        let table_end = stdout.find(&want).unwrap();
        assert!(stdout[..table_end].contains("plain  exec"), "{stdout}");
        assert!(!stdout.contains("plain: sandbox"), "{stdout}");
    }
    // Only the named profile's line.
    let out = env.herd(["profile", "check", "zz"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.ends_with(&sandbox_line("zz")), "{stdout}");
    assert!(!stdout.contains("aa: sandbox"), "{stdout}");
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn probe_fails_without_sandbox_and_keeps_status() {
    let env = TestEnv::with_fake_claude("c", "read\nread\nwait-eof\n", "sandbox = true\n");
    let out = env.herd(["profile", "check", "c"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout.contains("approval: failed: cannot sandbox the agent: the sandbox needs Linux"),
        "{stdout}"
    );
    // The fake CLI never ran, and the earlier `ok` status is kept.
    assert!(!env.claude_dir("c").join("argv.txt").exists());
    let (status, _) = env
        .store()
        .await
        .find_profile_status(&pid("c"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, herd_core::request::ProfileStatus::Ok);
}
