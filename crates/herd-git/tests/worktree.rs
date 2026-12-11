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
        String::from_utf8_lossy(&worktree_diff(&wt.tree(), &wt.base_commit).unwrap()).into_owned();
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
    let d = worktree_diff(&wt.tree(), &wt.base_commit).unwrap();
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
    assert!(!commit_all(&wt.tree(), "nothing").unwrap());
    assert_eq!(git_out(&wt.path, &["rev-parse", "HEAD"]), wt.base_commit);

    std::fs::write(wt.path.join("new.txt"), "hi\n").unwrap();
    assert!(commit_all(&wt.tree(), "herd: t (task-1, p)").unwrap());
    assert_eq!(
        git_out(&wt.path, &["log", "-1", "--format=%s", &wt.branch]),
        "herd: t (task-1, p)"
    );
    assert_eq!(git_out(&wt.path, &["status", "--porcelain"]), "");
    assert!(!commit_all(&wt.tree(), "again").unwrap());
}

/// A repo with a local identity (herd's own git commands use the repo's).
fn init_repo_with_identity() -> tempfile::TempDir {
    let repo = init_repo();
    git(repo.path(), &["config", "user.name", "test"]);
    git(
        repo.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    git(repo.path(), &["config", "commit.gpgsign", "false"]);
    repo
}

fn commit_file(dir: &Path, file: &str, body: &str, msg: &str) {
    std::fs::write(dir.join(file), body).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

#[test]
fn rebase_onto_moved_main_and_count() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, "b.txt", "b\n", "branch");
    commit_file(repo.path(), "c.txt", "c\n", "main moved");
    assert!(matches!(
        rebase(&wt.tree(), "main").unwrap(),
        RebaseOutcome::Done
    ));
    let main = branch_head(repo.path(), "main").unwrap();
    assert_eq!(
        git_out(&wt.path, &["rev-parse", "HEAD~1"]),
        main,
        "branch now sits on top of main"
    );
    assert_eq!(count_commits(repo.path(), "main", &wt.branch).unwrap(), 1);
    assert_eq!(count_commits(repo.path(), &wt.branch, "main").unwrap(), 0);
}

#[test]
fn rebase_conflict_aborts() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, "a.txt", "branch\n", "branch edit");
    commit_file(&wt.path, "z.txt", "z\n", "branch edit 2");
    commit_file(repo.path(), "a.txt", "main\n", "main edit");
    let before = branch_head(repo.path(), &wt.branch).unwrap();
    match rebase(&wt.tree(), "main").unwrap() {
        RebaseOutcome::Conflict(files) => assert_eq!(files, "a.txt"),
        RebaseOutcome::Done => panic!("expected a conflict"),
    }
    let rebase_dir = git_out(&wt.path, &["rev-parse", "--git-path", "rebase-merge"]);
    let rebase_dir = wt.path.join(rebase_dir);
    assert!(
        !rebase_dir.exists(),
        "{} still exists",
        rebase_dir.display()
    );
    assert!(!repo.path().join(".git/rebase-merge").exists());
    assert_eq!(branch_head(repo.path(), &wt.branch).unwrap(), before);
    assert_eq!(
        git_out(&wt.path, &["symbolic-ref", "HEAD"]),
        format!("refs/heads/{}", wt.branch)
    );
    assert_eq!(git_out(&wt.path, &["status", "--porcelain"]), "");
}

#[test]
fn fast_forward_checked_out_and_not() {
    // main checked out in the main working tree: merge --ff-only there.
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, "b.txt", "b\n", "branch");
    fast_forward(
        repo.path(),
        "main",
        &wt.branch,
        &branch_head(repo.path(), &wt.branch).unwrap(),
    )
    .unwrap();
    assert_eq!(
        branch_head(repo.path(), "main").unwrap(),
        branch_head(repo.path(), &wt.branch).unwrap()
    );
    assert!(repo.path().join("b.txt").exists(), "main tree updated");
    assert_eq!(git_out(repo.path(), &["status", "--porcelain", "-uno"]), "");

    // main not checked out: the ref moves, the checked-out branch stays.
    let repo = init_repo_with_identity();
    git(repo.path(), &["checkout", "-q", "-b", "other"]);
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, "b.txt", "b\n", "branch");
    fast_forward(
        repo.path(),
        "main",
        &wt.branch,
        &branch_head(repo.path(), &wt.branch).unwrap(),
    )
    .unwrap();
    assert_eq!(
        branch_head(repo.path(), "main").unwrap(),
        branch_head(repo.path(), &wt.branch).unwrap()
    );
    assert_eq!(
        git_out(repo.path(), &["symbolic-ref", "HEAD"]),
        "refs/heads/other"
    );
    assert!(!repo.path().join("b.txt").exists());
}

#[test]
fn fast_forward_refuses_non_ff() {
    for checked_out in [true, false] {
        let repo = init_repo_with_identity();
        let wt = create_worktree(
            repo.path(),
            Path::new(".herd/worktrees"),
            &tid(1),
            &pid("p"),
            "main",
        )
        .unwrap();
        commit_file(&wt.path, "b.txt", "b\n", "branch");
        commit_file(repo.path(), "c.txt", "c\n", "main moved");
        if !checked_out {
            git(repo.path(), &["checkout", "-q", "-b", "other"]);
        }
        let main_before = branch_head(repo.path(), "main").unwrap();
        assert!(
            fast_forward(
                repo.path(),
                "main",
                &wt.branch,
                &branch_head(repo.path(), &wt.branch).unwrap()
            )
            .is_err(),
            "checked_out={checked_out}"
        );
        assert_eq!(branch_head(repo.path(), "main").unwrap(), main_before);
        assert_eq!(git_out(repo.path(), &["status", "--porcelain", "-uno"]), "");
    }
}

