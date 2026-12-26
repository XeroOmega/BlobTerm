//! The AI sandbox.
//!
//! An AI session's shell runs inside `bwrap` with:
//!
//! * the **work directory** bind-mounted read-write at its real path – the only
//!   writable place that persists;
//! * an empty, throw-away `$HOME`, `/tmp`, `/run` and `/var/tmp`;
//! * `/usr` and `/etc` read-only; new PID / IPC / UTS / user / cgroup / network
//!   namespaces, **no network** unless the user enables it (then `pasta` plus an
//!   nftables firewall: internet only – no LAN, no host addresses);
//! * **guards**: read-only mounts over `.git`, OpenCode's project config, hook
//!   managers and agent config files (root and nested), with every folder on the
//!   way pinned (bound onto itself) so it can't be renamed.
//!
//! Guards are created by [`init`] (the `blobterm-sandbox-init` helper) inside the
//! sandbox **through file descriptors only**: each target is opened beneath the
//! work dir with symlinks refused and must still be the very object the scan saw
//! (`dev`, `inode`). No path string is re-resolved between check and mount, so
//! swapping a folder for a symlink can't redirect a mount (review 6, H-1).
//! Afterwards the helper switches to the user's uid in a fresh user namespace
//! (which doesn't own the mount namespace, so the mounts can't be changed from
//! inside), drops every capability, applies **Landlock** and a **seccomp** filter,
//! marks every inherited fd above 2 close-on-exec, and only then runs the shell.

pub mod gitcfg;
pub mod init;
pub mod launch;
pub mod net;
pub mod plan;
pub mod scan;
pub mod spec;
pub mod workdir;

pub use plan::{Guard, GuardKind, Plan};
pub use spec::SandboxSpec;
pub use workdir::{WorkdirRejected, validate_workdir};

/// A system program (bwrap, pasta, nft, ip) from a root-owned system folder: never
/// looked up on `$PATH`, which may include folders an AI can write to such as
/// `~/bin` (review 8, M-1). The file and its folder must be owned by root and not
/// writable by group or others.
pub fn system_tool(name: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    const DIRS: [&str; 7] =
        ["/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/local/bin", "/usr/local/sbin", "/run/current-system/sw/bin"];
    let safe = |m: &std::fs::Metadata| m.uid() == 0 && m.mode() & 0o022 == 0;
    DIRS.iter().map(|d| std::path::Path::new(d).join(name)).find(|p| {
        let Ok(real) = std::fs::canonicalize(p) else { return false };
        let file_ok = std::fs::metadata(&real).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0 && safe(&m));
        // every folder on the way must be root's too
        file_ok && real.ancestors().skip(1).all(|a| std::fs::metadata(a).is_ok_and(|m| safe(&m)))
    })
}

/// Exit status of the helper when a guard can't be set up (fail closed).
pub const EXIT_GUARD_FAILED: i32 = 96;
/// Exit status when the network firewall can't be applied.
pub const EXIT_FIREWALL_FAILED: i32 = 97;
