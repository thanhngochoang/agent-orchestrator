//! Worktree manager: shells out to `git` (always `git -C <dir>`, never prompting).
//!
//! Every git call on a run's worktree goes through a [`RunTree`]: an explicit
//! `GIT_DIR`/`GIT_WORK_TREE` derived from the **main** repository, so herd never
//! trusts the worktree's agent-writable `.git` pointer file.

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
    /// `left_behind`: the git dir's `index.lock`, when the killed git left
    /// it (herd never deletes it).
    /// `lock_preexisting`: the lock was already there before the command
    /// started, so the killed git is not to blame.
    #[error(
        "git {args} timed out after {secs} s{}",
        lock_note(.left_behind.as_deref(), *.lock_preexisting)
    )]
    Timeout {
        args: String,
        secs: u64,
        left_behind: Option<PathBuf>,
        lock_preexisting: bool,
    },
    /// git (or a child such as ssh) stopped trying to read the terminal.
    #[error(
        "git {args} needs terminal input (an ssh passphrase or host key prompt?); \
         add the key to ssh-agent or run the command yourself"
    )]
    NeedsTerminal { args: String },
    /// herd's own operation failed half-way and could not be undone; the
    /// message says how to recover.
    #[error("{0}")]
    Stuck(String),
    #[error("failed to run git: {0}")]
    Io(#[from] std::io::Error),
}

pub mod proc;

/// The suffix of a timeout error naming a lock file the killed git left.
fn lock_note(left_behind: Option<&Path>, preexisting: bool) -> String {
    match left_behind {
        Some(p) if preexisting => format!(
            "; {} exists (it was already there when this git command started): another git \
             process may be running; remove it only once none is, then check git status",
            p.display()
        ),
        Some(p) => format!(
            "; {} exists: the killed git left it behind, or another git process created it \
             meanwhile; remove it once no git process is running, then check git status",
            p.display()
        ),
        None => String::new(),
    }
}

/// The git dir a command on `dir` (or on `tree`) uses, found without running
/// git: the run tree's git dir, else `dir/.git` (a directory, or a file
/// `gitdir: <path>`).
fn git_dir_of(dir: &Path, tree: Option<&RunTree>) -> Option<PathBuf> {
    if let Some(t) = tree {
        return Some(t.git_dir.clone());
    }
    let dot = dir.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let target = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
    Some(if target.is_absolute() {
        target
    } else {
        dir.join(target)
    })
}

/// The `index.lock` a killed git left in the git dir of `dir`/`tree`, if any.
fn stale_index_lock(dir: &Path, tree: Option<&RunTree>) -> Option<PathBuf> {
    let lock = git_dir_of(dir, tree)?.join("index.lock");
    lock.exists().then_some(lock)
}

static COMMAND_TIMEOUT_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(300_000);

/// Deadline for each git (and gh) command herd runs; default 300 s. A zero
/// duration is clamped to 1 ms.
pub fn set_command_timeout(d: std::time::Duration) {
    let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1);
    COMMAND_TIMEOUT_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

pub fn command_timeout() -> std::time::Duration {
    std::time::Duration::from_millis(COMMAND_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed))
}

#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
    /// The worktree's git dir (`<common-dir>/worktrees/<name>`), as found from
    /// the main repository right after `git worktree add`.
    pub git_dir: PathBuf,
}

impl Worktree {
    /// The handle herd's own git operations on this worktree use.
    pub fn tree(&self) -> RunTree {
        RunTree {
            path: self.path.clone(),
            git_dir: self.git_dir.clone(),
            branch: self.branch.clone(),
        }
    }
}

/// A run's linked worktree as herd addresses it: git runs with an explicit
/// git dir and work tree, never discovering them through the worktree's
/// `.git` file (which the agent can rewrite).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTree {
    pub path: PathBuf,
    pub git_dir: PathBuf,
    /// The run's branch (without `refs/heads/`), which must be checked out.
    pub branch: String,
}

struct Out {
    ok: bool,
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
    args: String,
}

