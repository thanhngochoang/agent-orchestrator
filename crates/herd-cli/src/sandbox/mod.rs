//! Write sandbox for agent processes (Linux Landlock).
//!
//! The ruleset is built in the parent by [`prepare`] (everything that
//! allocates or opens files happens there); [`apply`] only installs a
//! `pre_exec` hook that sets `no_new_privs` and restricts the child with the
//! prepared ruleset fd. Only write rights are handled: reading and executing
//! stay unrestricted. The parent itself is never restricted.

use crate::paths::HerdPaths;
use herd_core::config::{ProfileConfig, ProfileKind};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod landlock;

/// What a sandboxed agent may write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxSpec {
    /// Full write rights beneath; each must exist.
    pub dirs: Vec<PathBuf>,
    /// Full write rights beneath; skipped when missing.
    pub optional_dirs: Vec<PathBuf>,
    /// Writing existing files beneath only (`/dev`).
    pub file_dirs: Vec<PathBuf>,
    /// Writing the file itself only; each must exist.
    pub files: Vec<PathBuf>,
}

/// The paths a run of `profile` in `worktree` may write. `tmpdir` is the
/// agent's `$TMPDIR`, used only when absolute.
pub fn spec_for(
    profile: &ProfileConfig,
    worktree: &Path,
    paths: &HerdPaths,
    tmpdir: Option<&Path>,
) -> SandboxSpec {
    let mut dirs = vec![worktree.to_path_buf()];
    dirs.extend(profile.config_dir.iter().cloned());
    dirs.extend(profile.home.iter().cloned());
    dirs.extend(profile.sandbox_write.iter().cloned());
    let mut optional_dirs: Vec<PathBuf> = ["/tmp", "/var/tmp", "/dev/shm"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if let Some(t) = tmpdir.filter(|t| t.is_absolute()) {
        optional_dirs.push(t.to_path_buf());
    }
    // `herd __mcp` runs as a child of agy and writes the DB.
    let files = if profile.kind == ProfileKind::Antigravity {
        let with = |suffix: &str| {
            let mut s = OsString::from(paths.db.as_os_str());
            s.push(suffix);
            PathBuf::from(s)
        };
        vec![paths.db.clone(), with("-wal"), with("-shm")]
    } else {
        vec![]
    };
    SandboxSpec {
        dirs,
        optional_dirs,
        file_dirs: vec![PathBuf::from("/dev")],
        files,
    }
}

#[cfg(not(target_os = "linux"))]
fn off_linux() -> String {
    format!(
        "the sandbox needs Linux (Landlock); this system is {}",
        std::env::consts::OS
    )
}

/// `Ok(abi)` when the sandbox can be used, else the reason it cannot.
pub fn availability() -> Result<u32, String> {
    #[cfg(target_os = "linux")]
    {
        landlock::abi().map_err(landlock::unavailable)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(off_linux())
    }
}

/// A ruleset ready to be applied to a child. Keep it alive until `spawn()`
/// has returned.
pub struct Prepared {
    #[cfg(target_os = "linux")]
    fd: std::os::fd::OwnedFd,
    #[cfg(not(target_os = "linux"))]
    never: std::convert::Infallible,
}

/// Builds the ruleset for `spec`. `Err` is the reason for
/// `cannot sandbox the agent: {reason}`.
pub fn prepare(spec: &SandboxSpec) -> Result<Prepared, String> {
    #[cfg(target_os = "linux")]
    {
        landlock::prepare(spec).map(|fd| Prepared { fd })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = spec;
        Err(off_linux())
    }
}

/// Restricts the process `cmd` will spawn (and all its descendants).
pub fn apply(cmd: &mut tokio::process::Command, p: &Prepared) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        landlock::apply(cmd, p.fd.as_raw_fd());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cmd;
        match p.never {}
    }
}

/// The ruleset for an agent of `profile` running in `worktree`, or `None`
/// when the profile is not sandboxed. `Err` is the reason the sandbox cannot
/// be used (no Landlock, a required path missing). `$TMPDIR` is this
/// process's, which the agent inherits through the env allow-list.
pub fn prepare_for(
    profile: &ProfileConfig,
    worktree: &Path,
    paths: &HerdPaths,
) -> Result<Option<Prepared>, String> {
    if !profile.sandbox {
        return Ok(None);
    }
    availability()?;
    let tmpdir = std::env::var_os("TMPDIR").map(PathBuf::from);
    prepare(&spec_for(profile, worktree, paths, tmpdir.as_deref())).map(Some)
}

