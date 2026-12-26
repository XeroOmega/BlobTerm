//! PTY engine: runs a shell on a pseudo-terminal and streams its output.
//!
//! * the shell is a session leader with the PTY as its controlling terminal;
//! * one reader thread polls the PTY, a pidfd (so the shell's exit is noticed even
//!   when a background job keeps the PTY open) and a wake pipe (for `stop`);
//! * output goes to a [`Sink`] that may block: that is the backpressure, so a
//!   flood (`yes`) can't grow memory without bound or starve Ctrl+C;
//! * writes never block the caller for long: the master is non-blocking and a
//!   write gives up after [`WRITE_TIMEOUT`].

use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const READ_CHUNK: usize = 65536;
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// After the shell exits, keep reading this long for its last output.
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Data(Vec<u8>),
    /// Exit code (`-signal` if killed by a signal, like Python's `waitstatus_to_exitcode`).
    Exited(i32),
}

/// Receives events on the reader thread. Return `false` to stop reading.
pub trait Sink: Send + 'static {
    fn deliver(&mut self, ev: PtyEvent) -> bool;
}

impl Sink for std::sync::mpsc::SyncSender<PtyEvent> {
    fn deliver(&mut self, ev: PtyEvent) -> bool {
        self.send(ev).is_ok()
    }
}

impl<F: FnMut(PtyEvent) -> bool + Send + 'static> Sink for F {
    fn deliver(&mut self, ev: PtyEvent) -> bool {
        self(ev)
    }
}

#[derive(Debug, Clone)]
pub struct SpawnOptions {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    pub rows: u16,
    pub cols: u16,
    /// Kill the child when this process dies (`PR_SET_PDEATHSIG`).
    pub die_with_parent: bool,
    /// Extra fds the child inherits at the same numbers (e.g. for `bwrap --bind-fd`).
    pub keep_fds: Vec<RawFd>,
}

#[derive(Debug, Default)]
struct Shared {
    exit_code: Option<i32>,
}

/// A running shell. Dropping it stops the shell.
#[derive(Debug)]
pub struct Pty {
    pid: libc::pid_t,
    master: Arc<OwnedFd>,
    wake_w: OwnedFd,
    reader: Option<JoinHandle<()>>,
    shared: Arc<Mutex<Shared>>,
    stopping: Arc<AtomicBool>,
    rows: u16,
    cols: u16,
}

/// Delivers into a bounded channel without ever blocking [`Pty::stop`]: while the
/// channel is full it waits, but gives up as soon as the Pty is being stopped.
/// (A plain blocking `send` deadlocks when the thread that stops the Pty is the
/// one that drains the channel.)
struct ChannelSink<T, F> {
    tx: SyncSender<T>,
    map: F,
    stopping: Arc<AtomicBool>,
}

impl<T: Send + 'static, F: FnMut(PtyEvent) -> T + Send + 'static> Sink for ChannelSink<T, F> {
    fn deliver(&mut self, ev: PtyEvent) -> bool {
        let mut item = (self.map)(ev);
        let mut nap = 1;
        loop {
            match self.tx.try_send(item) {
                Ok(()) => return true,
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(back)) => {
                    if self.stopping.load(Ordering::SeqCst) {
                        return false;
                    }
                    item = back;
                    std::thread::sleep(Duration::from_millis(nap));
                    nap = (nap * 2).min(8);
                }
            }
        }
    }
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn set_winsize(fd: RawFd, rows: u16, cols: u16) {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: valid fd and pointer to a winsize.
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
}

/// Mark every fd >= `from` close-on-exec. Async-signal-safe (used between fork and exec).
pub fn mark_all_cloexec_from(from: libc::c_uint) {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    // SAFETY: raw syscalls on fd numbers; nothing is dereferenced.
    unsafe {
        if libc::syscall(libc::SYS_close_range, from, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC) == 0 {
            return;
        }
        // kernels before 5.11: walk the fd table up to the soft limit (capped)
        let mut lim: libc::rlimit = std::mem::zeroed();
        let max = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 { lim.rlim_cur.min(1 << 20) } else { 65536 };
        for fd in from as libc::c_int..max as libc::c_int {
            let fl = libc::fcntl(fd, libc::F_GETFD);
            if fl >= 0 && fl & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC);
            }
        }
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on an fd we own.
    unsafe {
        let fl = cvt(libc::fcntl(fd, libc::F_GETFL))?;
        cvt(libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK))?;
    }
    Ok(())
}

fn exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        -libc::WTERMSIG(status)
    } else {
        -1
    }
}

