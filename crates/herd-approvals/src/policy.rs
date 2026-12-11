//! What herd may approve on its own. Everything else goes to the user.

use std::path::{Component, Path, PathBuf};

use herd_core::request::{Ask, RequestKind};

/// Shell metacharacters that make a command line unsafe to auto-approve.
/// Checked on the raw string, before any splitting. `&` also covers `&&`;
/// newlines would let a second command ride along.
const FORBIDDEN: &[&str] = &[";", "&", "|", "`", "$(", ">", "<", "\n", "\r"];

/// True when `command` is exactly one of the `prefixes` (compared token by
/// token after shell-words splitting) followed by optional arguments.
///
/// Never true when the raw string contains a [`FORBIDDEN`] sequence, when it
/// cannot be split, or when any token is the `herd` binary.
pub fn command_matches(command: &str, prefixes: &[String]) -> bool {
    if FORBIDDEN.iter().any(|f| command.contains(f)) {
        return false;
    }
    let Ok(tokens) = shell_words::split(command) else {
        return false;
    };
    if tokens.is_empty() || tokens.iter().any(|t| is_herd(t)) {
        return false;
    }
    prefixes
        .iter()
        .any(|prefix| match shell_words::split(prefix) {
            Ok(p) => !p.is_empty() && tokens.starts_with(&p),
            Err(_) => false,
        })
}

fn is_herd(token: &str) -> bool {
    Path::new(token)
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("herd"))
}

/// True when `path` (relative paths are taken from `root`) stays inside
/// `root`, also after resolving symlinks. `..` is NOT removed lexically: the
/// kernel resolves `link/..` physically, so the raw path is walked up to the
/// nearest existing ancestor, which is canonicalised (resolving `..` and
/// symlinks). What remains below it does not exist and may only consist of
/// plain names.
pub fn path_inside(root: &Path, path: &Path) -> bool {
    resolve_inside(root, path).is_some()
}

/// Like [`path_inside`], but returns the fully resolved path relative to the
/// canonical `root` (`None` when outside or unresolvable).
fn resolve_inside(root: &Path, path: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let comps: Vec<Component> = full.components().collect();
    let mut n = comps.len();
    while n > 0 {
        let prefix: PathBuf = comps[..n].iter().collect();
        // symlink_metadata also sees dangling symlinks, which `canonicalize`
        // cannot resolve: those must not count as "not existing".
        if prefix.symlink_metadata().is_ok() {
            break;
        }
        n -= 1;
    }
    if n == 0 {
        return None;
    }
    if !comps[n..].iter().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    let existing: PathBuf = comps[..n].iter().collect();
    let mut resolved = existing.canonicalize().ok()?;
    resolved.extend(comps[n..].iter().map(|c| c.as_os_str()));
    resolved.strip_prefix(&root).ok().map(Path::to_path_buf)
}

/// Components that are never auto-approved (ASCII case-insensitive: APFS):
/// `.git` holds the worktree's gitdir pointer and hooks; `.claude` holds the
/// agent's own project settings (permission rules, hooks).
const PROTECTED: &[&str] = &[".git", ".claude"];

/// Whether any component of `path` is one of [`PROTECTED`].
fn touches_protected(path: &Path) -> bool {
    path.components().any(|c| {
        PROTECTED
            .iter()
            .any(|p| c.as_os_str().eq_ignore_ascii_case(p))
    })
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub worktree: PathBuf,
    pub auto_approve: Vec<String>,
}

impl Policy {
    /// Inside the worktree after symlink resolution, and not touching `.git`
    /// or `.claude` in the resolved location either (a symlink `g -> .git`
    /// must not help).
    fn safe_inside(&self, path: &Path) -> bool {
        resolve_inside(&self.worktree, path).is_some_and(|rel| !touches_protected(&rel))
    }