/// Error of a run whose sandbox could not be prepared; the supervisor
/// records `Failed(SandboxUnavailable)` and leaves the profile status alone.
#[derive(Debug)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot sandbox the agent: {}", self.0)
    }
}

impl std::error::Error for Unavailable {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::HerdPaths;
    use herd_core::config::{HerdConfig, ProfileConfig};
    use std::path::{Path, PathBuf};

    fn profile(toml: &str) -> ProfileConfig {
        let c = HerdConfig::from_toml_str(&format!("[profiles.a]\n{toml}")).unwrap();
        c.profiles["a"].clone()
    }

    fn paths() -> HerdPaths {
        HerdPaths {
            repo: "/repo".into(),
            herd_dir: "/repo/.herd".into(),
            config: "/repo/herd.toml".into(),
            db: "/repo/.herd/herd.db".into(),
            runs: "/repo/.herd/runs".into(),
            herd_home: "/home/u/.herd".into(),
        }
    }

    fn pb(v: &[&str]) -> Vec<PathBuf> {
        v.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn spec_for_claude() {
        let p = profile(
            "kind = \"claude\"\nconfig_dir = \"/cfg\"\nsandbox = true\nsandbox_write = [\"/x1\", \"/x2\"]\n",
        );
        let s = spec_for(&p, Path::new("/wt"), &paths(), Some(Path::new("/tmpdir")));
        assert_eq!(s.dirs, pb(&["/wt", "/cfg", "/x1", "/x2"]));
        assert_eq!(
            s.optional_dirs,
            pb(&["/tmp", "/var/tmp", "/dev/shm", "/tmpdir"])
        );
        assert_eq!(s.file_dirs, pb(&["/dev"]));
        assert!(s.files.is_empty());
    }

    #[test]
    fn spec_for_antigravity_adds_db_files() {
        let p = profile("kind = \"antigravity\"\nhome = \"/agyhome\"\nsandbox = true\n");
        let s = spec_for(&p, Path::new("/wt"), &paths(), None);
        assert_eq!(s.dirs, pb(&["/wt", "/agyhome"]));
        assert_eq!(s.optional_dirs, pb(&["/tmp", "/var/tmp", "/dev/shm"]));
        assert_eq!(s.file_dirs, pb(&["/dev"]));
        assert_eq!(
            s.files,
            pb(&[
                "/repo/.herd/herd.db",
                "/repo/.herd/herd.db-wal",
                "/repo/.herd/herd.db-shm"
            ])
        );
    }

    #[test]
    fn spec_for_exec_without_dirs() {
        let p = profile(
            "kind = \"exec\"\ncommand = [\"sh\"]\nsandbox = true\nsandbox_write = [\"/w\"]\n",
        );
        let s = spec_for(&p, Path::new("/wt"), &paths(), None);
        assert_eq!(s.dirs, pb(&["/wt", "/w"]));
        assert!(s.files.is_empty());
    }

    #[test]
    fn spec_for_ignores_relative_tmpdir() {
        let p = profile("kind = \"codex\"\nhome = \"/ch\"\nsandbox = true\n");
        let s = spec_for(&p, Path::new("/wt"), &paths(), Some(Path::new("rel")));
        assert_eq!(s.dirs, pb(&["/wt", "/ch"]));
        assert_eq!(s.optional_dirs, pb(&["/tmp", "/var/tmp", "/dev/shm"]));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn availability_off_linux() {
        let want = format!(
            "the sandbox needs Linux (Landlock); this system is {}",
            std::env::consts::OS
        );
        assert_eq!(availability(), Err(want.clone()));
        let spec = SandboxSpec {
            dirs: vec![],
            optional_dirs: vec![],
            file_dirs: vec![],
            files: vec![],
        };
        assert_eq!(prepare(&spec).err(), Some(want));
    }
}
