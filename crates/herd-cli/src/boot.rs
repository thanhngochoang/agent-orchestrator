//! Identity of the current machine boot.
//!
//! Recorded next to supervisor pids and agent process groups: after a reboot
//! those numbers may belong to unrelated processes and must never be signalled.

use std::sync::OnceLock;

/// Two macOS boot times within this many seconds are the same boot
/// (`kern.boottime` can shift slightly when the wall clock is corrected).
const BOOTTIME_SLACK_SECS: i64 = 60;
const BOOTTIME_PREFIX: &str = "boottime:";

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
        _ => a == b,
    }
}

/// True only when `recorded` is known and differs from the current boot.
pub fn is_previous_boot(recorded: Option<&str>) -> bool {
    match (recorded, current_boot_id()) {
        (Some(r), Some(c)) => !same_boot(r, c),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn read_boot_id() -> Option<String> {
    // SAFETY: zeroed timeval is a valid value; sysctlbyname writes at most `len` bytes.
    let mut tv: libc::timeval = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::timeval>();
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut tv).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<libc::timeval>() && tv.tv_sec > 0)
        .then(|| format!("{BOOTTIME_PREFIX}{}", tv.tv_sec))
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
    }
}
