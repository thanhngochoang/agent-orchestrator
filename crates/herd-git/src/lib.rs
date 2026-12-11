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
    #[error("{0}")]
    Unsupported(String),
    /// herd refused to touch the repository (e.g. uncommitted changes).
    #[error("{0}")]
    Refused(String),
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
    code: Option<i32>,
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
        .env("GIT_EDITOR", "true")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()?;
    Ok(Out {
        ok: out.status.success(),
        code: out.status.code(),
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

/// Root of the repository's **main** working tree, also when `cwd` is inside a
/// linked worktree (where `--show-toplevel` would return the worktree itself).
///
/// Derived from `--git-common-dir`, whose parent is the main working tree when
/// it is named `.git`. A main worktree with a separated git dir (common dir ==
/// git dir) falls back to `--show-toplevel`. Bare repositories and linked
/// worktrees of a repo with a separated git dir are rejected.
pub fn main_repo_root(cwd: &Path) -> Result<PathBuf, GitError> {
    let o = run(
        cwd,
        &[
            "rev-parse",
            "--is-bare-repository",
            "--absolute-git-dir",
            "--path-format=absolute",
            "--git-common-dir",
        ],
    )?;
    if !o.ok {
        return Err(if o.stderr.contains("not a git repository") {
            GitError::NotARepo
        } else {
            GitError::Command {
                args: o.args,
                stderr: o.stderr,
            }
        });
    }
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let mut lines = text.lines().map(str::trim);
    let (Some(bare), Some(git_dir), Some(common)) = (lines.next(), lines.next(), lines.next())
    else {
        return Err(GitError::Command {
            args: o.args,
            stderr: format!("unexpected output: {text:?}"),
        });
    };
    if bare == "true" {
        return Err(GitError::Unsupported(
            "bare repositories are not supported (run herd inside a working tree)".into(),
        ));
    }
    let common = PathBuf::from(common);
    if common.file_name().is_some_and(|n| n == ".git")
        && let Some(parent) = common.parent()
    {
        return Ok(parent.to_path_buf());
    }
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    if same(Path::new(git_dir), &common) {
        // Main worktree whose git dir lives elsewhere (`--separate-git-dir`).
        return repo_root(cwd);
    }
    Err(GitError::Unsupported(format!(
        "cannot locate the main working tree: git common dir {} is not named .git \
         (run herd from the main working tree)",
        common.display()
    )))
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
    // Without its own `.git`, git would walk up and stage the *enclosing* repo.
    if !worktree.join(".git").exists() {
        return Err(GitError::NotARepo);
    }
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

/// Stages everything in the worktree and commits it with `message`, bypassing
/// every hook (`core.hooksPath=/dev/null`, `--no-verify`): the agent may have
/// changed the repo's hooks or config, and herd must not run that code.
/// Uses the user's git identity. Returns `false` when there was nothing to commit.
pub fn commit_all(worktree: &Path, message: &str) -> Result<bool, GitError> {
    // Without its own `.git`, git would walk up and commit to the *enclosing* repo.
    if !worktree.join(".git").exists() {
        return Err(GitError::NotARepo);
    }
    run_ok(worktree, &["add", "-A"])?;
    let staged = run(worktree, &["diff", "--cached", "--quiet"])?;
    match staged.code {
        Some(0) => return Ok(false),
        Some(1) => {}
        _ => {
            return Err(GitError::Command {
                args: staged.args,
                stderr: staged.stderr,
            });
        }
    }
    run_ok(
        worktree,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--no-verify",
            "--quiet",
            "-m",
            message,
        ],
    )?;
    Ok(true)
}

/// `git -c core.hooksPath=/dev/null <args>`: for herd's own operations on
/// branches. Hooks are repo-shared (an agent may have changed them), and
/// herd must not run that code.
fn run_nohooks(dir: &Path, args: &[&str]) -> Result<Out, GitError> {
    let mut all = vec!["-c", "core.hooksPath=/dev/null"];
    all.extend_from_slice(args);
    run(dir, &all)
}

fn run_nohooks_ok(dir: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    let o = run_nohooks(dir, args)?;
    if o.ok {
        Ok(o.stdout)
    } else {
        Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        })
    }
}

