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
//! (which locks the mounts), drops every capability, applies **Landlock** and a
//! **seccomp** filter and only then runs the shell.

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

/// Exit status of the helper when a guard can't be set up (fail closed).
pub const EXIT_GUARD_FAILED: i32 = 96;
/// Exit status when the network firewall can't be applied.
pub const EXIT_FIREWALL_FAILED: i32 = 97;
