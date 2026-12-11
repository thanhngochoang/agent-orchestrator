//! Worktree checks shared by the adapters, so acp and codex cannot drift.

use std::path::Path;

use herd_approvals::policy::path_inside;
use serde_json::Value;

/// `Some(shown)` when a command's working directory `cwd` is not inside
/// `worktree` (relative paths are taken from `worktree`, symlinks resolved by
/// [`path_inside`]): a string outside it, or any value that is not a string.
/// `shown` is the string itself, else the JSON text. `Null` means "no cwd
/// given" (the agent's own cwd, the worktree, applies) and gives `None`.
pub fn cwd_outside(worktree: &Path, cwd: &Value) -> Option<String> {
    match cwd {
        Value::Null => None,
        Value::String(s) if path_inside(worktree, Path::new(s)) => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cwd_outside_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().canonicalize().unwrap().join("wt");
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        std::os::unix::fs::symlink("/etc", wt.join("etc-link")).unwrap();
        for inside in [
            json!(null),
            json!("."),
            json!("sub"),
            json!(wt.to_str().unwrap()),
            json!(wt.join("sub").to_str().unwrap()),
        ] {
            assert_eq!(cwd_outside(&wt, &inside), None, "{inside}");
        }
        for (outside, shown) in [
            (json!("/etc"), "/etc"),
            (json!(".."), ".."),
            (json!("etc-link"), "etc-link"),
            (json!(1), "1"),
            (json!(["/etc"]), "[\"/etc\"]"),
            (json!({"p": "."}), "{\"p\":\".\"}"),
            (json!(true), "true"),
        ] {
            assert_eq!(
                cwd_outside(&wt, &outside).as_deref(),
                Some(shown),
                "{outside}"
            );
        }
    }
}
