//! Locations of per-repo and per-user herd state.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

#[derive(Debug, Clone)]
pub struct HerdPaths {
    pub repo: PathBuf,
    pub herd_dir: PathBuf,
    pub config: PathBuf,
    pub db: PathBuf,
    pub runs: PathBuf,
    pub herd_home: PathBuf,
}

impl HerdPaths {
    /// Resolve paths for the repo containing `cwd` (its main working tree, also
    /// from inside a linked worktree such as a run's). Creates nothing.
    pub fn discover(cwd: &Path) -> Result<Self> {
        let repo = herd_git::main_repo_root(cwd).map_err(|e| match e {
            herd_git::GitError::NotARepo => anyhow!(
                "not a git repository: {} (run herd inside a git repository)",
                cwd.display()
            ),
            other => anyhow::Error::new(other),
        })?;
        let herd_home = match std::env::var_os("HERD_HOME") {
            Some(h) if !h.is_empty() => {
                let h = PathBuf::from(h);
                if !h.is_absolute() {
                    bail!("HERD_HOME must be an absolute path, got {}", h.display());
                }
                h
            }
            _ => {
                let home = std::env::var_os("HOME")
                    .context("HOME is not set and HERD_HOME was not given")?;
                PathBuf::from(home).join(".herd")
            }
        };
        Ok(Self::for_repo(repo, herd_home))
    }

    pub fn for_repo(repo: PathBuf, herd_home: PathBuf) -> Self {
        let herd_dir = repo.join(".herd");
        Self {
            config: repo.join("herd.toml"),
            db: herd_dir.join("herd.db"),
            runs: herd_dir.join("runs"),
            herd_dir,
            repo,
            herd_home,
        }
    }

    /// Whether herd has ever stored state for this repo.
    pub fn has_state(&self) -> bool {
        self.db.exists()
    }

    /// Create `.herd/` and `.herd/runs/` (needed before writing state), plus a
    /// `.herd/.gitignore` holding `*` so git never picks up herd's state.
    pub fn ensure_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.runs)
            .with_context(|| format!("cannot create {}", self.runs.display()))?;
        let ignore = self.herd_dir.join(".gitignore");
        if !ignore.exists() {
            std::fs::write(&ignore, "*\n")
                .with_context(|| format!("cannot write {}", ignore.display()))?;
        }
        Ok(())
    }
}