/// Inherited variables that would redirect git away from the repository herd
/// means (herd sets `GIT_DIR`/`GIT_WORK_TREE` itself for a [`RunTree`]).
const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

fn run(dir: &Path, args: &[&str]) -> Result<Out, GitError> {
    git_cmd(dir, None, args)
}

/// Runs git on a run's worktree with its explicit git dir and work tree.
fn run_in(t: &RunTree, args: &[&str]) -> Result<Out, GitError> {
    git_cmd(&t.path, Some(t), args)
}

fn run_in_ok(t: &RunTree, args: &[&str]) -> Result<Vec<u8>, GitError> {
    ok_or_err(run_in(t, args)?)
}

fn git_cmd(dir: &Path, tree: Option<&RunTree>, args: &[&str]) -> Result<Out, GitError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        // An fsmonitor hook from repo config would be run by status/add/diff.
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("LC_ALL", "C");
    for v in SCRUBBED_ENV {
        cmd.env_remove(v);
    }
    if let Some(t) = tree {
        cmd.env("GIT_DIR", &t.git_dir).env("GIT_WORK_TREE", &t.path);
    }
    let timeout = command_timeout();
    let lock_before = stale_index_lock(dir, tree).is_some();
    let out = proc::output_with_timeout(&mut cmd, timeout).map_err(|e| match e {
        proc::RunError::Io(e) => GitError::Io(e),
        proc::RunError::NeedsTerminal => GitError::NeedsTerminal {
            args: args.join(" "),
        },
        proc::RunError::TimedOut => GitError::Timeout {
            args: args.join(" "),
            secs: timeout.as_secs(),
            left_behind: stale_index_lock(dir, tree),
            lock_preexisting: lock_before,
        },
    })?;
    Ok(Out {
        ok: out.status.success(),
        code: out.status.code(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        args: args.join(" "),
    })
}

fn run_ok(dir: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    ok_or_err(run(dir, args)?)
}

fn ok_or_err(o: Out) -> Result<Vec<u8>, GitError> {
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
    let git_dir = worktree_git_dir(repo, &path)?;
    Ok(Worktree {
        path,
        branch,
        base_commit,
        git_dir,
    })
}

