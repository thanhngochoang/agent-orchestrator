use herd_git::*;
use std::path::Path;
use std::process::Command;

fn git_raw(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_raw(dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    git(p, &["init", "-q", "-b", "main"]);
    git(p, &["config", "user.name", "test"]);
    git(p, &["config", "user.email", "test@example.invalid"]);
    git(p, &["config", "commit.gpgsign", "false"]);
    commit_file(p, "a.txt", "a\n", "init");
    commit_file(p, "b.txt", "b\n", "init b");
    d
}

fn commit_file(dir: &Path, file: &str, body: &str, msg: &str) {
    std::fs::write(dir.join(file), body).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

/// Repo with `feature` branched from main; both then diverge. Ends on main.
fn diverged(main_file: &str, feat_file: &str) -> tempfile::TempDir {
    let d = init_repo();
    let p = d.path();
    git(p, &["checkout", "-q", "-b", "feature"]);
    commit_file(p, feat_file, "feature\n", "feat");
    git(p, &["checkout", "-q", "main"]);
    commit_file(p, main_file, "main\n", "main change");
    d
}

#[test]
fn merge_tree_clean_returns_tree() {
    let d = diverged("a.txt", "b.txt");
    match merge_tree(d.path(), "main", "feature").unwrap() {
        MergeTreeOutcome::Clean(oid) => assert_eq!(oid.len(), 40),
        other => panic!("{other:?}"),
    }
}

#[test]
fn merge_tree_conflict_lists_files() {
    let d = diverged("a.txt", "a.txt");
    let p = d.path();
    let main_before = git(p, &["rev-parse", "main"]);
    let feat_before = git(p, &["rev-parse", "feature"]);
    assert_eq!(
        merge_tree(p, "main", "feature").unwrap(),
        MergeTreeOutcome::Conflict("a.txt".into())
    );
    assert_eq!(git(p, &["rev-parse", "main"]), main_before);
    assert_eq!(git(p, &["rev-parse", "feature"]), feat_before);
}

#[test]
fn commit_tree_has_given_parents() {
    let d = diverged("a.txt", "b.txt");
    let p = d.path();
    let MergeTreeOutcome::Clean(tree) = merge_tree(p, "main", "feature").unwrap() else {
        panic!()
    };
    let m = git(p, &["rev-parse", "main"]);
    let f = git(p, &["rev-parse", "feature"]);
    let sha = commit_tree(p, &tree, &[&m, &f], "herd: merge x").unwrap();
    let line = git(p, &["rev-list", "--parents", "-n1", &sha]);
    assert_eq!(line, format!("{sha} {m} {f}"));
    assert_eq!(git(p, &["log", "-1", "--format=%s", &sha]), "herd: merge x");
}

#[test]
fn fast_forward_to_refuses_non_descendant() {
    let d = diverged("a.txt", "b.txt");
    let p = d.path();
    let main_before = git(p, &["rev-parse", "main"]);
    let feat = git(p, &["rev-parse", "feature"]);
    // main checked out in the main tree: merge --ff-only refuses.
    assert!(fast_forward_to(p, "main", &feat).is_err());
    assert_eq!(git(p, &["rev-parse", "main"]), main_before);
    // main not checked out: fetch refuses the non-fast-forward.
    git(p, &["checkout", "-q", "feature"]);
    assert!(fast_forward_to(p, "main", &feat).is_err());
    assert_eq!(git(p, &["rev-parse", "main"]), main_before);
}

#[test]
fn fast_forward_to_moves_main() {
    let d = init_repo();
    let p = d.path();
    git(p, &["checkout", "-q", "-b", "feature"]);
    commit_file(p, "c.txt", "c\n", "c");
    let feat = git(p, &["rev-parse", "feature"]);
    fast_forward_to(p, "main", &feat).unwrap();
    assert_eq!(git(p, &["rev-parse", "main"]), feat);
}

#[test]
fn add_detached_worktree_replaces_stale_path() {
    let d = diverged("a.txt", "b.txt");
    let p = d.path();
    let wt = tempfile::tempdir().unwrap();
    let path = wt.path().join("wt");
    let m = git(p, &["rev-parse", "main"]);
    let f = git(p, &["rev-parse", "feature"]);
    add_detached_worktree(p, &path, &m).unwrap();
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), m);
    add_detached_worktree(p, &path, &f).unwrap();
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), f);
}

fn with_remote() -> (tempfile::TempDir, tempfile::TempDir) {
    let d = init_repo();
    let bare = tempfile::tempdir().unwrap();
    git(bare.path(), &["init", "-q", "--bare"]);
    git(
        d.path(),
        &["remote", "add", "origin", &bare.path().to_string_lossy()],
    );
    git(d.path(), &["checkout", "-q", "-b", "feat"]);
    commit_file(d.path(), "c.txt", "c\n", "c");
    (d, bare)
}

#[test]
fn push_branch_to_bare_remote() {
    let (d, bare) = with_remote();
    let p = d.path();
    push_branch(p, "origin", "feat").unwrap();
    assert_eq!(
        git(bare.path(), &["rev-parse", "refs/heads/feat"]),
        git(p, &["rev-parse", "feat"])
    );
    // History rewritten (amend) and pushed again.
    git(p, &["commit", "-q", "--amend", "-m", "c rewritten"]);
    push_branch(p, "origin", "feat").unwrap();
    assert_eq!(
        git(bare.path(), &["rev-parse", "refs/heads/feat"]),
        git(p, &["rev-parse", "feat"])
    );
}

#[test]
fn push_branch_skips_pre_push_hook() {
    let (d, bare) = with_remote();
    let p = d.path();
    let hook = p.join(".git/hooks/pre-push");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    push_branch(p, "origin", "feat").unwrap();
    assert_eq!(
        git(bare.path(), &["rev-parse", "refs/heads/feat"]),
        git(p, &["rev-parse", "feat"])
    );
}

#[test]
fn is_ancestor_true_and_false() {
    let d = diverged("a.txt", "b.txt");
    let p = d.path();
    let base = git(p, &["merge-base", "main", "feature"]);
    assert!(is_ancestor(p, &base, "main").unwrap());
    let f = git(p, &["rev-parse", "feature"]);
    assert!(!is_ancestor(p, &f, "main").unwrap());
}

#[test]
fn merge_tree_reports_git_error() {
    let d = init_repo();
    let err = merge_tree(d.path(), "main", "no-such-branch").unwrap_err();
    assert!(matches!(err, herd_git::GitError::Command { .. }), "{err:?}");
}
