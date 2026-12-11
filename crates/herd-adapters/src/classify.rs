//! Failure classification from a free-form error message, for protocols
//! without structured error codes (Claude keeps its own `classify_failure`).

use herd_core::state::FailureKind;

/// Case-insensitive heuristic:
/// - `quota` / `rate limit` / `429` / `resource_exhausted` → `QuotaExhausted{None}`;
/// - `unauthenticated` / `401` / `login` / `credential` → `AuthExpired`;
/// - `context` together with `too long` or `exceed` → `ContextOverflow`;
/// - anything else → `TaskFailed`.
///
/// The status codes `429` / `401` only match as whole words (not inside
/// `14290` or `x401`).
pub fn from_message(msg: &str) -> FailureKind {
    let text = msg.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has(&["quota", "rate limit", "resource_exhausted"]) || has_word(&text, "429") {
        FailureKind::QuotaExhausted {
            retry_after_secs: None,
        }
    } else if has(&["unauthenticated", "login", "credential"]) || has_word(&text, "401") {
        FailureKind::AuthExpired
    } else if text.contains("context") && has(&["too long", "exceed"]) {
        FailureKind::ContextOverflow
    } else {
        FailureKind::TaskFailed
    }
}

/// `word` occurs in `text` with no letter, digit or `_` right before or after it.
fn has_word(text: &str, word: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(i, w)| {
        let before = text[..i].chars().next_back();
        let after = text[i + w.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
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

    #[test]
    fn status_codes_match_whole_words() {
        let quota = FailureKind::QuotaExhausted {
            retry_after_secs: None,
        };
        for m in ["429", "(429)", "error 429: slow down", "status=429,"] {
            assert_eq!(from_message(m), quota, "{m}");
        }
        for m in ["401", "HTTP/1.1 401 Unauthorized", "code:401."] {
            assert_eq!(from_message(m), FailureKind::AuthExpired, "{m}");
        }
        for m in [
            "request 14290 failed",
            "id 4011",
            "x429",
            "429a",
            "port 34010",
            "_401",
        ] {
            assert_eq!(from_message(m), FailureKind::TaskFailed, "{m}");
        }
    }
}