#[test]
fn fast_forward_refuses_dirty_main_tree() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, "b.txt", "b\n", "branch");
    std::fs::write(repo.path().join("a.txt"), "local edit\n").unwrap();
    let main_before = branch_head(repo.path(), "main").unwrap();
    let err = fast_forward(
        repo.path(),
        "main",
        &wt.branch,
        &branch_head(repo.path(), &wt.branch).unwrap(),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("main working tree has uncommitted changes"),
        "{err}"
    );
    assert_eq!(branch_head(repo.path(), "main").unwrap(), main_before);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "local edit\n"
    );
}

#[test]
fn delete_branch_removes_it() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    remove_worktree(repo.path(), &wt.path, None).unwrap();
    delete_branch(repo.path(), &wt.branch).unwrap();
    assert!(branch_head(repo.path(), &wt.branch).is_err());
}

#[test]
fn redirected_dot_git_does_not_touch_main() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    std::fs::write(wt.path.join("new.txt"), "hi\n").unwrap();
    // The agent points the worktree's `.git` file at the main repository.
    std::fs::write(
        wt.path.join(".git"),
        format!("gitdir: {}\n", repo.path().join(".git").display()),
    )
    .unwrap();
    let main_before = branch_head(repo.path(), "main").unwrap();
    let index_before = std::fs::read(repo.path().join(".git/index")).unwrap();
    // Looked up from the main repo, not from the rewritten pointer.
    let t = run_tree(repo.path(), &wt.path, &wt.branch).unwrap();
    assert_eq!(t, wt.tree());
    assert!(commit_all(&t, "herd: x").unwrap());
    let diff = String::from_utf8(worktree_diff(&t, &wt.base_commit).unwrap()).unwrap();
    assert!(diff.contains("new.txt"), "{diff}");
    assert_eq!(branch_head(repo.path(), "main").unwrap(), main_before);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index_before
    );
    assert_ne!(branch_head(repo.path(), &wt.branch).unwrap(), main_before);
}

#[test]
fn commit_refused_when_head_is_not_the_run_branch() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    git(&wt.path, &["checkout", "-q", "-b", "other"]);
    std::fs::write(wt.path.join("new.txt"), "hi\n").unwrap();
    let err = commit_all(&wt.tree(), "herd: x").unwrap_err();
    assert!(err.to_string().contains("refs/heads/other"), "{err}");
    assert_eq!(git_out(&wt.path, &["rev-parse", "HEAD"]), wt.base_commit);
    assert_eq!(git_out(&wt.path, &["status", "--porcelain"]), "?? new.txt");
    // Detached HEAD is refused too.
    git(&wt.path, &["checkout", "-q", "--detach"]);
    assert!(commit_all(&wt.tree(), "herd: x").is_err());
}

#[test]
fn changed_paths_lists_tracked_and_untracked() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    assert!(changed_paths(&wt.tree()).unwrap().is_empty());
    std::fs::write(wt.path.join("a.txt"), "changed\n").unwrap();
    std::fs::create_dir(wt.path.join("d")).unwrap();
    std::fs::write(wt.path.join("d/new\nline.txt"), "x").unwrap();
    let mut got = changed_paths(&wt.tree()).unwrap();
    got.sort();
    assert_eq!(
        got,
        vec!["a.txt".to_string(), "d/new\nline.txt".to_string()]
    );
}

#[test]
fn fast_forward_refuses_when_branch_moved_since_confirmation() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, "b.txt", "b\n", "b");
    let confirmed = branch_head(repo.path(), &wt.branch).unwrap();
    commit_file(&wt.path, "c.txt", "c\n", "c");
    let main_before = branch_head(repo.path(), "main").unwrap();
    let err = fast_forward(repo.path(), "main", &wt.branch, &confirmed).unwrap_err();
    assert!(
        err.to_string().contains("moved since confirmation"),
        "{err}"
    );
    assert_eq!(branch_head(repo.path(), "main").unwrap(), main_before);
    // Not checked out in the main tree either: still refused.
    git(repo.path(), &["checkout", "-q", "--detach"]);
    assert!(fast_forward(repo.path(), "main", &wt.branch, &confirmed).is_err());
    assert_eq!(branch_head(repo.path(), "main").unwrap(), main_before);
}

#[test]
fn rebase_conflict_names_are_quoted_even_with_quotepath_off() {
    let repo = init_repo_with_identity();
    git(repo.path(), &["config", "core.quotePath", "false"]);
    // U+202E (right-to-left override) would reorder the rest of the line.
    let name = "e\u{202e}txt.exe";
    commit_file(repo.path(), name, "base\n", "base");
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, name, "branch\n", "branch edit");
    commit_file(repo.path(), name, "main\n", "main edit");
    match rebase(&wt.tree(), "main").unwrap() {
        RebaseOutcome::Conflict(files) => {
            assert!(!files.contains('\u{202e}'), "{files:?}");
            assert!(files.contains("\\342\\200\\256"), "{files:?}");
        }
        RebaseOutcome::Done => panic!("expected a conflict"),
    }
}

#[test]
fn count_commits_uses_branches_not_same_named_tags() {
    let repo = init_repo_with_identity();
    let wt = create_worktree(
        repo.path(),
        Path::new(".herd/worktrees"),
        &tid(1),
        &pid("p"),
        "main",
    )
    .unwrap();
    commit_file(&wt.path, "b.txt", "b\n", "b");
    commit_file(&wt.path, "c.txt", "c\n", "c");
    // A tag named `main` at the branch tip would win over refs/heads/main.
    git(repo.path(), &["tag", "main", &wt.branch]);
    assert_eq!(count_commits(repo.path(), "main", &wt.branch).unwrap(), 2);
}
