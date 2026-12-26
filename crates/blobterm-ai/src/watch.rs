//! inotify on a work dir: wakes the controller when root entries change.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

pub struct Watcher {
    fd: Arc<OwnedFd>,
    wd: i32,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    /// `wake()` is called (on the watcher thread) for every batch of events.
    pub fn new(dir: &Path, wake: impl Fn() + Send + 'static) -> std::io::Result<Watcher> {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
        let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_ATTRIB
            | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), mask) };
        if wd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (f, s) = (fd.clone(), stop.clone());
        let thread = std::thread::Builder::new().name("workdir-watch".into()).spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = unsafe { libc::read(f.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if s.load(Ordering::SeqCst) {
                    return;
                }
                if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if n <= 0 {
                    return;
                }
                wake();
            }
        })?;
        Ok(Watcher { fd, wd, stop, thread: Some(thread) })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), self.wd) }; // IN_IGNORED wakes the thread
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