    /// Whether herd may approve `ask` without the user.
    pub fn auto_allows(&self, ask: &Ask) -> bool {
        match ask.kind {
            RequestKind::Command => ask
                .command
                .as_deref()
                .is_some_and(|c| command_matches(c, &self.auto_approve)),
            RequestKind::FileChange => {
                !ask.paths.is_empty()
                    && ask
                        .paths
                        .iter()
                        .all(|p| !touches_protected(p) && self.safe_inside(p))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn command_matching() {
        let p = s(&["cargo test", "git diff"]);
        for c in [
            "cargo test",
            "cargo test -p x",
            "cargo  test",
            "git diff --stat",
        ] {
            assert!(command_matches(c, &p), "{c}");
        }
        for c in [
            "cargo testx",
            "cargo",
            "cargo test; rm -rf ~",
            "cargo test && x",
            "cargo test & x",
            "cargo test | tee f",
            "cargo test `x`",
            "cargo test $(x)",
            "cargo test > f",
            "cargo test < f",
            "cargo test\nrm -rf ~",
            "cargo test 'unterminated",
            "",
        ] {
            assert!(!command_matches(c, &p), "{c}");
        }
        for prefix in ["herd", "./herd", "env"] {
            let p = s(&[prefix]);
            for c in ["herd approve 3", "./herd approve 3", "env herd approve 3"] {
                assert!(!command_matches(c, &p), "{prefix} / {c}");
            }
        }
        let p = s(&["env"]);
        for c in ["env HERD approve 3", "env ./Herd approve 3"] {
            assert!(!command_matches(c, &p), "{c}");
        }
        assert!(!command_matches("cargo test", &s(&[""])));
        assert!(!command_matches("cargo test", &[]));
    }

    #[test]
    fn path_rules() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::os::unix::fs::symlink("/tmp", root.join("link")).unwrap();
        std::os::unix::fs::symlink("/nonexistent-herd-dir/x", root.join("dangling")).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("inner")).unwrap();

        assert!(path_inside(root, &root.join("a.txt")));
        assert!(path_inside(root, Path::new("a/b.txt")));
        assert!(path_inside(root, &root.join("sub/../a.txt")));
        assert!(path_inside(root, &root.join("inner/new.txt")));
        assert!(!path_inside(root, &root.join("../x")));
        assert!(!path_inside(root, Path::new("../x")));
        assert!(!path_inside(root, Path::new("sub/../../x")));
        assert!(!path_inside(root, Path::new("/etc/passwd")));
        assert!(!path_inside(root, &root.join("link/x")));
        assert!(!path_inside(root, Path::new("link/../x")));
        assert!(!path_inside(root, &root.join("link/../x")));
        std::fs::create_dir(root.join("sub/deep")).unwrap();
        std::os::unix::fs::symlink("/tmp", root.join("sub/deep/link2")).unwrap();
        assert!(!path_inside(root, Path::new("sub/deep/link2/../../x")));
        assert!(!path_inside(root, Path::new("sub/missing/../x")));
        assert!(path_inside(root, Path::new("sub/deep/../a.txt")));
        assert!(!path_inside(root, &root.join("link/new/deeper")));
        assert!(!path_inside(root, &root.join("link")));
        assert!(!path_inside(root, &root.join("dangling")));
        assert!(!path_inside(root, &root.join("dangling/y")));
        assert!(!path_inside(&root.join("missing-root"), Path::new("a")));
    }

    #[test]
    fn policy_kinds() {
        let d = tempfile::tempdir().unwrap();
        // A worktree as git makes it: `.git` is a file (gitdir pointer).
        std::fs::write(d.path().join(".git"), "gitdir: /x\n").unwrap();
        std::fs::create_dir_all(d.path().join("sub/.GIT")).unwrap();
        std::fs::create_dir_all(d.path().join("sub/.github")).unwrap();
        std::os::unix::fs::symlink(".git", d.path().join("g")).unwrap();
        std::fs::create_dir_all(d.path().join(".claude")).unwrap();
        std::os::unix::fs::symlink(".claude", d.path().join("c")).unwrap();
        let pol = Policy {
            worktree: d.path().to_path_buf(),
            auto_approve: s(&["cargo test"]),
        };
        let ask = |kind, command: Option<&str>, paths: Vec<PathBuf>| Ask {
            kind,
            summary: String::new(),
            detail: serde_json::Value::Null,
            command: command.map(String::from),
            paths,
        };
        assert!(pol.auto_allows(&ask(RequestKind::Command, Some("cargo test"), vec![])));
        assert!(!pol.auto_allows(&ask(RequestKind::Command, Some("rm -rf /"), vec![])));
        assert!(!pol.auto_allows(&ask(RequestKind::Command, None, vec![])));
        assert!(pol.auto_allows(&ask(RequestKind::FileChange, None, vec!["a.rs".into()])));
        assert!(!pol.auto_allows(&ask(RequestKind::FileChange, None, vec![])));
        assert!(!pol.auto_allows(&ask(
            RequestKind::FileChange,
            None,
            vec!["a.rs".into(), "/etc/x".into()]
        )));
        let fc = |p: &str| ask(RequestKind::FileChange, None, vec![p.into()]);
        for bad in [
            ".git",
            ".git/config",
            "sub/.GIT/x",
            "g",
            "g/hooks/pre-commit",
            ".claude",
            ".claude/settings.json",
            ".Claude/settings.local.json",
            "sub/.CLAUDE/x",
            "c/settings.json",
        ] {
            assert!(!pol.auto_allows(&fc(bad)), "{bad}");
        }
        for ok in [".gitignore", "sub/.github/x", ".claudeignore", "claude/x"] {
            assert!(pol.auto_allows(&fc(ok)), "{ok}");
        }
        for k in [
            RequestKind::Question,
            RequestKind::Permission,
            RequestKind::Notice,
        ] {
            assert!(
                !pol.auto_allows(&ask(k, Some("cargo test"), vec!["a.rs".into()])),
                "{k:?}"
            );
        }
    }
}