/// Absolute common git dir of the main repository at `repo`.
pub fn common_dir(repo: &Path) -> Result<PathBuf, GitError> {
    let out = run_ok(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(PathBuf::from(stdout_line(&out)))
}

/// The git dir git created for the linked worktree at `path`, found from the
/// main repository: the entry of `<common-dir>/worktrees/` whose `gitdir`
/// file names `<path>/.git`. Never reads the worktree's own `.git` file.
fn worktree_git_dir(repo: &Path, path: &Path) -> Result<PathBuf, GitError> {
    let gone = || GitError::Refused(format!("no git worktree registered at {}", path.display()));
    let want = path.canonicalize().map_err(|_| gone())?;
    let admin = common_dir(repo)?.join("worktrees");
    // `git worktree add` names it after the directory unless that is taken.
    let mut candidates: Vec<PathBuf> = path
        .file_name()
        .map(|n| admin.join(n))
        .into_iter()
        .collect();
    if let Ok(entries) = std::fs::read_dir(&admin) {
        candidates.extend(entries.filter_map(|e| e.ok().map(|e| e.path())));
    }
    for cand in candidates {
        let Ok(text) = std::fs::read_to_string(cand.join("gitdir")) else {
            continue;
        };
        let pointer = PathBuf::from(text.trim());
        let matches = pointer.file_name().is_some_and(|n| n == ".git")
            && pointer
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .is_some_and(|p| p == want);
        if matches {
            return Ok(cand);
        }
    }
    Err(gone())
}

/// Opens the run worktree at `path` (branch `branch`) of the main repository
/// `repo`, with its git dir derived from `repo`.
pub fn run_tree(repo: &Path, path: &Path, branch: &str) -> Result<RunTree, GitError> {
    Ok(RunTree {
        path: path.to_path_buf(),
        git_dir: worktree_git_dir(repo, path)?,
        branch: branch.to_string(),
    })
}

/// Refuses unless the worktree's HEAD is the run's own branch.
fn check_head(t: &RunTree) -> Result<(), GitError> {
    if !t.path.is_dir() || !t.git_dir.is_dir() {
        return Err(GitError::NotARepo);
    }
    let want = format!("refs/heads/{}", t.branch);
    let head = run_in(t, &["symbolic-ref", "-q", "HEAD"])?;
    let got = stdout_line(&head.stdout);
    if !head.ok || got != want {
        let got = if got.is_empty() {
            "detached".into()
        } else {
            got
        };
        return Err(GitError::Refused(format!(
            "worktree {} has {got} checked out, not {want}; refusing to commit",
            t.path.display()
        )));
    }
    Ok(())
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
pub fn worktree_diff(t: &RunTree, base_commit: &str) -> Result<Vec<u8>, GitError> {
    if !t.path.is_dir() || !t.git_dir.is_dir() {
        return Err(GitError::NotARepo);
    }
    run_in_ok(t, &["add", "-A"])?;
    run_in_ok(
        t,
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

/// Paths with uncommitted changes in the worktree (tracked and untracked, as
/// `git status --porcelain -z` names them), raw from git: sanitise before
/// printing.
pub fn changed_paths(t: &RunTree) -> Result<Vec<String>, GitError> {
    if !t.path.is_dir() || !t.git_dir.is_dir() {
        return Err(GitError::NotARepo);
    }
    let out = run_in_ok(t, &["status", "--porcelain", "-z", "--untracked-files=all"])?;
    let mut paths = Vec::new();
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        if f.len() < 4 {
            continue;
        }
        let (xy, path) = (&f[..2], &f[3..]);
        paths.push(String::from_utf8_lossy(path).into_owned());
        // A rename/copy is followed by its source path.
        if xy.contains(&b'R') || xy.contains(&b'C') {
            fields.next();
        }
    }
    Ok(paths)
}

/// Stages everything in the worktree and commits it with `message`, bypassing
/// every hook (`core.hooksPath=/dev/null`, `--no-verify`): the agent may have
/// changed the repo's hooks or config, and herd must not run that code.
/// Refuses unless the run's branch is checked out. Uses the user's git
/// identity. Returns `false` when there was nothing to commit.
pub fn commit_all(t: &RunTree, message: &str) -> Result<bool, GitError> {
    check_head(t)?;
    run_in_ok(t, &["add", "-A"])?;
    let staged = run_in(t, &["diff", "--cached", "--quiet"])?;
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
    run_in_ok(
        t,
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

/// Whether a rebase is in progress in the worktree's own git dir.
fn rebase_in_progress(t: &RunTree) -> bool {
    ["rebase-merge", "rebase-apply"]
        .iter()
        .any(|name| t.git_dir.join(name).exists())
}

/// `run_in` with hooks disabled.
fn run_in_nohooks(t: &RunTree, args: &[&str]) -> Result<Out, GitError> {
    let mut all = vec!["-c", "core.hooksPath=/dev/null"];
    all.extend_from_slice(args);
    run_in(t, &all)
}

/// Rebases the run's branch (checked out in the worktree) onto `onto`,
/// non-interactively and without hooks. On a conflict the rebase is aborted
/// (the branch is back where it was) and the conflicting files are returned
/// (quoted by git where unusual; sanitise before printing).
pub fn rebase(t: &RunTree, onto: &str) -> Result<RebaseOutcome, GitError> {
    check_head(t)?;
    let o = run_in_nohooks(
        t,
        &[
            // Config, not `--no-update-refs` (git >= 2.38): older git ignores it.
            "-c",
            "rebase.updateRefs=false",
            "rebase",
            "--no-autostash",
            "--quiet",
            onto,
        ],
    );
    let o = match o {
        Ok(o) => o,
        Err(e) => return Err(abort_after_failed_rebase(t, e)),
    };
    if o.ok {
        return Ok(RebaseOutcome::Done);
    }
    if !rebase_in_progress(t) {
        return Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        });
    }
    let files = run_in_ok(
        t,
        &[
            "-c",
            "core.quotePath=true",
            "diff",
            "--name-only",
            "--diff-filter=U",
        ],
    );
    ok_or_err(run_in_nohooks(t, &["rebase", "--abort"])?)?;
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

/// The rebase command itself failed (timed out, needed a terminal, could not
/// run): abort a rebase it left in progress so the worktree is back on its
/// branch, and return the original error; if that fails too, say how to
/// recover by hand.
fn abort_after_failed_rebase(t: &RunTree, err: GitError) -> GitError {
    if !rebase_in_progress(t) {
        return err;
    }
    let aborted = run_in_nohooks(t, &["rebase", "--abort"]).and_then(ok_or_err);
    if aborted.is_ok() && !rebase_in_progress(t) {
        return err;
    }
    let what = match &err {
        GitError::Timeout { .. } => "git rebase timed out".to_string(),
        other => format!("git rebase failed ({other})"),
    };
    GitError::Stuck(format!(
        "{what} and could not be aborted; run: git -C {} rebase --abort{}",
        t.path.display(),
        lock_note(stale_index_lock(&t.path, Some(t)).as_deref(), false)
    ))
}

/// Full commit id at the tip of local branch `branch`.
pub fn branch_head(repo: &Path, branch: &str) -> Result<String, GitError> {
    resolve_commit(repo, &format!("refs/heads/{branch}"))
}

/// Number of commits on local branch `to` that are not on local branch `from`.
pub fn count_commits(repo: &Path, from: &str, to: &str) -> Result<u32, GitError> {
    let range = format!("refs/heads/{from}..refs/heads/{to}");
    let out = stdout_line(&run_ok(repo, &["rev-list", "--count", &range, "--"])?);
    out.parse().map_err(|_| GitError::Command {
        args: format!("rev-list --count {range}"),
        stderr: format!("unexpected output: {out:?}"),
    })
}

/// Moves `main` to commit `expected_sha`, fast-forward only, without hooks,
/// after checking that local branch `branch` still points at `expected_sha`
/// (what the user confirmed). When the main working tree has `main` checked
/// out, the merge happens there and is refused while tracked files have
/// uncommitted changes; otherwise only the ref moves (`git fetch . <sha>:<main>`,
/// which refuses a non-fast-forward).
pub fn fast_forward(
    repo: &Path,
    main: &str,
    branch: &str,
    expected_sha: &str,
) -> Result<(), GitError> {
    if branch_head(repo, branch)? != expected_sha {
        return Err(GitError::Refused(format!(
            "branch {branch} moved since confirmation; task stays Picked"
        )));
    }
    fast_forward_to(repo, main, expected_sha)
}

/// Moves `main` to `sha`, fast-forward only, without hooks (the part of
/// `fast_forward` that moves the branch, for a commit that is not a branch tip,
/// e.g. a merge or squash commit made with `commit_tree`).
pub fn fast_forward_to(repo: &Path, main: &str, sha: &str) -> Result<(), GitError> {
    let main_ref = format!("refs/heads/{main}");
    let head = run(repo, &["symbolic-ref", "-q", "HEAD"])?;
    if head.ok && stdout_line(&head.stdout) == main_ref {
        let status = run_ok(repo, &["status", "--porcelain", "--untracked-files=no"])?;
        if !status.iter().all(u8::is_ascii_whitespace) {
            return Err(GitError::Refused(
                "main working tree has uncommitted changes; commit or stash them first".into(),
            ));
        }
        run_nohooks_ok(repo, &["merge", "--ff-only", "--no-edit", "--quiet", sha])?;
    } else {
        let refspec = format!("{sha}:{main_ref}");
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeTreeOutcome {
    /// The merge is clean; the tree oid of the result.
    Clean(String),
    /// Conflicting files, joined with ", ".
    Conflict(String),
}

/// Merges local branches `main` and `branch` in memory (`git merge-tree
/// --write-tree`, git >= 2.38); touches no worktree and moves no ref.
pub fn merge_tree(repo: &Path, main: &str, branch: &str) -> Result<MergeTreeOutcome, GitError> {
    let unsupported = || {
        GitError::Unsupported(
            "merge strategies \"merge\" and \"squash\" need git >= 2.38".to_string(),
        )
    };
    let a = format!("refs/heads/{main}");
    let b = format!("refs/heads/{branch}");
    let o = run(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            &a,
            &b,
        ],
    )?;
    if o.stderr.contains("--write-tree") {
        return Err(unsupported());
    }
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let mut lines = text.lines();
    match o.code {
        Some(0) => Ok(MergeTreeOutcome::Clean(
            lines.next().unwrap_or("").trim().to_string(),
        )),
        // A missing ref also exits 1, with a message on stderr and nothing on stdout.
        Some(1) if !text.trim().is_empty() => {
            lines.next();
            let files: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
            Ok(MergeTreeOutcome::Conflict(files.join(", ")))
        }
        _ => Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        }),
    }
}

/// Creates a commit object for `tree` with the given parents, using the
/// user's git identity. Moves no ref.
pub fn commit_tree(
    repo: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> Result<String, GitError> {
    let mut args = vec!["commit-tree", tree];
    for p in parents {
        args.push("-p");
        args.push(p);
    }
    args.push("-m");
    args.push(message);
    Ok(stdout_line(&run_nohooks_ok(repo, &args)?))
}

/// Adds a detached worktree at `path` on `commit`, replacing a stale one.
pub fn add_detached_worktree(repo: &Path, path: &Path, commit: &str) -> Result<(), GitError> {
    if path.exists() {
        remove_worktree(repo, path, None)?;
    }
    let path_s = path.to_string_lossy();
    run_nohooks_ok(
        repo,
        &["worktree", "add", "--detach", "--quiet", &path_s, commit],
    )?;
    Ok(())
}

/// Whether `commit` is an ancestor of (or equal to) local branch `of_branch`.
pub fn is_ancestor(repo: &Path, commit: &str, of_branch: &str) -> Result<bool, GitError> {
    let b = format!("refs/heads/{of_branch}");
    let o = run(repo, &["merge-base", "--is-ancestor", commit, &b])?;
    match o.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(GitError::Command {
            args: o.args,
            stderr: o.stderr,
        }),
    }
}

/// Pushes local `branch` to `remote` under the same name, without hooks, with
/// a lease (history may have been rebased). Never prompts.
pub fn push_branch(repo: &Path, remote: &str, branch: &str) -> Result<(), GitError> {
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    run_nohooks_ok(
        repo,
        &[
            "push",
            "--no-verify",
            "--force-with-lease",
            "--quiet",
            remote,
            &refspec,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_names_a_fake_index_lock() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(".git")).unwrap();
        let none = GitError::Timeout {
            args: "status".into(),
            secs: 1,
            left_behind: stale_index_lock(d.path(), None),
            lock_preexisting: false,
        };
        assert_eq!(none.to_string(), "git status timed out after 1 s");
        let lock = d.path().join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        let err = GitError::Timeout {
            args: "status".into(),
            secs: 1,
            left_behind: stale_index_lock(d.path(), None),
            lock_preexisting: false,
        };
        assert_eq!(
            err.to_string(),
            format!(
                "git status timed out after 1 s; {} exists: the killed git left it behind, or \
                 another git process created it meanwhile; remove it once no git process is \
                 running, then check git status",
                lock.display()
            )
        );
        assert!(lock.exists());
    }

    #[test]
    fn stale_lock_found_through_gitdir_file_and_run_tree() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real-git");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("index.lock"), "").unwrap();
        let wt = d.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", real.display())).unwrap();
        assert_eq!(stale_index_lock(&wt, None), Some(real.join("index.lock")));
        let t = RunTree {
            path: d.path().join("elsewhere"),
            git_dir: real.clone(),
            branch: "b".into(),
        };
        assert_eq!(
            stale_index_lock(&t.path, Some(&t)),
            Some(real.join("index.lock"))
        );
        std::fs::remove_file(real.join("index.lock")).unwrap();
        assert_eq!(stale_index_lock(&wt, None), None);
    }
}