fn stdout_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebaseOutcome {
    Done,
    /// The rebase was aborted; the conflicting files, joined with ", ".
    Conflict(String),
}

/// Whether a rebase is in progress in `worktree` (its own git dir).
fn rebase_in_progress(worktree: &Path) -> Result<bool, GitError> {
    for name in ["rebase-merge", "rebase-apply"] {
        let p = stdout_line(&run_ok(worktree, &["rev-parse", "--git-path", name])?);
        if worktree.join(p).exists() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Rebases the branch checked out in `worktree` onto `onto`, non-interactively
/// and without hooks. On a conflict the rebase is aborted (the branch is back
/// where it was) and the conflicting files are returned.
pub fn rebase(worktree: &Path, onto: &str) -> Result<RebaseOutcome, GitError> {
    if !worktree.join(".git").exists() {
        return Err(GitError::NotARepo);
    }
    let o = run_nohooks(
        worktree,
        &[
            // Config, not `--no-update-refs` (git >= 2.38): older git ignores it.
            "-c",
            "rebase.updateRefs=false",
            "rebase",
            "--no-autostash",
            "--quiet",
            onto,
        ],
    )?;
    if o.ok {
        return Ok(RebaseOutcome::Done);
    }
    if !rebase_in_progress(worktree)? {
        return Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        });
    }
    let files = run_ok(worktree, &["diff", "--name-only", "--diff-filter=U"]);
    run_nohooks_ok(worktree, &["rebase", "--abort"])?;
    let files = String::from_utf8_lossy(&files?)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if files.is_empty() {
        // Stopped for another reason (e.g. an empty commit); still aborted.
        return Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        });
    }
    Ok(RebaseOutcome::Conflict(files))
}

/// Full commit id at the tip of local branch `branch`.
pub fn branch_head(repo: &Path, branch: &str) -> Result<String, GitError> {
    resolve_commit(repo, &format!("refs/heads/{branch}"))
}

/// Number of commits reachable from `to` but not from `from`.
pub fn count_commits(repo: &Path, from: &str, to: &str) -> Result<u32, GitError> {
    let range = format!("{from}..{to}");
    let out = stdout_line(&run_ok(repo, &["rev-list", "--count", &range, "--"])?);
    out.parse().map_err(|_| GitError::Command {
        args: format!("rev-list --count {range}"),
        stderr: format!("unexpected output: {out:?}"),
    })
}

/// Moves `main` to `branch`, fast-forward only, without hooks. When the main
/// working tree has `main` checked out, the merge happens there and is refused
/// while tracked files have uncommitted changes; otherwise only the ref moves
/// (`git fetch . <branch>:<main>`, which refuses a non-fast-forward).
pub fn fast_forward(repo: &Path, main: &str, branch: &str) -> Result<(), GitError> {
    let main_ref = format!("refs/heads/{main}");
    let branch_ref = format!("refs/heads/{branch}");
    let head = run(repo, &["symbolic-ref", "-q", "HEAD"])?;
    if head.ok && stdout_line(&head.stdout) == main_ref {
        let status = run_ok(repo, &["status", "--porcelain", "--untracked-files=no"])?;
        if !status.iter().all(u8::is_ascii_whitespace) {
            return Err(GitError::Refused(
                "main working tree has uncommitted changes; commit or stash them first".into(),
            ));
        }
        run_nohooks_ok(
            repo,
            &["merge", "--ff-only", "--no-edit", "--quiet", &branch_ref],
        )?;
    } else {
        let refspec = format!("{branch_ref}:{main_ref}");
        run_nohooks_ok(
            repo,
            &[
                // Config, not `--no-write-fetch-head` (git >= 2.29).
                "-c",
                "fetch.writeFetchHead=false",
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-recurse-submodules",
                ".",
                &refspec,
            ],
        )?;
    }
    Ok(())
}

/// Deletes local branch `branch` (`git branch -D`, without hooks). Only call
/// it once the branch has been merged.
pub fn delete_branch(repo: &Path, branch: &str) -> Result<(), GitError> {
    run_nohooks_ok(repo, &["branch", "-D", "--", branch])?;
    Ok(())
}
