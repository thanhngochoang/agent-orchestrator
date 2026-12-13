//! Landlock syscalls (uapi `linux/landlock.h`); `libc` has the syscall
//! numbers but not the structs or constants.

use super::SandboxSpec;
use herd_core::text::sanitise;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;

const WRITE_FILE: u64 = 1 << 1;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_CHAR: u64 = 1 << 6;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_BLOCK: u64 = 1 << 11;
const MAKE_SYM: u64 = 1 << 12;
/// ABI >= 2.
const REFER: u64 = 1 << 13;
/// ABI >= 3.
const TRUNCATE: u64 = 1 << 14;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The Landlock ABI version of the running kernel.
pub(super) fn abi() -> io::Result<u32> {
    // SAFETY: with a null attr, size 0 and the VERSION flag the kernel reads
    // no memory and only returns the ABI version (or an error).
    let r = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    u32::try_from(r).map_err(|_| io::Error::other("unexpected Landlock ABI value"))
}

pub(super) fn unavailable(e: io::Error) -> String {
    format!("Landlock is not available in this kernel: {e}")
}

/// (`WRITE_SET`, `FILE_SET`) for `abi`.
fn access_sets(abi: u32) -> (u64, u64) {
    let mut write = WRITE_FILE
        | REMOVE_DIR
        | REMOVE_FILE
        | MAKE_CHAR
        | MAKE_DIR
        | MAKE_REG
        | MAKE_SOCK
        | MAKE_FIFO
        | MAKE_BLOCK
        | MAKE_SYM;
    let mut file = WRITE_FILE;
    if abi >= 2 {
        write |= REFER;
    }
    if abi >= 3 {
        write |= TRUNCATE;
        file |= TRUNCATE;
    }
    (write, file)
}

/// Builds the ruleset fd (`O_CLOEXEC`, so it does not reach the agent).
pub(super) fn prepare(spec: &SandboxSpec) -> Result<OwnedFd, String> {
    let (write, file) = access_sets(abi().map_err(unavailable)?);
    let attr = RulesetAttr {
        handled_access_fs: write,
    };
    // SAFETY: `attr` is a valid `landlock_ruleset_attr` prefix of the given
    // size (8 bytes, accepted by every ABI) and lives across the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0 as libc::c_uint,
        )
    };
    if r < 0 {
        return Err(unavailable(io::Error::last_os_error()));
    }
    // SAFETY: a non-negative return is a new fd that nothing else owns.
    let ruleset = unsafe { OwnedFd::from_raw_fd(r as RawFd) };
    for d in &spec.dirs {
        add_rule(&ruleset, d, write, true)?;
    }
    for d in &spec.optional_dirs {
        add_rule(&ruleset, d, write, false)?;
    }
    for d in spec.file_dirs.iter().chain(&spec.files) {
        add_rule(&ruleset, d, file, true)?;
    }
    Ok(ruleset)
}

fn add_rule(ruleset: &OwnedFd, path: &Path, access: u64, required: bool) -> Result<(), String> {
    let fail = |e: io::Error| format!("{}: {e}", sanitise(&path.display().to_string()));
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| fail(io::Error::from(io::ErrorKind::InvalidInput)))?;
    // SAFETY: `c` is a valid NUL-terminated string living across the call.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = io::Error::last_os_error();
        if !required && e.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(fail(e));
    }
    // SAFETY: `fd` was just opened and is owned only here (closed on drop).
    let parent = unsafe { OwnedFd::from_raw_fd(fd) };
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: parent.as_raw_fd(),
    };
    // SAFETY: `attr` is a valid packed `landlock_path_beneath_attr` living
    // across the call; both fds are open.
    let r = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const PathBeneathAttr,
            0 as libc::c_uint,
        )
    };
    if r < 0 {
        return Err(fail(io::Error::last_os_error()));
    }
    Ok(())
}

/// Installs the hook restricting the child with `ruleset` (a raw fd that
/// must stay open until `spawn()` returned).
pub(super) fn apply(cmd: &mut tokio::process::Command, ruleset: RawFd) {
    // SAFETY: the closure runs in the forked child before exec, where only
    // async-signal-safe work is allowed: it captures one integer, allocates
    // nothing, takes no locks and makes two raw syscalls (`prctl`,
    // `landlock_restrict_self`); `last_os_error` only reads errno.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0 as libc::c_uint) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_sets_follow_abi() {
        let base = (1u64 << 1) | (0x1ff << 4);
        assert_eq!(access_sets(1), (base, WRITE_FILE));
        assert_eq!(access_sets(2), (base | REFER, WRITE_FILE));
        assert_eq!(
            access_sets(3),
            (base | REFER | TRUNCATE, WRITE_FILE | TRUNCATE)
        );
        assert_eq!(access_sets(6), access_sets(3));
        assert_eq!(std::mem::size_of::<PathBeneathAttr>(), 12);
        assert_eq!(std::mem::size_of::<RulesetAttr>(), 8);
    }
}
