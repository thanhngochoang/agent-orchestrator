use herd_core::ids::{ProfileId, TaskId};
use herd_git::*;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_empty() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "-q", "-b", "main"]);
    d
}

fn init_repo() -> tempfile::TempDir {
    let d = init_empty();
    std::fs::write(d.path().join("a.txt"), "a\n").unwrap();
    git(d.path(), &["add", "-A"]);
    git(d.path(), &["commit", "-q", "-m", "init"]);
    d
}

fn tid(n: u64) -> TaskId {
    TaskId::from_seq(n)
}
fn pid(s: &str) -> ProfileId {
    ProfileId::parse(s).unwrap()
}

#[test]
fn create_diff_remove() {
    let repo = init_repo();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(3),
        &pid("codex-plus"),
        "main",
    )
    .unwrap();
    assert_eq!(wt.branch, "herd/task-3/codex-plus");
    assert!(wt.path.ends_with(".herd/worktrees/task-3-codex-plus"));
    std::fs::write(wt.path.join("new.txt"), "hi\n").unwrap();
    let d =
        String::from_utf8_lossy(&worktree_diff(&wt.path, &wt.base_commit).unwrap()).into_owned();
    assert!(d.contains("new.txt") && d.contains("+hi"));
    assert!(!repo.path().join("new.txt").exists());
    remove_worktree(repo.path(), &wt.path, Some(&wt.branch)).unwrap();
    assert!(!wt.path.exists());
}

#[test]
fn errors_are_specific() {
    assert!(matches!(
        repo_root(tempfile::tempdir().unwrap().path()),
        Err(GitError::NotARepo)
    ));
    let repo = init_repo();
    assert!(matches!(
        create_worktree(
            repo.path(),
            Path::new(".herd/worktrees"),
            &tid(1),
            &pid("a"),
            "develop"
        ),
        Err(GitError::UnknownRev(_))
    ));
    create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("a"),
        "main",
    )
    .unwrap();
    assert!(matches!(
        create_worktree(
            repo.path(),
            Path::new(".herd/worktrees"),
            &tid(1),
            &pid("a"),
            "main"
        ),
        Err(GitError::AlreadyExists(_))
    ));
}

#[test]
fn remove_tolerates_manually_deleted_dir() {
    let repo = init_repo();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(2),
        &pid("a"),
        "main",
    )
    .unwrap();
    std::fs::remove_dir_all(&wt.path).unwrap();
    remove_worktree(repo.path(), &wt.path, Some(&wt.branch)).unwrap();
    let out = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["branch", "--list", &wt.branch])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
    // branch is gone, so the same run can be created again
    create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(2),
        &pid("a"),
        "main",
    )
    .unwrap();
}

#[test]
fn empty_repo_without_commits_is_unknown_rev() {
    let repo = init_empty();
    assert!(matches!(
        create_worktree(
            repo.path(),
            Path::new(".herd/worktrees"),
            &tid(1),
            &pid("a"),
            "main"
        ),
        Err(GitError::UnknownRev(_))
    ));
}

#[test]
fn repo_root_and_resolve_commit() {
    let repo = init_repo();
    let sub = repo.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let root = repo_root(&sub).unwrap();
    assert_eq!(
        root.canonicalize().unwrap(),
        repo.path().canonicalize().unwrap()
    );
    assert_eq!(resolve_commit(repo.path(), "main").unwrap().len(), 40);
}

#[test]
fn diff_preserves_non_utf8_bytes() {
    let repo = init_repo();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(4),
        &pid("a"),
        "main",
    )
    .unwrap();
    std::fs::write(wt.path.join("l1.txt"), b"caf\xe9\n").unwrap();
    let d = worktree_diff(&wt.path, &wt.base_commit).unwrap();
    assert!(d.windows(4).any(|w| w == b"caf\xe9"));
}

#[test]
fn main_repo_root_from_main_tree_linked_worktree_and_bare() {
    let d = init_repo();
    let repo = std::fs::canonicalize(d.path()).unwrap();
    let sub = repo.join("sub");
    std::fs::create_dir(&sub).unwrap();
    assert_eq!(main_repo_root(&sub).unwrap(), repo);
    let wt = create_worktree(
        &repo,
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("a"),
        "main",
    )
    .unwrap();
    assert_eq!(repo_root(&wt.path).unwrap(), wt.path);
    assert_eq!(main_repo_root(&wt.path).unwrap(), repo);
    assert!(matches!(
        main_repo_root(tempfile::tempdir().unwrap().path()),
        Err(GitError::NotARepo)
    ));
    let bare = tempfile::tempdir().unwrap();
    git(bare.path(), &["init", "-q", "--bare"]);
    match main_repo_root(bare.path()) {
        Err(GitError::Unsupported(m)) => assert!(m.contains("bare"), "{m}"),
        other => panic!("{other:?}"),
    }
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn commit_all_commits_only_when_something_changed() {
    let repo = init_repo();
    // commit_all uses the repo's own identity, like herd does for the user.
    git(repo.path(), &["config", "user.name", "test"]);
    git(
        repo.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    git(repo.path(), &["config", "commit.gpgsign", "false"]);
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    assert!(!commit_all(&wt.path, "nothing").unwrap());
    assert_eq!(git_out(&wt.path, &["rev-parse", "HEAD"]), wt.base_commit);

    std::fs::write(wt.path.join("new.txt"), "hi\n").unwrap();
    assert!(commit_all(&wt.path, "herd: t (task-1, p)").unwrap());
    assert_eq!(
        git_out(&wt.path, &["log", "-1", "--format=%s", &wt.branch]),
        "herd: t (task-1, p)"
    );
    assert_eq!(git_out(&wt.path, &["status", "--porcelain"]), "");
    assert!(!commit_all(&wt.path, "again").unwrap());
}
