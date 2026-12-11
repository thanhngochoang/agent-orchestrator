//! Failure classification from a free-form error message, for protocols
//! without structured error codes (Claude keeps its own `classify_failure`).

use herd_core::state::FailureKind;

/// Case-insensitive heuristic:
/// - `quota` / `rate limit` / `429` / `resource_exhausted` → `QuotaExhausted{None}`;
/// - `unauthenticated` / `401` / `login` / `credential` → `AuthExpired`;
/// - `context` together with `too long` or `exceed` → `ContextOverflow`;
/// - anything else → `TaskFailed`.
pub fn from_message(msg: &str) -> FailureKind {
    let text = msg.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has(&["quota", "rate limit", "429", "resource_exhausted"]) {
        FailureKind::QuotaExhausted {
            retry_after_secs: None,
        }
    } else if has(&["unauthenticated", "401", "login", "credential"]) {
        FailureKind::AuthExpired
    } else if text.contains("context") && has(&["too long", "exceed"]) {
        FailureKind::ContextOverflow
    } else {
        FailureKind::TaskFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_heuristics() {
        let quota = FailureKind::QuotaExhausted {
            retry_after_secs: None,
        };
        for m in [
            "Quota exceeded for this project",
            "Rate Limit reached",
            "HTTP 429 Too Many Requests",
            "RESOURCE_EXHAUSTED: try later",
        ] {
            assert_eq!(from_message(m), quota, "{m}");
        }
        for m in [
            "UNAUTHENTICATED",
            "status 401",
            "please Login again",
            "invalid Credentials",
        ] {
            assert_eq!(from_message(m), FailureKind::AuthExpired, "{m}");
        }
        for m in ["Context is too long", "input exceeds the CONTEXT window"] {
            assert_eq!(from_message(m), FailureKind::ContextOverflow, "{m}");
        }
        for m in ["context missing", "prompt too long", "boom", ""] {
            assert_eq!(from_message(m), FailureKind::TaskFailed, "{m}");
        }
    }
}
