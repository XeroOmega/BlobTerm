//! Landlock: the shell may only touch the paths it is meant to, whatever is mounted.
//!
//! Read/execute: the system (`/usr`, `/etc`, root links, `/proc`). Read-write:
//! the work dir, `$HOME` (tmpfs), `/tmp`, `/var/tmp`, `/run` and `/dev`. Device
//! nodes can't be created. Scopes (ABI 6+): no abstract-unix-socket connections
//! and no signals to anything outside the sandbox – matters most when the user
//! shares the host network without pasta. Network rules aren't used: the network
//! namespace + firewall already decide, and local test servers must keep working.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use super::sys::{cstr, cvt};

const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const MAKE_CHAR: u64 = 1 << 6;
const MAKE_BLOCK: u64 = 1 << 11;
const ABI1_ALL: u64 = (1 << 13) - 1;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
const SCOPE_ABSTRACT_UNIX: u64 = 1;
const SCOPE_SIGNAL: u64 = 2;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

pub fn abi() -> i64 {
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<RulesetAttr>(), 0usize, 1u32) }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Enforced(i64),
    Unsupported,
}

/// Restrict this process (and everything it starts) to `rw` and `ro` hierarchies.
pub fn restrict(rw: &[&Path], ro: &[&Path]) -> io::Result<Outcome> {
    let abi = abi();
    if abi < 1 {
        return Ok(Outcome::Unsupported);
    }
    let mut fs = ABI1_ALL;
    if abi >= 2 {
        fs |= REFER;
    }
    if abi >= 3 {
        fs |= TRUNCATE;
    }
    if abi >= 5 {
        fs |= IOCTL_DEV;
    }
    let scoped = if abi >= 6 { SCOPE_ABSTRACT_UNIX | SCOPE_SIGNAL } else { 0 };
    let attr = RulesetAttr { handled_access_fs: fs, handled_access_net: 0, scoped };
    let size = if abi >= 6 { 24 } else if abi >= 4 { 16 } else { 8 };
    let rs = cvt(unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr, size as usize, 0u32) })?;
    let rs = unsafe { OwnedFd::from_raw_fd(rs as i32) };
    let rw_access = fs & !(MAKE_CHAR | MAKE_BLOCK | IOCTL_DEV);
    let ro_access = EXECUTE | READ_FILE | READ_DIR;
    let mut rules: Vec<(&Path, u64)> = vec![(Path::new("/"), READ_DIR)];
    rules.extend(ro.iter().map(|p| (*p, ro_access)));
    rules.extend(rw.iter().map(|p| (*p, rw_access)));
    rules.push((Path::new("/dev"), (rw_access | IOCTL_DEV) & fs));
    for (path, access) in rules {
        let c = cstr(path)?;
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            continue; // not present in this sandbox
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
        let access = if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            access
        } else {
            access & (EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV)
        };
        let rule = PathBeneath { allowed_access: access, parent_fd: fd.as_raw_fd() };
        cvt(unsafe { libc::syscall(libc::SYS_landlock_add_rule, rs.as_raw_fd(), 1u32, &rule, 0u32) })?;
    }
    cvt(unsafe { libc::syscall(libc::SYS_landlock_restrict_self, rs.as_raw_fd(), 0u32) })?;
    Ok(Outcome::Enforced(abi))
}
