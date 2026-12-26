//! seccomp deny-list (classic BPF, default allow).
//!
//! Blocked: new namespaces (`unshare`, `setns`, `clone` with namespace flags,
//! `clone3` → ENOSYS so libc falls back to `clone`), mounting, `ptrace` and
//! `process_vm_*`, kernel keyrings, `bpf`, `perf_event_open`, `userfaultfd`,
//! `io_uring_*`, module / kexec loading, `syslog`, file handles, `personality`
//! changes, terminal input injection (`ioctl` `TIOCSTI` / `TIOCLINUX`) and
//! `AF_VSOCK` sockets (they reach the VM host – Windows under WSL2 – past the
//! network namespace).
//! Foreign ABIs (x32, i386) are refused.

use std::io;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

const LD_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ: u16 = 0x15;
const JGE: u16 = 0x35;
const JSET: u16 = 0x45;
const RET: u16 = 0x06;
const RET_KILL_PROCESS: u32 = 0x8000_0000;
const RET_ALLOW: u32 = 0x7fff_0000;
const fn errno(e: i32) -> u32 {
    0x0005_0000 | (e as u32 & 0xffff)
}

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;

const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const fn off_arg_lo(i: u32) -> u32 {
    16 + 8 * i
}

const NS_FLAGS: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWCGROUP
    | 0x80 /* CLONE_NEWTIME */) as u32;

fn denied() -> Vec<(libc::c_long, i32)> {
    use libc::*;
    let mut v: Vec<(c_long, i32)> = vec![
        (SYS_unshare, EPERM), (SYS_setns, EPERM), (SYS_clone3, ENOSYS),
        (SYS_mount, EPERM), (SYS_umount2, EPERM), (SYS_pivot_root, EPERM), (SYS_chroot, EPERM),
        (SYS_open_tree, EPERM), (SYS_move_mount, EPERM), (SYS_fsopen, EPERM), (SYS_fsconfig, EPERM),
        (SYS_fsmount, EPERM), (SYS_fspick, EPERM), (SYS_mount_setattr, EPERM),
        (SYS_ptrace, EPERM), (SYS_process_vm_readv, EPERM), (SYS_process_vm_writev, EPERM),
        (SYS_keyctl, EPERM), (SYS_add_key, EPERM), (SYS_request_key, EPERM),
        (SYS_bpf, EPERM), (SYS_perf_event_open, EPERM), (SYS_userfaultfd, EPERM),
        (SYS_io_uring_setup, EPERM), (SYS_io_uring_enter, EPERM), (SYS_io_uring_register, EPERM),
        (SYS_init_module, EPERM), (SYS_finit_module, EPERM), (SYS_delete_module, EPERM),
        (SYS_kexec_load, EPERM), (SYS_kexec_file_load, EPERM), (SYS_reboot, EPERM),
        (SYS_swapon, EPERM), (SYS_swapoff, EPERM), (SYS_acct, EPERM), (SYS_syslog, EPERM),
        (SYS_quotactl, EPERM), (SYS_open_by_handle_at, EPERM), (SYS_name_to_handle_at, EPERM),
        (SYS_vhangup, EPERM),
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([(SYS_iopl, EPERM), (SYS_ioperm, EPERM), (SYS_uselib, EPERM), (SYS_lookup_dcookie, EPERM)]);
    v
}

fn ins(code: u16, jt: u8, jf: u8, k: u32) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

pub fn program() -> Vec<SockFilter> {
    let mut p = vec![
        ins(LD_ABS, 0, 0, OFF_ARCH),
        ins(JEQ, 1, 0, AUDIT_ARCH),
        ins(RET, 0, 0, RET_KILL_PROCESS),
        ins(LD_ABS, 0, 0, OFF_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    p.extend([ins(JGE, 0, 1, 0x4000_0000), ins(RET, 0, 0, errno(libc::EPERM))]); // x32 ABI
    for (nr, e) in denied() {
        p.push(ins(JEQ, 0, 1, nr as u32));
        p.push(ins(RET, 0, 0, errno(e)));
    }
    // ioctl(fd, TIOCSTI | TIOCLINUX, …)
    p.extend([
        ins(JEQ, 0, 6, libc::SYS_ioctl as u32),
        ins(LD_ABS, 0, 0, off_arg_lo(1)),
        ins(JEQ, 0, 1, libc::TIOCSTI as u32),
        ins(RET, 0, 0, errno(libc::EPERM)),
        ins(JEQ, 0, 1, libc::TIOCLINUX as u32),
        ins(RET, 0, 0, errno(libc::EPERM)),
        ins(RET, 0, 0, RET_ALLOW),
    ]);
    // clone(flags, …) with namespace flags
    p.extend([
        ins(JEQ, 0, 4, libc::SYS_clone as u32),
        ins(LD_ABS, 0, 0, off_arg_lo(0)),
        ins(JSET, 0, 1, NS_FLAGS),
        ins(RET, 0, 0, errno(libc::EPERM)),
        ins(RET, 0, 0, RET_ALLOW),
    ]);
    // socket(AF_VSOCK, …): vsock isn't namespaced (review 8, L-4)
    p.extend([
        ins(JEQ, 0, 4, libc::SYS_socket as u32),
        ins(LD_ABS, 0, 0, off_arg_lo(0)),
        ins(JEQ, 0, 1, libc::AF_VSOCK as u32),
        ins(RET, 0, 0, errno(libc::EAFNOSUPPORT)),
        ins(RET, 0, 0, RET_ALLOW),
    ]);
    // personality(): only queries / PER_LINUX / PER_LINUX32
    p.extend([
        ins(JEQ, 0, 6, libc::SYS_personality as u32),
        ins(LD_ABS, 0, 0, off_arg_lo(0)),
        ins(JEQ, 3, 0, 0),
        ins(JEQ, 2, 0, 0xffff_ffff),
        ins(JEQ, 1, 0, 0x0008),
        ins(RET, 0, 0, errno(libc::EPERM)),
        ins(RET, 0, 0, RET_ALLOW),
    ]);
    p.push(ins(RET, 0, 0, RET_ALLOW));
    p
}

/// Install the filter for this process and its descendants (needs no_new_privs).
pub fn install() -> io::Result<()> {
    let prog = program();
    let fprog = SockFprog { len: prog.len() as u16, filter: prog.as_ptr() };
    let r = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &fprog as *const SockFprog, 0, 0) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jumps_stay_in_bounds() {
        let p = program();
        assert!(p.len() < 4096);
        for (i, f) in p.iter().enumerate() {
            if f.code & 0x07 == 0x05 {
                assert!(i + 1 + (f.jt.max(f.jf) as usize) < p.len(), "jump out of range at {i}");
            }
        }
        assert_eq!(p.last().unwrap().k, RET_ALLOW);
    }
}
