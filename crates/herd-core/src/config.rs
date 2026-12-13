//! `herd.toml` configuration: typed model, defaults and validation.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot parse config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HerdConfig {
    pub project: ProjectConfig,
    pub verify: VerifyConfig,
    pub merge: MergeConfig,
    pub git: GitConfig,
    pub profiles: BTreeMap<String, ProfileConfig>,
    pub routing: RoutingConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub main_branch: String,
    pub worktree_root: PathBuf,
    pub max_parallel: u32,
    #[serde(with = "humantime_serde")]
    pub approval_timeout: Duration,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            main_branch: "main".into(),
            worktree_root: PathBuf::from(".herd/worktrees"),
            max_parallel: 4,
            approval_timeout: Duration::from_secs(30 * 60),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VerifyConfig {
    pub commands: Vec<String>,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            timeout: Duration::from_secs(15 * 60),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitConfig {
    /// Deadline for each git and gh command herd runs.
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5 * 60),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeStrategy {
    #[default]
    Rebase,
    Merge,
    Squash,
    Pr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MergeConfig {
    pub strategy: MergeStrategy,
    pub delete_branch_after_merge: bool,
    /// Remote that `strategy = "pr"` pushes to.
    pub remote: String,
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            strategy: MergeStrategy::default(),
            delete_branch_after_merge: true,
            remote: "origin".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileKind {
    Claude,
    Codex,
    Antigravity,
    Local,
    Exec,
}

impl ProfileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProfileKind::Claude => "claude",
            ProfileKind::Codex => "codex",
            ProfileKind::Antigravity => "antigravity",
            ProfileKind::Local => "local",
            ProfileKind::Exec => "exec",
        }
    }

    /// The CLI runs as a long-lived server: its exit after a successful turn
    /// says nothing about the run.
    pub fn is_server(self) -> bool {
        matches!(
            self,
            ProfileKind::Codex | ProfileKind::Local | ProfileKind::Antigravity
        )
    }

    /// Runs of this kind can take notes from `herd answer --all`.
    pub fn receives_notes(self) -> bool {
        self != ProfileKind::Exec
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    pub kind: ProfileKind,
    #[serde(default)]
    pub config_dir: Option<PathBuf>,
    #[serde(default)]
    pub home: Option<PathBuf>,
    /// Overrides the CLI binary path (used by tests).
    #[serde(default)]
    pub binary: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Argv of the program to run; only for `exec` profiles.
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    #[serde(default)]
    pub auto_approve: Vec<String>,
    /// `false`: park-and-resume. An ask that needs the user is answered at
    /// once ("end your turn"), and the next turn starts with the decisions.
    /// Agent CLIs only.
    #[serde(default = "default_true")]
    pub blocking_approval: bool,
    /// Run the agent under a write sandbox (Linux Landlock).
    #[serde(default)]
    pub sandbox: bool,
    /// Extra absolute paths the sandboxed agent may write beneath.
    #[serde(default)]
    pub sandbox_write: Vec<PathBuf>,
}

fn default_max_concurrent() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingConfig {
    pub planner: Option<String>,
}

impl HerdConfig {
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(s)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::from_toml_str(&std::fs::read_to_string(path)?)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |msg: String| Err(ConfigError::Invalid(msg));
        if self.project.max_parallel == 0 {
            return invalid("project.max_parallel must be at least 1".into());
        }
        if self.git.timeout.is_zero() {
            return invalid("git.timeout must be greater than 0".into());
        }
        let remote = &self.merge.remote;
        if remote.is_empty() || remote.starts_with('-') {
            return invalid(format!(
                "merge.remote must be a remote name, got \"{remote}\""
            ));
        }
        let wt = &self.project.worktree_root;
        if wt.as_os_str().is_empty()
            || !wt.is_relative()
            || wt
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return invalid(format!(
                "project.worktree_root must be a non-empty relative path without '..', got \"{}\"",
                wt.display()
            ));
        }
        for (id, p) in &self.profiles {
            if let Err(e) = crate::ids::ProfileId::parse(id) {
                return invalid(format!("profiles.{id}: {e}"));
            }
            if p.max_concurrent == 0 {
                return invalid(format!("profiles.{id}.max_concurrent must be at least 1"));
            }
            for (key, dir) in [("config_dir", &p.config_dir), ("home", &p.home)] {
                if let Some(d) = dir
                    && !d.is_absolute()
                {
                    return invalid(format!(
                        "profiles.{id}.{key} must be an absolute path (no ~ expansion), got \"{}\"",
                        d.display()
                    ));
                }
            }
            if !p.sandbox_write.is_empty() && !p.sandbox {
                return invalid(format!("profiles.{id}.sandbox_write needs sandbox = true"));
            }
            if p.sandbox_write
                .iter()
                .any(|d| !d.is_absolute() || d.components().any(|c| c == Component::ParentDir))
            {
                return invalid(format!(
                    "profiles.{id}.sandbox_write entries must be absolute paths without .."
                ));
            }
            if p.kind == ProfileKind::Exec && !p.blocking_approval {
                return invalid(format!(
                    "profiles.{id}.blocking_approval applies only to agent CLIs, not exec"
                ));
            }
            match p.kind {
                ProfileKind::Local => {
                    if p.home.is_none() {
                        return invalid(format!(
                            "profiles.{id}.home is required for kind \"local\""
                        ));
                    }
                    if p.endpoint.is_none() {
                        return invalid(format!(
                            "profiles.{id}.endpoint is required for kind \"local\""
                        ));
                    }
                    if p.model.is_none() {
                        return invalid(format!(
                            "profiles.{id}.model is required for kind \"local\""
                        ));
                    }
                }
                ProfileKind::Claude if p.config_dir.is_none() => {
                    return invalid(format!(
                        "profiles.{id}.config_dir is required for kind \"claude\""
                    ));
                }
                ProfileKind::Codex if p.home.is_none() => {
                    return invalid(format!("profiles.{id}.home is required for kind \"codex\""));
                }
                ProfileKind::Exec if p.command.is_empty() => {
                    return invalid(format!(
                        "profiles.{id}.command is required for kind \"exec\""
                    ));
                }
                _ => {}
            }
        }
        let mut agy_without_home: Option<&String> = None;
        let mut dirs: BTreeMap<&PathBuf, &String> = BTreeMap::new();
        for (id, p) in &self.profiles {
            if p.kind == ProfileKind::Antigravity && p.home.is_none() {
                if agy_without_home.is_some() {
                    return invalid(format!(
                        "profiles.{id}: only one antigravity profile may omit home"
                    ));
                }
                agy_without_home = Some(id);
            }
            for dir in [&p.config_dir, &p.home].into_iter().flatten() {
                if let Some(other) = dirs.insert(dir, id)
                    && other != id
                {
                    return invalid(format!(
                        "profiles.{other} and profiles.{id} share {}",
                        dir.display()
                    ));
                }
            }
        }
        let all: Vec<(&String, &PathBuf)> = self
            .profiles
            .iter()
            .flat_map(|(id, p)| {
                [&p.config_dir, &p.home]
                    .into_iter()
                    .flatten()
                    .map(move |d| (id, d))
            })
            .collect();
        for (i, (ida, a)) in all.iter().enumerate() {
            for (idb, b) in &all[i + 1..] {
                if ida != idb && (a.starts_with(b) || b.starts_with(a)) && a != b {
                    return invalid(format!(
                        "profiles.{ida} and profiles.{idb} use nested paths {} and {}",
                        a.display(),
                        b.display()
                    ));
                }
            }
        }
        if let Some(planner) = &self.routing.planner
            && !self.profiles.contains_key(planner)
        {
            return invalid(format!(
                "routing.planner \"{planner}\" is not a defined profile"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn profile_kind_capabilities() {
        use ProfileKind::*;
        let all = [Claude, Codex, Antigravity, Local, Exec];
        let server: Vec<_> = all.into_iter().filter(|k| k.is_server()).collect();
        assert_eq!(server, [Codex, Antigravity, Local]);
        let notes: Vec<_> = all.into_iter().filter(|k| k.receives_notes()).collect();
        assert_eq!(notes, [Claude, Codex, Antigravity, Local]);
    }

    #[test]
    fn git_timeout_defaults_to_five_minutes() {
        let c = HerdConfig::from_toml_str("").unwrap();
        assert_eq!(c.git.timeout, Duration::from_secs(300));
    }

    #[test]
    fn git_timeout_parses() {
        let c = HerdConfig::from_toml_str("[git]\ntimeout = \"30s\"\n").unwrap();
        assert_eq!(c.git.timeout, Duration::from_secs(30));
    }

    #[test]
    fn git_timeout_zero_invalid() {
        let e = HerdConfig::from_toml_str("[git]\ntimeout = \"0s\"\n").unwrap_err();
        assert!(
            matches!(&e, ConfigError::Invalid(m) if m.contains("git.timeout must be greater than 0"))
        );
    }

    #[test]
    fn config_rejects_bad_profile_id() {
        assert!(matches!(
            HerdConfig::from_toml_str("[profiles.Bad_Id]\nkind = \"claude\"\n"),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn empty_file_gives_spec_defaults() {
        let c = HerdConfig::from_toml_str("").unwrap();
        assert_eq!(c.project.main_branch, "main");
        assert_eq!(c.project.worktree_root, PathBuf::from(".herd/worktrees"));
        assert_eq!(c.project.max_parallel, 4);
        assert_eq!(c.project.approval_timeout, Duration::from_secs(30 * 60));
        assert_eq!(c.verify.timeout, Duration::from_secs(15 * 60));
        assert_eq!(c.merge.strategy, MergeStrategy::Rebase);
        assert!(c.profiles.is_empty());
    }

    #[test]
    fn merge_remote_must_be_a_name() {
        for bad in ["", "-oops", "--upload-pack=x"] {
            let e =
                HerdConfig::from_toml_str(&format!("[merge]\nremote = \"{bad}\"\n")).unwrap_err();
            assert!(
                e.to_string().contains(&format!(
                    "merge.remote must be a remote name, got \"{bad}\""
                )),
                "{e}"
            );
        }
    }

    #[test]
    fn merge_remote_defaults_to_origin() {
        let c = HerdConfig::from_toml_str("").unwrap();
        assert_eq!(c.merge.remote, "origin");
        let c = HerdConfig::from_toml_str("[merge]\nremote = \"up\"\n").unwrap();
        assert_eq!(c.merge.remote, "up");
    }

    #[test]
    fn profile_defaults_and_kind() {
        let c = HerdConfig::from_toml_str(
            "[profiles.claude-max]\nkind = \"claude\"\nconfig_dir = \"/x\"\n",
        )
        .unwrap();
        let p = &c.profiles["claude-max"];
        assert_eq!(p.kind, ProfileKind::Claude);
        assert_eq!(p.max_concurrent, 1);
    }

    #[test]
    fn sandbox_defaults_off() {
        let c = HerdConfig::from_toml_str("[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x\"\n")
            .unwrap();
        let p = &c.profiles["a"];
        assert!(!p.sandbox);
        assert!(p.sandbox_write.is_empty());
        let c = HerdConfig::from_toml_str(
            "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x\"\nsandbox = true\nsandbox_write = [\"/data\"]\n",
        )
        .unwrap();
        let p = &c.profiles["a"];
        assert!(p.sandbox);
        assert_eq!(p.sandbox_write, [PathBuf::from("/data")]);
    }

    #[test]
    fn sandbox_write_needs_sandbox() {
        for toml in [
            "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x\"\nsandbox_write = [\"/data\"]\n",
            // checked before the entries themselves
            "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x\"\nsandbox = false\nsandbox_write = [\"rel\"]\n",
        ] {
            match HerdConfig::from_toml_str(toml) {
                Err(ConfigError::Invalid(m)) => {
                    assert_eq!(m, "profiles.a.sandbox_write needs sandbox = true")
                }
                other => panic!("{toml}: {other:?}"),
            }
        }
    }

    #[test]
    fn sandbox_write_must_be_absolute() {
        for bad in ["rel/x", "/a/../b", ""] {
            let toml = format!(
                "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x\"\nsandbox = true\nsandbox_write = [\"/ok\", \"{bad}\"]\n"
            );
            match HerdConfig::from_toml_str(&toml) {
                Err(ConfigError::Invalid(m)) => assert_eq!(
                    m,
                    "profiles.a.sandbox_write entries must be absolute paths without .."
                ),
                other => panic!("{bad}: {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(matches!(
            HerdConfig::from_toml_str("[project]\nmax_paralel = 3\n"),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn rejects_invalid_values() {
        for bad in [
            "[project]\nmax_parallel = 0\n",
            "[profiles.a]\nkind = \"claude\"\nmax_concurrent = 0\n",
            "[routing]\nplanner = \"nope\"\n",
            "[profiles.l]\nkind = \"local\"\n",
            "[profiles.e]\nkind = \"exec\"\n",
        ] {
            assert!(
                matches!(HerdConfig::from_toml_str(bad), Err(ConfigError::Invalid(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn load_reads_file_and_reports_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("herd.toml");
        std::fs::write(&path, "[project]\nmax_parallel = 2\n").unwrap();
        assert_eq!(HerdConfig::load(&path).unwrap().project.max_parallel, 2);
        assert!(matches!(
            HerdConfig::load(&dir.path().join("missing.toml")),
            Err(ConfigError::Io(_))
        ));
    }

    #[test]
    fn isolation_dirs_must_be_absolute() {
        for (bad, key) in [
            (
                "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"~/.herd/profiles/a\"\n",
                "profiles.a.config_dir",
            ),
            (
                "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"rel/dir\"\n",
                "profiles.a.config_dir",
            ),
            (
                "[profiles.a]\nkind = \"codex\"\nhome = \"~/.herd/profiles/a\"\n",
                "profiles.a.home",
            ),
            (
                "[profiles.a]\nkind = \"local\"\nhome = \"x\"\nendpoint = \"u\"\nmodel = \"m\"\n",
                "profiles.a.home",
            ),
        ] {
            match HerdConfig::from_toml_str(bad) {
                Err(ConfigError::Invalid(m)) => {
                    assert!(m.contains(key), "{m}");
                    assert!(
                        m.contains("must be an absolute path (no ~ expansion)"),
                        "{m}"
                    );
                }
                other => panic!("{bad}: {other:?}"),
            }
        }
        assert!(
            HerdConfig::from_toml_str("[profiles.a]\nkind = \"codex\"\nhome = \"/abs/a\"\n")
                .is_ok()
        );
    }

    #[test]
    fn worktree_root_must_be_relative_without_dotdot() {
        for bad in ["\"\"", "\"/abs/wt\"", "\"../outside\"", "\"a/../../b\""] {
            let toml = format!("[project]\nworktree_root = {bad}\n");
            match HerdConfig::from_toml_str(&toml) {
                Err(ConfigError::Invalid(m)) => assert!(m.contains("project.worktree_root"), "{m}"),
                other => panic!("{toml}: {other:?}"),
            }
        }
        let ok = HerdConfig::from_toml_str("[project]\nworktree_root = \"wt/here\"\n").unwrap();
        assert_eq!(ok.project.worktree_root, PathBuf::from("wt/here"));
    }

    #[test]
    fn two_agy_without_home_invalid() {
        match HerdConfig::from_toml_str(
            "[profiles.a]\nkind = \"antigravity\"\n[profiles.b]\nkind = \"antigravity\"\n",
        ) {
            Err(ConfigError::Invalid(m)) => {
                assert!(
                    m.contains("profiles.b: only one antigravity profile may omit home"),
                    "{m}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn shared_home_invalid() {
        for toml in [
            "[profiles.a]\nkind = \"codex\"\nhome = \"/x\"\n[profiles.b]\nkind = \"antigravity\"\nhome = \"/x\"\n",
            "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x\"\n[profiles.b]\nkind = \"codex\"\nhome = \"/x\"\n",
        ] {
            match HerdConfig::from_toml_str(toml) {
                Err(ConfigError::Invalid(m)) => {
                    assert!(m.contains("profiles.a and profiles.b share /x"), "{m}")
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn nested_profile_paths_invalid() {
        let t = |a: &str, b: &str| {
            HerdConfig::from_toml_str(&format!(
                "[profiles.a]\nkind = \"codex\"\nhome = \"{a}\"\n[profiles.b]\nkind = \"claude\"\nconfig_dir = \"{b}\"\n"
            ))
        };
        match t("/x", "/x/y") {
            Err(ConfigError::Invalid(m)) => {
                assert!(m.contains("use nested paths /x and /x/y"), "{m}")
            }
            other => panic!("{other:?}"),
        }
        assert!(t("/x", "/xy").is_ok());
    }

    #[test]
    fn agy_with_and_without_home_ok() {
        assert!(
            HerdConfig::from_toml_str(
                "[profiles.a]\nkind = \"antigravity\"\n[profiles.b]\nkind = \"antigravity\"\nhome = \"/x/b\"\n[profiles.c]\nkind = \"antigravity\"\nhome = \"/x/c\"\n",
            )
            .is_ok()
        );
    }

    #[test]
    fn isolation_dirs_are_required() {
        for (bad, key) in [
            ("[profiles.a]\nkind = \"claude\"\n", "profiles.a.config_dir"),
            ("[profiles.a]\nkind = \"codex\"\n", "profiles.a.home"),
            (
                "[profiles.a]\nkind = \"local\"\nendpoint = \"u\"\nmodel = \"m\"\n",
                "profiles.a.home",
            ),
        ] {
            match HerdConfig::from_toml_str(bad) {
                Err(ConfigError::Invalid(m)) => assert!(m.contains(key), "{m}"),
                other => panic!("{bad}: {other:?}"),
            }
        }
    }

    #[test]
    fn blocking_approval_defaults_true() {
        let c = HerdConfig::from_toml_str(
            "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x/a\"\n[profiles.e]\nkind = \"exec\"\ncommand = [\"true\"]\n",
        )
        .unwrap();
        assert!(c.profiles["a"].blocking_approval);
        assert!(c.profiles["e"].blocking_approval);
        let c = HerdConfig::from_toml_str(
            "[profiles.a]\nkind = \"claude\"\nconfig_dir = \"/x/a\"\nblocking_approval = false\n",
        )
        .unwrap();
        assert!(!c.profiles["a"].blocking_approval);
    }

    #[test]
    fn blocking_approval_false_rejected_for_exec() {
        match HerdConfig::from_toml_str(
            "[profiles.e]\nkind = \"exec\"\ncommand = [\"true\"]\nblocking_approval = false\n",
        ) {
            Err(ConfigError::Invalid(m)) => assert_eq!(
                m,
                "profiles.e.blocking_approval applies only to agent CLIs, not exec"
            ),
            other => panic!("{other:?}"),
        }
        // `true` on exec is just the default spelled out.
        assert!(
            HerdConfig::from_toml_str(
                "[profiles.e]\nkind = \"exec\"\ncommand = [\"true\"]\nblocking_approval = true\n",
            )
            .is_ok()
        );
    }
}
