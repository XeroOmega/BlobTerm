//! `blobterm-sandbox-init`: runs inside bwrap (as root of bwrap's user namespace,
//! with `CAP_SYS_ADMIN` + `CAP_SETFCAP`), sets up the guards and locks itself down
//! before running the shell. Any failure aborts – the shell never starts with
//! fewer guards than planned.

pub mod landlock;
pub mod seccomp;
pub mod sys;

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

use crate::plan::{Guard, GuardKind, Plan};

#[derive(Debug)]
pub struct InitError(pub String);

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn fail<T>(msg: impl Into<String>) -> Result<T, InitError> {
    Err(InitError(msg.into()))
}

fn ctx<T>(r: io::Result<T>, what: impl FnOnce() -> String) -> Result<T, InitError> {
    r.map_err(|e| InitError(format!("{}: {e}", what())))
}

/// Open `g` beneath the work dir and check it is still the object the scan saw.
/// `Ok(None)`: it no longer exists (nothing left to protect at that path).
fn open_guard(wfd: &OwnedFd, workdir: &Path, g: &Guard) -> Result<Option<OwnedFd>, InitError> {
    let full = workdir.join(&g.rel);
    let fd = match sys::open_nofollow(Some(wfd.as_raw_fd()), Path::new(&g.rel)) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) && !g.required => return Ok(None),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::EXDEV)) => {
            return fail(format!("{} was replaced by a symlink while the sandbox started", full.display()));
        }
        Err(e) => return fail(format!("{}: {e}", full.display())),
    };
    let st = ctx(sys::fstat(fd.as_raw_fd()), || full.display().to_string())?;
    if sys::is_symlink(&st) {
        return fail(format!("{} was replaced by a symlink while the sandbox started", full.display()));
    }
    if (st.st_dev, st.st_ino) != (g.dev, g.ino) {
        return fail(format!("{} was replaced while the sandbox started", full.display()));
    }
    if g.kind == GuardKind::Pin && st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return fail(format!("{} is no longer a folder", full.display()));
    }
    Ok(Some(fd))
}

/// Mount every guard, then check them all again from fresh lookups.
pub fn apply_guards(plan: &Plan) -> Result<usize, InitError> {
    let w = &plan.workdir;
    let wfd = ctx(sys::open_nofollow(None, w), || format!("work dir {}", w.display()))?;
    let st = ctx(sys::fstat(wfd.as_raw_fd()), || w.display().to_string())?;
    if (st.st_dev, st.st_ino) != (plan.dev, plan.ino) {
        return fail(format!("the work dir {} was replaced", w.display()));
    }
    let wparent = ctx(sys::open_nofollow(None, w.parent().unwrap_or(Path::new("/"))), || "work dir parent".into())?;
    if !ctx(sys::is_mount_root(wfd.as_raw_fd(), wparent.as_raw_fd()), || "work dir mount".into())? {
        return fail("the work dir isn't mounted where expected");
    }
    let mut done = Vec::new();
    for g in &plan.guards {
        // fresh lookup each time: earlier guards may be mounted on the way
        let Some(fd) = open_guard(&wfd, w, g)? else { continue };
        ctx(sys::bind_onto_self(fd.as_raw_fd(), g.kind == GuardKind::Ro), || {
            format!("could not protect {}", w.join(&g.rel).display())
        })?;
        done.push(g);
    }
    // Verify: each read-only target is a read-only mount of the same object at its path.
    let ro: Vec<&str> = done.iter().filter(|g| g.kind == GuardKind::Ro).map(|g| g.rel.as_str()).collect();
    for g in &done {
        let under_ro = ro.iter().any(|r| g.rel.starts_with(&format!("{r}/")));
        let Some(fd) = open_guard(&wfd, w, g)? else {
            return fail(format!("{} vanished while the sandbox started", w.join(&g.rel).display()));
        };
        let full = w.join(&g.rel);
        let parent = match g.rel.rfind('/') {
            Some(i) => ctx(sys::open_nofollow(Some(wfd.as_raw_fd()), Path::new(&g.rel[..i])), || full.display().to_string())?,
            None => ctx(sys::open_nofollow(None, w), || full.display().to_string())?,
        };
        let root = ctx(sys::is_mount_root(fd.as_raw_fd(), parent.as_raw_fd()), || full.display().to_string())?;
        if g.kind == GuardKind::Ro {
            if !root || !ctx(sys::read_only(fd.as_raw_fd()), || full.display().to_string())? {
                return fail(format!("{} isn't read-only after setup", full.display()));
            }
        } else if !root && !under_ro {
            return fail(format!("{} isn't pinned after setup", full.display()));
        }
    }
    Ok(done.len())
}

fn system_ro_paths() -> Vec<PathBuf> {
    ["/usr", "/etc", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/proc"].map(PathBuf::from).into()
}

/// Everything after the guards: become the user, drop privileges, Landlock, seccomp.
pub fn lock_down(plan: &Plan) -> Result<landlock::Outcome, InitError> {
    ctx(sys::enter_user_ns(plan.uid, plan.gid), || "could not switch to your user id".into())?;
    ctx(sys::drop_all_caps(), || "could not drop privileges".into())?;
    let mut rw: Vec<PathBuf> =
        vec![plan.workdir.clone(), plan.home.clone(), "/tmp".into(), "/var/tmp".into(), "/run".into()];
    rw.extend(plan.rw_paths.iter().cloned());
    let ro = system_ro_paths();
    let rw_refs: Vec<&Path> = rw.iter().map(PathBuf::as_path).collect();
    let ro_refs: Vec<&Path> = ro.iter().map(PathBuf::as_path).collect();
    let outcome = ctx(landlock::restrict(&rw_refs, &ro_refs), || "Landlock".into())?;
    ctx(seccomp::install(), || "seccomp".into())?;
    Ok(outcome)
}

/// Entry point: `blobterm-sandbox-init PLAN -- ARGV…`. Never returns on success.
pub fn main(args: Vec<OsString>) -> i32 {
    let fail = |m: &str| {
        eprintln!("BlobTerm sandbox: {m} – the AI shell was not started.");
        crate::EXIT_GUARD_FAILED
    };
    let (Some(plan_path), Some(sep)) = (args.get(1), args.get(2)) else { return fail("usage: PLAN -- ARGV") };
    if sep != "--" || args.len() < 4 {
        return fail("usage: PLAN -- ARGV");
    }
    let plan = match std::fs::read_to_string(plan_path).map_err(|e| e.to_string()).and_then(|s| Plan::from_json(&s).map_err(|e| e.0)) {
        Ok(p) => p,
        Err(e) => return fail(&format!("can't read the sandbox plan: {e}")),
    };
    if let Err(e) = apply_guards(&plan) {
        return fail(&e.0);
    }
    match lock_down(&plan) {
        Ok(landlock::Outcome::Enforced(_)) => {}
        Ok(landlock::Outcome::Unsupported) => {
            eprintln!("BlobTerm: Landlock isn't available on this kernel – relying on bubblewrap and seccomp.")
        }
        Err(e) => return fail(&e.0),
    }
    if std::env::set_current_dir(&plan.workdir).is_err() {
        return fail("can't enter the work dir");
    }
    // Only stdin/out/err reach the AI's shell: no guard fds, nothing inherited through bwrap.
    if !sys::cloexec_from(3) {
        return fail("can't close inherited file descriptors");
    }
    let err = std::process::Command::new(&args[3]).args(&args[4..]).exec();
    fail(&format!("can't run {}: {err}", args[3].to_string_lossy()))
}