/// Non-blocking reap: `Some(code)` once the child has exited.
fn try_reap(pid: libc::pid_t) -> Option<i32> {
    let mut status = 0;
    // SAFETY: waitpid on our own child.
    match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
        0 => None,
        r if r == pid => Some(exit_code(status)),
        _ => Some(-1), // ECHILD: already reaped elsewhere
    }
}

fn pidfd_open(pid: libc::pid_t) -> Option<OwnedFd> {
    // SAFETY: raw syscall; returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as RawFd;
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

impl Pty {
    pub fn spawn(opts: SpawnOptions, sink: impl Sink) -> io::Result<Pty> {
        Self::spawn_inner(opts, sink, Arc::new(AtomicBool::new(false)))
    }

    /// Spawn with output going into a bounded channel (`map` wraps each event).
    /// The full channel is the backpressure; stopping never deadlocks on it.
    pub fn spawn_channel<T: Send + 'static>(
        opts: SpawnOptions,
        tx: SyncSender<T>,
        map: impl FnMut(PtyEvent) -> T + Send + 'static,
    ) -> io::Result<Pty> {
        let stopping = Arc::new(AtomicBool::new(false));
        let sink = ChannelSink { tx, map, stopping: stopping.clone() };
        Self::spawn_inner(opts, sink, stopping)
    }

    fn spawn_inner(opts: SpawnOptions, sink: impl Sink, stopping: Arc<AtomicBool>) -> io::Result<Pty> {
        if opts.argv.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
        }
        let (mut m, mut s) = (0, 0);
        let ws = libc::winsize { ws_row: opts.rows.max(2), ws_col: opts.cols.max(10), ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: out-pointers are valid; name and termios may be null.
        cvt(unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), &ws) })?;
        // SAFETY: openpty just returned these fds.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: plain fcntl.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let mut cmd = Command::new(&opts.argv[0]);
        cmd.args(&opts.argv[1..])
            .env_clear()
            .envs(opts.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&opts.cwd)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        let die = opts.die_with_parent;
        let keep = opts.keep_fds.clone();
        let parent = unsafe { libc::getpid() };
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE, libc::SIGCHLD] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                if die {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0);
                    if libc::getppid() != parent {
                        return Err(io::Error::other("parent died"));
                    }
                }
                // Nothing of ours leaks into the shell (or the sandbox): GPU buffers, the
                // AppImage mount, D-Bus/Wayland sockets that a library left inheritable.
                // Close-on-exec rather than close: std's exec-error pipe must survive until exec.
                mark_all_cloexec_from(3);
                for &fd in &keep {
                    let fl = libc::fcntl(fd, libc::F_GETFD);
                    if fl < 0 || libc::fcntl(fd, libc::F_SETFD, fl & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        let pid = child.id() as libc::pid_t;
        drop(child); // we reap it ourselves via waitpid
        set_nonblocking(master.as_raw_fd())?;
        let master = Arc::new(master);
        let mut fds = [0; 2];
        // SAFETY: valid out array.
        cvt(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) })?;
        let (wake_r, wake_w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let shared = Arc::new(Mutex::new(Shared::default()));
        let reader = {
            let master = master.clone();
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("pty-reader".into())
                .spawn(move || reader_loop(pid, master, wake_r, shared, sink))?
        };
        Ok(Pty { pid, master, wake_w, reader: Some(reader), shared, stopping, rows: ws.ws_row, cols: ws.ws_col })
    }

    pub fn pid(&self) -> u32 {
        self.pid as u32
    }

    /// The master fd (e.g. to read the foreground process group).
    pub fn master_fd(&self) -> RawFd {
        self.master.as_raw_fd()
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.shared.lock().map(|s| s.exit_code).unwrap_or(None)
    }

    pub fn running(&self) -> bool {
        self.exit_code().is_none()
    }

    /// Write all of `data`, waiting at most [`WRITE_TIMEOUT`] for the shell to read.
    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        let fd = self.master.as_raw_fd();
        let deadline = Instant::now() + WRITE_TIMEOUT;
        let mut rest = data;
        while !rest.is_empty() {
            // SAFETY: valid buffer.
            let n = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
            if n >= 0 {
                rest = &rest[n as usize..];
                continue;
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "the shell isn't reading its input"));
                    }
                    let mut p = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                    // SAFETY: one valid pollfd.
                    unsafe { libc::poll(&mut p, 1, left.as_millis().min(1000) as i32) };
                }
                _ => return Err(err),
            }
        }
        Ok(())
    }

    /// Ctrl+C: the tty line discipline signals the foreground job.
    pub fn send_interrupt(&self) -> io::Result<()> {
        self.write(b"\x03")
    }

    pub fn send_eof(&self) -> io::Result<()> {
        self.write(b"\x04")
    }

    /// True when no child job owns the terminal.
    pub fn foreground_is_shell(&self) -> bool {
        if !self.running() {
            return true;
        }
        // SAFETY: plain syscalls.
        unsafe {
            let fg = libc::tcgetpgrp(self.master.as_raw_fd());
            let pg = libc::getpgid(self.pid);
            fg < 0 || pg < 0 || fg == pg
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(2), cols.max(10));
        if (rows, cols) != (self.rows, self.cols) {
            (self.rows, self.cols) = (rows, cols);
            set_winsize(self.master.as_raw_fd(), rows, cols);
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.rows, self.cols)
    }

    /// Send a signal to the shell process itself.
    pub fn signal(&self, sig: libc::c_int) {
        if self.running() {
            // SAFETY: our own child; it's not reaped until exit_code is set.
            unsafe { libc::kill(self.pid, sig) };
        }
    }

    /// Terminate the shell (HUP, TERM, then KILL after 1 s) and wait for the reader.
    /// No `Exited` event is delivered for a stopped shell.
    pub fn stop(&mut self) {
        let Some(reader) = self.reader.take() else { return };
        self.stopping.store(true, Ordering::SeqCst);
        // wake the reader first so it stops delivering
        // SAFETY: writing one byte to our pipe.
        unsafe { libc::write(self.wake_w.as_raw_fd(), b"x".as_ptr().cast(), 1) };
        if self.running() {
            unsafe {
                libc::kill(self.pid, libc::SIGHUP);
                libc::kill(self.pid, libc::SIGTERM);
            }
        }
        let _ = reader.join();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut code = self.exit_code();
        while code.is_none() {
            code = try_reap(self.pid);
            if code.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
                let mut status = 0;
                unsafe { libc::waitpid(self.pid, &mut status, 0) };
                code = Some(exit_code(status));
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Ok(mut s) = self.shared.lock() {
            s.exit_code = code;
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.stop();
    }
}

fn reader_loop(pid: libc::pid_t, master: Arc<OwnedFd>, wake: OwnedFd, shared: Arc<Mutex<Shared>>, mut sink: impl Sink) {
    let pidfd = pidfd_open(pid);
    let mfd = master.as_raw_fd();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut pty_open = true;
    let mut exited: Option<(i32, Instant)> = None;
    let finish = |code: i32, sink: &mut dyn FnMut(PtyEvent) -> bool| {
        if let Ok(mut s) = shared.lock() {
            s.exit_code = Some(code);
        }
        sink(PtyEvent::Exited(code));
    };
    loop {
        if let Some((code, at)) = exited {
            if !pty_open || at.elapsed() >= DRAIN_AFTER_EXIT {
                finish(code, &mut |e| sink.deliver(e));
                return;
            }
        }
        let mut fds = vec![libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        if pty_open {
            fds.push(libc::pollfd { fd: mfd, events: libc::POLLIN, revents: 0 });
        }
        let pid_idx = match (&pidfd, exited) {
            (Some(p), None) => {
                fds.push(libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                Some(fds.len() - 1)
            }
            _ => None,
        };
        let timeout = match (exited, &pidfd) {
            (Some(_), _) => 20,
            (None, None) if !pty_open => 50, // no pidfd: poll waitpid
            _ => -1,
        };
        // SAFETY: valid pollfd array.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[0].revents != 0 {
            return; // stop() was called
        }
        if pty_open && fds[1].revents != 0 {
            // SAFETY: valid buffer.
            let n = unsafe { libc::read(mfd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                if !sink.deliver(PtyEvent::Data(buf[..n as usize].to_vec())) {
                    return;
                }
            } else if n == 0 || !matches!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) {
                pty_open = false; // EIO: every slave fd is closed
            }
        }
        if exited.is_none() {
            let check = match pid_idx {
                Some(i) => fds[i].revents != 0,
                None => !pty_open || pidfd.is_none(),
            };
            if check {
                if let Some(code) = try_reap(pid) {
                    exited = Some((code, Instant::now()));
                }
            }
        }
    }
}

/// `CString`s for an argv (for callers that exec directly).
pub fn to_cstrings(argv: &[OsString]) -> Vec<CString> {
    argv.iter().map(|a| CString::new(a.as_bytes()).unwrap_or_default()).collect()
}
