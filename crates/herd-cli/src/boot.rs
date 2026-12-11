//! Identity of the current machine boot.
//!
//! Recorded next to supervisor pids and agent process groups: after a reboot
//! those numbers may belong to unrelated processes and must never be signalled.

use std::sync::OnceLock;

/// Two macOS boot times within this many seconds are the same boot
/// (`kern.boottime` can shift slightly when the wall clock is corrected).
const BOOTTIME_SLACK_SECS: i64 = 60;
const BOOTTIME_PREFIX: &str = "boottime:";
const SESSION_PREFIX: &str = "bsu:";

/// The current boot's id, or `None` if it cannot be determined (then no
/// boot-based decision is made).
pub fn current_boot_id() -> Option<&'static str> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(read_boot_id).as_deref()
}

/// Whether two recorded boot ids denote the same boot.
pub fn same_boot(a: &str, b: &str) -> bool {
    let secs = |s: &str| s.strip_prefix(BOOTTIME_PREFIX)?.parse::<i64>().ok();
    match (secs(a), secs(b)) {
        (Some(x), Some(y)) => (x - y).abs() <= BOOTTIME_SLACK_SECS,
        // Legacy `boottime:` record vs a `bsu:` id: unknown, so no decision.
        (Some(_), None) if b.starts_with(SESSION_PREFIX) => true,
        (None, Some(_)) if a.starts_with(SESSION_PREFIX) => true,
        _ => a == b,
    }
}

/// True only when `recorded` is known and differs from the current boot.
pub fn is_previous_boot(recorded: Option<&str>) -> bool {
    match (recorded, current_boot_id()) {
        // A legacy `boottime:` record cannot be compared with any other id format.
        (Some(r), Some(c)) if r.starts_with(BOOTTIME_PREFIX) && !c.starts_with(BOOTTIME_PREFIX) => {
            false
        }
        (Some(r), Some(c)) => !same_boot(r, c),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn read_boot_id() -> Option<String> {
    // kern.bootsessionuuid: a 36-char string, stable for the whole boot.
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: sysctlbyname writes at most `len` bytes into `buf`.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let s = std::str::from_utf8(&buf[..len.min(buf.len())]).ok()?;
    let s = s.trim_end_matches('\0').trim();
    (!s.is_empty()).then(|| format!("{SESSION_PREFIX}{s}"))
}

#[cfg(target_os = "linux")]
fn read_boot_id() -> Option<String> {
    let s = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn read_boot_id() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_boot_id_is_known_and_stable() {
        let a = current_boot_id().expect("boot id readable on this platform");
        assert!(!a.is_empty());
        assert!(same_boot(a, &read_boot_id().unwrap()));
        assert!(!is_previous_boot(Some(a)));
        assert!(!is_previous_boot(None));
        assert!(is_previous_boot(Some("some-other-boot")));
    }

    #[test]
    fn same_boot_rules() {
        assert!(same_boot("boottime:1000", "boottime:1030"));
        assert!(!same_boot("boottime:1000", "boottime:5000"));
        assert!(same_boot("abc", "abc"));
        assert!(!same_boot("abc", "abd"));
        assert!(!same_boot("boottime:1000", "abc"));
        assert!(same_boot("bsu:AAAA", "bsu:AAAA"));
        assert!(!same_boot("bsu:AAAA", "bsu:BBBB"));
        // Legacy vs new format: unknown, so no decision is made.
        assert!(same_boot("boottime:1000", "bsu:AAAA"));
        assert!(same_boot("bsu:AAAA", "boottime:1000"));
    }

    #[test]
    fn legacy_boottime_record_is_unknown_not_previous() {
        assert!(!is_previous_boot(Some("boottime:1")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn boot_id_uses_session_uuid() {
        assert!(current_boot_id().unwrap().starts_with("bsu:"));
    }
}
