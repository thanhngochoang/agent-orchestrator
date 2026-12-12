mod common;

use std::os::unix::fs::PermissionsExt;

use common::{TestEnv, pid};
use herd_cli::profile::login_command;
use herd_core::config::HerdConfig;
use predicates::prelude::*;

#[test]
fn add_claude_profile_creates_0700_dir_and_toml_entry() {
    let env = TestEnv::new();
    env.herd(["profile", "add", "claude-max", "--kind", "claude"])
        .assert()
        .success();
    let dir = env.herd_home.join("profiles/claude-max");
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(env.herd_home.join("profiles"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let cfg = HerdConfig::load(&env.repo.join("herd.toml")).unwrap();
    assert_eq!(
        cfg.profiles["claude-max"].config_dir.as_deref(),
        Some(dir.as_path())
    );
}

#[test]
fn add_codex_and_local_use_home() {
    let env = TestEnv::new();
    env.herd(["profile", "add", "cx", "--kind", "codex"])
        .assert()
        .success();
    env.herd([
        "profile",
        "add",
        "loc",
        "--kind",
        "local",
        "--endpoint",
        "http://localhost:11434/v1",
        "--model",
        "qwen",
    ])
    .assert()
    .success();
    let cfg = HerdConfig::load(&env.repo.join("herd.toml")).unwrap();
    assert_eq!(
        cfg.profiles["cx"].home.as_deref(),
        Some(env.herd_home.join("profiles/cx").as_path())
    );
    assert_eq!(cfg.profiles["loc"].model.as_deref(), Some("qwen"));
    env.herd(["profile", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cx").and(predicate::str::contains("codex")));
}

#[test]
fn add_preserves_comments_and_rejects_duplicates() {
    let env = TestEnv::new();
    std::fs::write(
        env.repo.join("herd.toml"),
        "# keep me\n[project]\nmax_parallel = 2\n",
    )
    .unwrap();
    env.herd(["profile", "add", "a", "--kind", "claude"])
        .assert()
        .success();
    let text = std::fs::read_to_string(env.repo.join("herd.toml")).unwrap();
    assert!(text.contains("# keep me"));
    env.herd(["profile", "add", "a", "--kind", "claude"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists"));
}

#[test]
fn add_validates_input() {
    let env = TestEnv::new();
    env.herd(["profile", "add", "Bad/Id", "--kind", "claude"])
        .assert()
        .failure();
    env.herd(["profile", "add", "l", "--kind", "local", "--model", "m"])
        .assert()
        .failure();
    assert!(!env.herd_home.join("profiles/Bad/Id").exists());
    env.herd(["profile", "add", "ag1", "--kind", "antigravity"])
        .assert()
        .success();
    env.herd(["profile", "add", "ag2", "--kind", "antigravity"])
        .assert()
        .success();
}

fn mode(p: &std::path::Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn profile_add_agy_writes_home_0700() {
    let env = TestEnv::new();
    env.herd(["profile", "add", "ag", "--kind", "antigravity"])
        .assert()
        .success();
    let home = env.herd_home.join("profiles/ag");
    for d in [home.clone(), home.join("app-data"), home.join("gemini")] {
        assert_eq!(mode(&d), 0o700, "{}", d.display());
    }
    let cfg = HerdConfig::load(&env.repo.join("herd.toml")).unwrap();
    assert_eq!(cfg.profiles["ag"].home.as_deref(), Some(home.as_path()));
}

#[test]
fn profile_add_second_agy_ok_with_home() {
    let env = TestEnv::new();
    for id in ["a", "b"] {
        env.herd(["profile", "add", id, "--kind", "antigravity"])
            .assert()
            .success();
    }
    let cfg = HerdConfig::load(&env.repo.join("herd.toml")).unwrap();
    assert_ne!(cfg.profiles["a"].home, cfg.profiles["b"].home);
}

#[test]
fn profile_add_second_agy_refused_when_first_has_no_home() {
    let env = TestEnv::new();
    std::fs::write(
        env.repo.join("herd.toml"),
        "[profiles.old]\nkind = \"antigravity\"\n",
    )
    .unwrap();
    env.herd(["profile", "add", "new", "--kind", "antigravity"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "antigravity profile \"old\" uses the OS user's agy config; give it a home (see README) before adding another",
        ));
}

#[test]
fn profile_login_agy_with_home_uses_isolation_flags() {
    let cfg =
        HerdConfig::from_toml_str("[profiles.ag]\nkind = \"antigravity\"\nhome = \"/x/ag\"\n")
            .unwrap();
    let c = login_command(&pid("ag"), &cfg.profiles["ag"]).unwrap();
    assert_eq!(c.get_program(), "agy");
    assert_eq!(
        c.get_args().collect::<Vec<_>>(),
        [
            "acp",
            "--login",
            "--app-data-dir",
            "/x/ag/app-data",
            "--gemini-dir",
            "/x/ag/gemini"
        ]
    );
}

#[test]
fn login_command_sets_isolation_env() {
    let cfg = HerdConfig::from_toml_str(
        "[profiles.claude-max]\nkind = \"claude\"\nconfig_dir = \"/x/claude-max\"\n",
    )
    .unwrap();
    let c = login_command(&pid("claude-max"), &cfg.profiles["claude-max"]).unwrap();
    assert_eq!(c.get_program(), "claude");
    assert_eq!(c.get_args().collect::<Vec<_>>(), ["auth", "login"]);
    assert!(
        c.get_envs()
            .any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == Some("/x/claude-max".as_ref()))
    );
}

#[test]
fn login_command_codex_antigravity_exec() {
    let cfg = HerdConfig::from_toml_str(
        "[profiles.cx]\nkind = \"codex\"\nhome = \"/x/cx\"\n\
         [profiles.ag]\nkind = \"antigravity\"\n\
         [profiles.ex]\nkind = \"exec\"\ncommand = [\"true\"]\n",
    )
    .unwrap();
    let c = login_command(&pid("cx"), &cfg.profiles["cx"]).unwrap();
    assert_eq!(c.get_program(), "codex");
    assert_eq!(c.get_args().collect::<Vec<_>>(), ["login"]);
    assert!(
        c.get_envs()
            .any(|(k, v)| k == "CODEX_HOME" && v == Some("/x/cx".as_ref()))
    );
    let a = login_command(&pid("ag"), &cfg.profiles["ag"]).unwrap();
    assert_eq!(a.get_program(), "agy");
    assert_eq!(a.get_args().count(), 0);
    assert!(login_command(&pid("ex"), &cfg.profiles["ex"]).is_none());
}

#[test]
fn outside_git_repo_fails_clearly() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    assert_cmd::Command::cargo_bin("herd")
        .unwrap()
        .current_dir(tmp.path())
        .env("HERD_HOME", home.path())
        .env("GIT_CEILING_DIRECTORIES", tmp.path().parent().unwrap())
        .args(["profile", "list"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not a git repository"));
    assert!(!tmp.path().join(".herd").exists());
}

#[test]
fn relative_herd_home_is_rejected() {
    let env = TestEnv::new();
    env.herd(["profile", "list"])
        .env("HERD_HOME", "~/.herd")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "HERD_HOME must be an absolute path",
        ));
}

#[test]
fn existing_herd_home_mode_is_untouched() {
    let env = TestEnv::new();
    std::fs::set_permissions(&env.herd_home, std::fs::Permissions::from_mode(0o755)).unwrap();
    env.herd(["profile", "add", "a", "--kind", "claude"])
        .assert()
        .success();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&env.herd_home), 0o755);
    assert_eq!(mode(&env.herd_home.join("profiles")), 0o700);
}

#[test]
fn add_leaves_no_temp_files() {
    let env = TestEnv::new();
    env.herd(["profile", "add", "claude-max", "--kind", "claude"])
        .assert()
        .success();
    let stray: Vec<_> = std::fs::read_dir(&env.repo)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("herd.toml."))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}
