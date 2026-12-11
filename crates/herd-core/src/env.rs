//! Environment allow-list for spawned agents: never forward the full shell env.

use std::collections::HashMap;

const ALLOWED: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "TMPDIR", "LANG",
];

pub fn agent_env(
    base: &HashMap<String, String>,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut kept: Vec<(String, String)> = base
        .iter()
        .filter(|(k, _)| ALLOWED.contains(&k.as_str()) || k.starts_with("LC_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    kept.sort();
    kept.extend(extra.iter().cloned());
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_env_is_allow_listed() {
        let base = HashMap::from([
            ("PATH".into(), "/bin".into()),
            ("LC_ALL".into(), "C".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "x".into()),
            ("GITHUB_TOKEN".into(), "y".into()),
        ]);
        let env = agent_env(&base, &[("HERD_RUN_ID".into(), "task-1-a".into())]);
        let keys: Vec<_> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            keys.contains(&"PATH") && keys.contains(&"LC_ALL") && keys.contains(&"HERD_RUN_ID")
        );
        assert!(!keys.contains(&"AWS_SECRET_ACCESS_KEY") && !keys.contains(&"GITHUB_TOKEN"));
    }
}
