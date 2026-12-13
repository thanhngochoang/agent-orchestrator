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

/// Paths a sandboxed agent must never be able to write: the main working
/// tree (first), `.herd/` and the git common dir (when git can name it; a
/// common dir inside the repo is covered by the repo anyway).
pub fn protected_paths(paths: &HerdPaths) -> Vec<PathBuf> {
    let mut v = vec![paths.repo.clone(), paths.herd_dir.clone()];
    if let Ok(common) = herd_git::common_dir(&paths.repo) {
        v.push(common);
    }
    v
}

/// `Err(reason)` when a directory of `allowed` other than `worktree` is equal
/// to, contains or lies inside one of `protected` (whose first entry is the
/// repository root, named in the reason). Paths are compared canonicalised;
/// a path that cannot be canonicalised (missing) is skipped: a missing
/// required directory fails later in `prepare`.
pub fn check_overlap<'a>(
    allowed: impl IntoIterator<Item = &'a Path>,
    worktree: Option<&Path>,
    protected: &[PathBuf],
) -> Result<(), String> {
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    let protected: Vec<PathBuf> = protected.iter().filter_map(|p| canon(p)).collect();
    let Some(repo) = protected.first() else {
        return Ok(());
    };
    let worktree = worktree.and_then(canon);
    for a in allowed {
        let Some(a) = canon(a) else { continue };
        if worktree.as_ref() == Some(&a) {
            continue;
        }
        if protected
            .iter()
            .any(|p| p.starts_with(&a) || a.starts_with(p))
        {
            return Err(format!(
                "{} contains or is inside the repository {}; the agent could write the main \
                 working tree",
                herd_core::text::sanitise(&a.display().to_string()),
                herd_core::text::sanitise(&repo.display().to_string())
            ));
        }
    }
    Ok(())
}

/// Every directory of `spec` the agent may write beneath.
fn allowed_dirs(spec: &SandboxSpec) -> impl Iterator<Item = &Path> {
    spec.dirs
        .iter()
        .chain(&spec.optional_dirs)
        .chain(&spec.file_dirs)
        .map(PathBuf::as_path)
}

/// [`check_overlap`] for `spec`, whose worktree (exempt) is `worktree`.
pub fn check_spec(spec: &SandboxSpec, worktree: &Path, paths: &HerdPaths) -> Result<(), String> {
    check_overlap(allowed_dirs(spec), Some(worktree), &protected_paths(paths))
}

/// [`check_overlap`] for a run of `profile` before it has a worktree (which
/// always lies inside `.herd/`): the directories other than the worktree.
/// `Ok` for a profile without `sandbox = true`.
pub fn check_profile(profile: &ProfileConfig, paths: &HerdPaths) -> Result<(), String> {
    if !profile.sandbox {
        return Ok(());
    }
    let tmpdir = std::env::var_os("TMPDIR").map(PathBuf::from);
    let mut spec = spec_for(profile, &paths.herd_dir, paths, tmpdir.as_deref());
    spec.dirs.remove(0);
    check_overlap(allowed_dirs(&spec), None, &protected_paths(paths))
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
/// be used (no Landlock, a required path missing, an allowed directory
/// overlapping the repository). `$TMPDIR` is this process's, which the agent
/// inherits through the env allow-list.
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
    let spec = spec_for(profile, worktree, paths, tmpdir.as_deref());
    check_spec(&spec, worktree, paths)?;
    prepare(&spec).map(Some)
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

    /// A temp tree `<t>/{repo/.git, repo/.herd/worktrees/wt, other}`.
    fn overlap_tree() -> (tempfile::TempDir, PathBuf, Vec<PathBuf>) {
        let t = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(t.path()).unwrap();
        let repo = root.join("repo");
        for d in ["repo/.git", "repo/.herd/worktrees/wt", "other"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let protected = vec![repo.clone(), repo.join(".herd"), repo.join(".git")];
        (t, root, protected)
    }

    fn overlap_reason(allowed: &Path, repo: &Path) -> String {
        format!(
            "{} contains or is inside the repository {}; the agent could write the main working tree",
            allowed.display(),
            repo.display()
        )
    }

    #[test]
    fn overlap_repo_under_allowed_dir() {
        let (_t, root, protected) = overlap_tree();
        let wt = root.join("repo/.herd/worktrees/wt");
        let got = check_overlap([wt.as_path(), root.as_path()], Some(&wt), &protected);
        assert_eq!(got, Err(overlap_reason(&root, &protected[0])));
        // The repo itself as an allowed dir.
        let got = check_overlap([protected[0].as_path()], Some(&wt), &protected);
        assert_eq!(got, Err(overlap_reason(&protected[0], &protected[0])));
    }

    #[test]
    fn overlap_allowed_dir_under_repo() {
        let (_t, root, protected) = overlap_tree();
        let wt = root.join("repo/.herd/worktrees/wt");
        let git = root.join("repo/.git");
        let got = check_overlap([git.as_path()], Some(&wt), &protected);
        assert_eq!(got, Err(overlap_reason(&git, &protected[0])));
        // Without a worktree exemption, the worktree is inside the repo too.
        let got = check_overlap([wt.as_path()], None, &protected);
        assert_eq!(got, Err(overlap_reason(&wt, &protected[0])));
    }

    #[test]
    fn overlap_worktree_and_unrelated_dirs_are_fine() {
        let (_t, root, protected) = overlap_tree();
        let wt = root.join("repo/.herd/worktrees/wt");
        let other = root.join("other");
        let missing = root.join("missing");
        let got = check_overlap(
            [
                wt.as_path(),
                other.as_path(),
                missing.as_path(),
                Path::new("/dev"),
            ],
            Some(&wt),
            &protected,
        );
        assert_eq!(got, Ok(()));
    }

    #[test]
    fn overlap_symlinked_allowed_dir_onto_repo_is_caught() {
        let (_t, root, protected) = overlap_tree();
        let wt = root.join("repo/.herd/worktrees/wt");
        let link = root.join("other/link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let got = check_overlap([link.as_path()], Some(&wt), &protected);
        // Reported by its target.
        assert_eq!(got, Err(overlap_reason(&root, &protected[0])));
    }

    #[test]
    fn check_profile_catches_sandbox_write_above_repo() {
        let (_t, root, _) = overlap_tree();
        let paths = HerdPaths::for_repo(root.join("repo"), root.join("home"));
        let toml = |w: &Path| {
            format!(
                "kind = \"exec\"\ncommand = [\"sh\"]\nsandbox = true\nsandbox_write = [{}]\n",
                toml_edit::Value::from(w.to_str().unwrap())
            )
        };
        // `sandbox_write` comes before /tmp and $TMPDIR (which may hold this
        // temp tree too), so it is the one reported.
        let got = check_profile(&profile(&toml(&root)), &paths);
        assert_eq!(got, Err(overlap_reason(&root, &root.join("repo"))));
        // Not sandboxed: nothing to check.
        let off = profile("kind = \"exec\"\ncommand = [\"sh\"]\n");
        assert_eq!(check_profile(&off, &paths), Ok(()));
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
