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
    Path::new(token).file_name().is_some_and(|n| n == "herd")
}

/// Lexically removes `.` and `..`; `None` if `..` climbs above the start.
fn normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut depth = 0usize; // normal components pushed after the prefix/root
    for c in path.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return None;
                }
                out.pop();
                depth -= 1;
            }
            Component::Normal(n) => {
                out.push(n);
                depth += 1;
            }
        }
    }
    Some(out)
}

/// True when `path` (relative paths are taken from `root`) stays inside
/// `root`, also after resolving symlinks. The leaf need not exist: the
/// nearest existing ancestor is canonicalised and the rest re-appended.
pub fn path_inside(root: &Path, path: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let full = if path.is_absolute() {
        match normalize(path) {
            Some(p) => p,
            None => return false,
        }
    } else {
        match normalize(path) {
            Some(rel) => root.join(rel),
            None => return false,
        }
    };
    let mut existing = full.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        // symlink_metadata also sees dangling symlinks, which `canonicalize`
        // cannot resolve: those must not be treated as "not existing".
        if existing.symlink_metadata().is_ok() {
            break;
        }
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent;
            }
            _ => return false,
        }
    }
    let Ok(mut resolved) = existing.canonicalize() else {
        return false;
    };
    resolved.extend(tail.iter().rev());
    resolved.starts_with(&root)
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub worktree: PathBuf,
    pub auto_approve: Vec<String>,
}

impl Policy {
    /// Whether herd may approve `ask` without the user.
    pub fn auto_allows(&self, ask: &Ask) -> bool {
        match ask.kind {
            RequestKind::Command => ask
                .command
                .as_deref()
                .is_some_and(|c| command_matches(c, &self.auto_approve)),
            RequestKind::FileChange => {
                !ask.paths.is_empty() && ask.paths.iter().all(|p| path_inside(&self.worktree, p))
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
        assert!(!path_inside(root, &root.join("link/new/deeper")));
        assert!(!path_inside(root, &root.join("link")));
        assert!(!path_inside(root, &root.join("dangling")));
        assert!(!path_inside(root, &root.join("dangling/y")));
        assert!(!path_inside(&root.join("missing-root"), Path::new("a")));
    }

    #[test]
    fn policy_kinds() {
        let d = tempfile::tempdir().unwrap();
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
