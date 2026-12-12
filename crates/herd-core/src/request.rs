//! Approval requests: what an agent asks the user, and how it gets answered.

use std::future::Future;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Command,
    FileChange,
    Permission,
    Question,
    Notice,
}

impl RequestKind {
    pub const ALL: [RequestKind; 5] = [
        RequestKind::Command,
        RequestKind::FileChange,
        RequestKind::Permission,
        RequestKind::Question,
        RequestKind::Notice,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RequestKind::Command => "command",
            RequestKind::FileChange => "file_change",
            RequestKind::Permission => "permission",
            RequestKind::Question => "question",
            RequestKind::Notice => "notice",
        }
    }

    /// Upper-case label shown in the inbox.
    pub fn label(self) -> &'static str {
        match self {
            RequestKind::Command => "COMMAND",
            RequestKind::FileChange => "FILE",
            RequestKind::Permission => "PERMISSION",
            RequestKind::Question => "QUESTION",
            RequestKind::Notice => "NOTICE",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestState {
    Pending,
    Approved,
    Denied,
    Answered,
    Expired,
}

impl RequestState {
    pub const ALL: [RequestState; 5] = [
        RequestState::Pending,
        RequestState::Approved,
        RequestState::Denied,
        RequestState::Answered,
        RequestState::Expired,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RequestState::Pending => "pending",
            RequestState::Approved => "approved",
            RequestState::Denied => "denied",
            RequestState::Answered => "answered",
            RequestState::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// What an adapter asks the broker to decide.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub kind: RequestKind,
    pub summary: String,
    pub detail: serde_json::Value,
    /// The command line, for `Command` requests.
    pub command: Option<String>,
    /// Paths touched, for `FileChange` requests.
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { message: String },
    Answer { text: String },
}

/// Message an agent receives when a request expired without an answer.
pub const EXPIRED_MESSAGE: &str = "timed out waiting for the user";

/// Decides an [`Ask`]. Implementations must fail closed (deny on internal error).
pub trait Broker: Send + Sync + 'static {
    fn decide(&self, ask: Ask) -> impl Future<Output = Decision> + Send;
    /// `Some(decision)` when the broker settles `ask` on the spot without the
    /// user (its policy auto-approves it), else `None`. The default never does.
    fn auto(&self, _ask: &Ask) -> Option<Decision> {
        None
    }
    /// Records a note about the run (best effort). The default does nothing.
    fn note(&self, _text: &str) {}
    /// The CLI session id of the run, new or changed. Best effort: the default
    /// does nothing, and a failure to record it must not stop the run.
    fn record_session(&self, _id: &str) -> impl Future<Output = ()> + Send {
        async {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileStatus {
    Ok,
    NeedsLogin,
    Cooldown { until_ms: i64 },
    UnsafeAutoApprove,
    Unavailable,
}

impl ProfileStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProfileStatus::Ok => "ok",
            ProfileStatus::NeedsLogin => "needs-login",
            ProfileStatus::Cooldown { .. } => "cooldown",
            ProfileStatus::UnsafeAutoApprove => "unsafe-auto-approve",
            ProfileStatus::Unavailable => "unavailable",
        }
    }

    pub fn usable(&self, now_ms: i64) -> bool {
        match self {
            ProfileStatus::Ok => true,
            ProfileStatus::Cooldown { until_ms } => now_ms >= *until_ms,
            ProfileStatus::NeedsLogin
            | ProfileStatus::UnsafeAutoApprove
            | ProfileStatus::Unavailable => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_states_round_trip() {
        for k in RequestKind::ALL {
            assert_eq!(RequestKind::parse(k.as_str()), Some(k));
        }
        for s in RequestState::ALL {
            assert_eq!(RequestState::parse(s.as_str()), Some(s));
        }
        assert_eq!(RequestKind::parse("x"), None);
        assert_eq!(RequestState::parse("x"), None);
        assert_eq!(RequestKind::FileChange.label(), "FILE");
        assert_eq!(RequestKind::FileChange.as_str(), "file_change");
    }

    #[test]
    fn cooldown_usable_after_expiry() {
        assert!(!ProfileStatus::Cooldown { until_ms: 100 }.usable(99));
        assert!(ProfileStatus::Cooldown { until_ms: 100 }.usable(100));
        assert!(!ProfileStatus::UnsafeAutoApprove.usable(i64::MAX));
        assert!(!ProfileStatus::NeedsLogin.usable(i64::MAX));
        assert!(ProfileStatus::Ok.usable(0));
        assert_eq!(ProfileStatus::Cooldown { until_ms: 1 }.as_str(), "cooldown");
    }

    #[test]
    fn unavailable_not_usable() {
        assert!(!ProfileStatus::Unavailable.usable(i64::MAX));
        assert_eq!(ProfileStatus::Unavailable.as_str(), "unavailable");
    }
}
