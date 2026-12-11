mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use common::{TestEnv, pid};
use herd_cli::check::{CheckStatus, check_profile};
use herd_core::config::{ProfileConfig, ProfileKind};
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
    let toml = format!(
        "[profiles.good]\nkind = \"claude\"\nconfig_dir = \"{}\"\nbinary = \"{}\"\n\n\
         [profiles.bad]\nkind = \"claude\"\nconfig_dir = \"{}\"\nbinary = \"/nonexistent/claude\"\n",
        good.path().display(),
        f.bin.display(),
        good.path().display()
    );
    std::fs::write(&env.paths.config, toml).unwrap();
    let out = env.herd(["profile", "check"]).assert().code(1);
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("good") && stdout.contains("bad"),
        "{stdout}"
    );
    assert!(stdout.contains("approval probe: not yet implemented (M1)"));
    env.herd(["profile", "check", "good"]).assert().code(0);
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
