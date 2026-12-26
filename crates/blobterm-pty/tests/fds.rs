//! The child gets stdin/out/err only, even when this process holds inheritable fds
//! (GPU buffers, an AppImage mount, sockets a library opened without O_CLOEXEC).
//! Own test binary: it opens fds on purpose.

use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use blobterm_pty::{Pty, SpawnOptions};

#[test]
fn no_inherited_fds_except_kept_ones() {
    // two inheritable fds: one dropped, one explicitly kept
    let dropped = unsafe { libc::open(c"/".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    let kept = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert!(dropped > 2 && kept > 2);
    let (tx, _rx) = sync_channel(64);
    let mut pty = Pty::spawn(
        SpawnOptions {
            argv: vec!["/bin/sleep".into(), "5".into()],
            env: vec![],
            cwd: "/".into(),
            rows: 24,
            cols: 80,
            die_with_parent: true,
            keep_fds: vec![kept],
        },
        tx,
    )
    .unwrap();
    let fd_dir = format!("/proc/{}/fd", pty.pid());
    let deadline = Instant::now() + Duration::from_secs(5);
    // wait until the child has exec'd sleep (before that it still has our fds)
    while std::fs::read_link(format!("/proc/{}/exe", pty.pid())).map(|p| !p.ends_with("sleep")).unwrap_or(true) {
        assert!(Instant::now() < deadline, "child never exec'd");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut fds: Vec<i32> =
        std::fs::read_dir(&fd_dir).unwrap().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    fds.sort();
    assert_eq!(fds, vec![0, 1, 2, kept], "the child inherited more than stdio + keep_fds");
    pty.stop();
}
