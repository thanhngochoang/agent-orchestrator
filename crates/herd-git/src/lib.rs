//! Worktree manager: shells out to `git` (always `git -C <dir>`, never prompting).

use herd_core::ids::{ProfileId, TaskId};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("not inside a git repository")]
    NotARepo,
    #[error("unknown revision or no commits yet: {0}")]
    UnknownRev(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("git {args} failed: {stderr}")]
    Command { args: String, stderr: String },
    #[error("failed to run git: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

struct Out {
    ok: bool,
    stdout: Vec<u8>,
    stderr: String,
    args: String,
}

fn run(dir: &Path, args: &[&str]) -> Result<Out, GitError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()?;
    Ok(Out {
        ok: out.status.success(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        args: args.join(" "),
    })
}

fn run_ok(dir: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    let o = run(dir, args)?;
    if o.ok {
        Ok(o.stdout)
    } else {
        Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        })
    }
}

pub fn repo_root(cwd: &Path) -> Result<PathBuf, GitError> {
    let o = run(cwd, &["rev-parse", "--show-toplevel"])?;
    if o.ok {
        Ok(PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
    } else if o.stderr.contains("not a git repository") {
        Err(GitError::NotARepo)
    } else {
        Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        })
    }
}

pub fn resolve_commit(repo: &Path, rev: &str) -> Result<String, GitError> {
    if rev.starts_with('-') {
        return Err(GitError::UnknownRev(rev.to_string()));
    }
    let spec = format!("{rev}^{{commit}}");
    let o = run(repo, &["rev-parse", "--verify", "--quiet", &spec])?;
    if o.ok {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(GitError::UnknownRev(rev.to_string()))
    }
}

fn branch_exists(repo: &Path, branch: &str) -> Result<bool, GitError> {
    let refname = format!("refs/heads/{branch}");
    Ok(run(repo, &["show-ref", "--verify", "--quiet", &refname])?.ok)
}

pub fn create_worktree(
    repo: &Path,
    worktree_root: &Path,
    task: &TaskId,
    profile: &ProfileId,
    base_rev: &str,
) -> Result<Worktree, GitError> {
    let base_commit = resolve_commit(repo, base_rev)?;
    let branch = format!("herd/{task}/{profile}");
    let path = repo.join(worktree_root).join(format!("{task}-{profile}"));
    if path.exists() {
        return Err(GitError::AlreadyExists(path.display().to_string()));
    }
    if branch_exists(repo, &branch)? {
        return Err(GitError::AlreadyExists(branch));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let path_s = path.to_string_lossy();
    run_ok(
        repo,
        &["worktree", "add", "-b", &branch, &path_s, &base_commit],
    )?;
    Ok(Worktree {
        path,
        branch,
        base_commit,
    })
}

pub fn remove_worktree(
    repo: &Path,
    path: &Path,
    delete_branch: Option<&str>,
) -> Result<(), GitError> {
    if path.exists() {
        let path_s = path.to_string_lossy();
        run_ok(repo, &["worktree", "remove", "--force", &path_s])?;
    }
    run_ok(repo, &["worktree", "prune"])?;
    if let Some(branch) = delete_branch
        && branch_exists(repo, branch)?
    {
        run_ok(repo, &["branch", "-D", branch])?;
    }
    Ok(())
}

/// Stages everything inside the worktree (never the main tree) and returns the
/// binary-safe diff (raw bytes, may be non-UTF-8) against `base_commit`.
pub fn worktree_diff(worktree: &Path, base_commit: &str) -> Result<Vec<u8>, GitError> {
    run_ok(worktree, &["add", "-A"])?;
    run_ok(
        worktree,
        &[
            "diff",
            "--cached",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            base_commit,
        ],
    )
}
