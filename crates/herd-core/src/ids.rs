//! Validated identifiers. Ids end up in branch names and filesystem paths, so
//! they are checked by hand before anything touches git or the disk.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} id {value:?}: {reason}")]
pub struct IdError {
    kind: &'static str,
    value: String,
    reason: &'static str,
}

fn err(kind: &'static str, value: &str, reason: &'static str) -> IdError {
    IdError {
        kind,
        value: value.to_string(),
        reason,
    }
}

macro_rules! id_common {
    ($t:ident) => {
        impl $t {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl fmt::Display for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl TryFrom<String> for $t {
            type Error = IdError;
            fn try_from(s: String) -> Result<Self, IdError> {
                Self::parse(&s)
            }
        }
        impl From<$t> for String {
            fn from(v: $t) -> String {
                v.0
            }
        }
    };
}

/// `^[a-z][a-z0-9-]{0,31}$`
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProfileId(String);

impl ProfileId {
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let b = s.as_bytes();
        if b.is_empty() || b.len() > 32 {
            return Err(err("profile", s, "must be 1-32 characters"));
        }
        if !b[0].is_ascii_lowercase() {
            return Err(err("profile", s, "must start with a lowercase letter"));
        }
        if !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        {
            return Err(err(
                "profile",
                s,
                "may only contain lowercase letters, digits and '-'",
            ));
        }
        Ok(Self(s.to_string()))
    }
}
id_common!(ProfileId);

/// `^task-[1-9][0-9]*$`
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TaskId(String);

impl TaskId {
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let Some(n) = s.strip_prefix("task-") else {
            return Err(err("task", s, "must look like task-<n>"));
        };
        let b = n.as_bytes();
        if b.is_empty() || b[0] == b'0' || !b.iter().all(u8::is_ascii_digit) {
            return Err(err("task", s, "must look like task-<n> with n >= 1"));
        }
        // The sequence is stored as a signed 64-bit integer downstream.
        if n.parse::<u64>().ok().is_none_or(|v| v > i64::MAX as u64) {
            return Err(err("task", s, "sequence number is too large"));
        }
        Ok(Self(s.to_string()))
    }

    pub fn from_seq(n: u64) -> Self {
        assert!(n >= 1, "task sequence numbers start at 1");
        Self(format!("task-{n}"))
    }
}
id_common!(TaskId);

/// `^plan-[1-9][0-9]*$`
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PlanId(String);

impl PlanId {
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let Some(n) = s.strip_prefix("plan-") else {
            return Err(err("plan", s, "must look like plan-<n>"));
        };
        let b = n.as_bytes();
        if b.is_empty() || b[0] == b'0' || !b.iter().all(u8::is_ascii_digit) {
            return Err(err("plan", s, "must look like plan-<n> with n >= 1"));
        }
        // The sequence is stored as a signed 64-bit integer downstream.
        if n.parse::<u64>().ok().is_none_or(|v| v > i64::MAX as u64) {
            return Err(err("plan", s, "sequence number is too large"));
        }
        Ok(Self(s.to_string()))
    }

    pub fn from_seq(n: u64) -> Self {
        assert!(n >= 1, "plan sequence numbers start at 1");
        Self(format!("plan-{n}"))
    }
}
id_common!(PlanId);

/// `<task>-<profile>`; only constructible from validated parts or by parsing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunId(String);

impl RunId {
    pub fn new(task: &TaskId, profile: &ProfileId) -> Self {
        Self(format!("{task}-{profile}"))
    }

    pub fn parse(s: &str) -> Result<Self, IdError> {
        // task-<digits>-<profile>
        let bad = || err("run", s, "must look like task-<n>-<profile>");
        let rest = s.strip_prefix("task-").ok_or_else(bad)?;
        let (n, profile) = rest.split_once('-').ok_or_else(bad)?;
        TaskId::parse(&format!("task-{n}")).map_err(|_| bad())?;
        ProfileId::parse(profile).map_err(|_| bad())?;
        Ok(Self(s.to_string()))
    }
}
id_common!(RunId);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_id_rules() {
        for ok in ["claude-max", "a", "local-qwen2"] {
            assert!(ProfileId::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "Claude",
            "a/b",
            "..",
            "a b",
            "-a",
            "1abc",
            &"a".repeat(33),
        ] {
            assert!(ProfileId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn run_id_and_task_id() {
        let t = TaskId::from_seq(12);
        assert_eq!(t.as_str(), "task-12");
        assert!(TaskId::parse("task-0").is_err());
        assert_eq!(
            RunId::new(&t, &ProfileId::parse("codex-plus").unwrap()).as_str(),
            "task-12-codex-plus"
        );
    }

    #[test]
    fn task_id_rejects_malformed() {
        for bad in [
            "task-",
            "task-01",
            "task-1a",
            "task--1",
            "Task-1",
            "task-1/x",
            "task-99999999999999999999",
            "task-9223372036854775808",
        ] {
            assert!(TaskId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn task_id_accepts_i64_max() {
        assert!(TaskId::parse("task-9223372036854775807").is_ok());
        assert!(RunId::parse("task-99999999999999999999-a").is_err());
    }

    #[test]
    fn run_id_parse_round_trip() {
        assert!(RunId::parse("task-3-claude-max").is_ok());
        for bad in [
            "task-3",
            "task-3-",
            "task-0-a",
            "task-3-A",
            "x-3-a",
            "task-3-../a",
        ] {
            assert!(RunId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn plan_id_rules() {
        assert_eq!(PlanId::from_seq(3).as_str(), "plan-3");
        assert_eq!(PlanId::parse("plan-12").unwrap().as_str(), "plan-12");
        for bad in [
            "plan-",
            "plan-0",
            "plan-01",
            "task-1",
            "plan-1/x",
            "plan-9223372036854775808",
        ] {
            assert!(PlanId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn serde_validates_on_deserialize() {
        let id: ProfileId = serde_json::from_str("\"claude-max\"").unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"claude-max\"");
        assert!(serde_json::from_str::<ProfileId>("\"../x\"").is_err());
    }
}
