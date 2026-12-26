//! The real AI shell: integrated bash on a PTY inside the sandbox.

use std::ffi::OsString;
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use blobterm_core::osc::{Event, StreamParser};
use blobterm_core::shell_init::{Env, write_shell_init};
use blobterm_pty::{Pty, PtyEvent, SpawnOptions};
use blobterm_sandbox::{launch, scan, spec};

#[test]
fn interactive_bash_with_marks_in_sandbox() {
    if !spec::available() {
        return;
    }
    unsafe { std::env::set_var("BLOBTERM_SANDBOX_INIT", env!("CARGO_BIN_EXE_blobterm-sandbox-init")) };
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (home, work) = (root.join("u"), root.join("u/p"));
    std::fs::create_dir_all(&work).unwrap();
    scan::ensure_placeholders(&work).unwrap();
    let base: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let env: Env = spec::minimal_env(&base, &work, &home).into_iter().collect();
    let shell = write_shell_init(Some("bash"), env).unwrap();
    let p = launch::prepare(&work, &home, &shell.init_dir, &shell.argv, &launch::Options::default()).unwrap();
    let (tx, rx) = sync_channel(16);
    let pty = Pty::spawn(
        SpawnOptions {
            argv: p.argv,
            env: shell.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            cwd: work.clone(),
            rows: 24,
            cols: 80,
            die_with_parent: true,
            keep_fds: vec![],
        },
        tx,
    )
    .unwrap();
    let mut parser = StreamParser::new(Some(shell.nonce.clone()));
    let mut pump = |want: &dyn Fn(&[Event]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut evs = Vec::new();
        let mut raw = Vec::new();
        while !want(&evs) {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(PtyEvent::Data(d)) => {
                    raw.extend_from_slice(&d);
                    evs.extend(parser.feed(&d));
                }
                other => panic!("{other:?}; so far {:?}", String::from_utf8_lossy(&raw)),
            }
        }
        evs
    };
    pump(&|e| e.contains(&Event::PromptEnd));
    pty.write(b"echo in-sandbox $(id -u) $BLOBTERM_AI; cd /tmp; false\n").unwrap();
    let evs = pump(&|e| e.iter().any(|x| matches!(x, Event::Finished(_, true))));
    let out: Vec<u8> = evs.iter().filter_map(|e| if let Event::Output(o) = e { Some(o.clone()) } else { None }).collect::<Vec<_>>().concat();
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains(&format!("in-sandbox {} 1", unsafe { libc::getuid() })), "{out:?}");
    assert!(evs.contains(&Event::Finished(1, true)));
    assert!(evs.contains(&Event::Cwd("/tmp".into())), "{evs:?}");
    drop(pty);
}
