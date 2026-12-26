//! Thin syscall wrappers for the helper.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub fn cvt(r: libc::c_long) -> io::Result<libc::c_long> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

/// Mark every fd >= `from` close-on-exec; true when all of them are marked.
pub fn cloexec_from(from: libc::c_uint) -> bool {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    // SAFETY: syscalls on fd numbers only.
    unsafe {
        if libc::syscall(libc::SYS_close_range, from, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC) == 0 {
            return true;
        }
        // before Linux 5.11: every open fd is listed in /proc/self/fd
        let Ok(rd) = std::fs::read_dir("/proc/self/fd") else { return false };
        let fds: Vec<libc::c_int> = rd.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
        fds.into_iter().filter(|&fd| fd >= from as libc::c_int).all(|fd| {
            let fl = libc::fcntl(fd, libc::F_GETFD);
            fl < 0 /* the read_dir fd, closed by now */ || libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC) == 0
        })
    }
}

pub fn cstr(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;

/// `O_PATH` open of `path` relative to `dir` (or absolute with `dir = None`) that
/// refuses every symlink and, with `dir`, anything outside it.
pub fn open_nofollow(dir: Option<RawFd>, path: &Path) -> io::Result<OwnedFd> {
    let c = cstr(path)?;
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | if dir.is_some() { RESOLVE_BENEATH } else { 0 },
    };
    let fd = unsafe {
        libc::syscall(libc::SYS_openat2, dir.unwrap_or(libc::AT_FDCWD), c.as_ptr(), &how, std::mem::size_of::<OpenHow>())
    };
    let fd = cvt(fd)? as RawFd;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn fstat(fd: RawFd) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    cvt(unsafe { libc::fstat(fd, &mut st) } as libc::c_long)?;
    Ok(st)
}

pub fn is_symlink(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFLNK
}

/// Mount id of the mount an fd lives on (from `/proc/self/fdinfo`).
pub fn mnt_id(fd: RawFd) -> io::Result<u64> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
    info.lines()
        .find_map(|l| l.strip_prefix("mnt_id:").and_then(|v| v.trim().parse().ok()))
        .ok_or_else(|| io::Error::other("no mnt_id in fdinfo"))
}

/// True if `fd` is the root of a mount: it sits on another mount than `parent`,
/// the folder that contains it.
pub fn is_mount_root(fd: RawFd, parent: RawFd) -> io::Result<bool> {
    Ok(mnt_id(fd)? != mnt_id(parent)?)
}

pub fn read_only(fd: RawFd) -> io::Result<bool> {
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    cvt(unsafe { libc::fstatvfs(fd, &mut s) } as libc::c_long)?;
    Ok(s.f_flag & libc::ST_RDONLY != 0)
}

const OPEN_TREE_CLONE: libc::c_uint = 1;
const AT_EMPTY_PATH: libc::c_uint = 0x1000;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x04;
const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;
const MOUNT_ATTR_RDONLY: u64 = 0x1;

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// Bind the object `fd` refers to onto itself (optionally read-only) – no path lookups.
pub fn bind_onto_self(fd: RawFd, read_only: bool) -> io::Result<()> {
    let empty = c"";
    let tree = cvt(unsafe {
        libc::syscall(libc::SYS_open_tree, fd, empty.as_ptr(), OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint | AT_EMPTY_PATH)
    })? as RawFd;
    let tree = unsafe { OwnedFd::from_raw_fd(tree) };
    if read_only {
        let attr = MountAttr { attr_set: MOUNT_ATTR_RDONLY, attr_clr: 0, propagation: 0, userns_fd: 0 };
        cvt(unsafe {
            libc::syscall(libc::SYS_mount_setattr, tree.as_raw_fd(), empty.as_ptr(), AT_EMPTY_PATH, &attr, std::mem::size_of::<MountAttr>())
        })?;
    }
    cvt(unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            tree.as_raw_fd(),
            empty.as_ptr(),
            fd,
            empty.as_ptr(),
            MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
        )
    })?;
    Ok(())
}

pub fn write_file(path: &str, data: &str) -> io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.write_all(data.as_bytes())
}

/// Switch into a fresh user namespace where we are `uid`/`gid` (mapped to the
/// current ns root). The mount namespace stays owned by the outer user namespace,
/// so nothing in here has the capability to unmount or remount anything; with the
/// capability drop and seccomp (mount/unshare/setns denied) that stays so.
pub fn enter_user_ns(uid: u32, gid: u32) -> io::Result<()> {
    cvt(unsafe { libc::unshare(libc::CLONE_NEWUSER) } as libc::c_long)?;
    write_file("/proc/self/setgroups", "deny")?;
    write_file("/proc/self/gid_map", &format!("{gid} 0 1"))?;
    write_file("/proc/self/uid_map", &format!("{uid} 0 1"))?;
    Ok(())
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Drop every capability (ambient, bounding, effective/permitted/inheritable) and set no_new_privs.
pub fn drop_all_caps() -> io::Result<()> {
    unsafe {
        cvt(libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) as libc::c_long)?;
        for cap in 0..64 {
            if libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL) {
                return Err(io::Error::last_os_error());
            }
        }
        let hdr = CapHeader { version: 0x2008_0522, pid: 0 };
        let data = [CapData::default(); 2];
        cvt(libc::syscall(libc::SYS_capset, &hdr, data.as_ptr()))?;
        cvt(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) as libc::c_long)?;
    }
    Ok(())
}
