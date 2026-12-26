//! A sandbox that dies before its first prompt stops the session at once with a
//! reason, instead of restarting in a loop. Own test binary: it swaps the helper
//! through the environment, which would leak into parallel tests.

use std::fs;
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use blobterm_ai::{Config, Controller, Notice};
use blobterm_bridge::AiRequest;
use serde_json::{Value, json};

#[test]
fn shell_dying_while_starting_fails_fast() {
    if !blobterm_sandbox::spec::available() {
        eprintln!("bwrap missing: skipped");
        return;
    }
    // the "helper" exits 1 right away, as bwrap does when it can't build the sandbox
    unsafe { std::env::set_var("BLOBTERM_SANDBOX_INIT", "/bin/false") };
    let t = tempfile::tempdir().unwrap();
    let home = t.path().canonicalize().unwrap().join("home");
    let work = home.join("proj");
    fs::create_dir_all(&work).unwrap();
    let (mut c, rx) = Controller::new(Config {
        home: home.clone(),
        protected: vec![home.join(".config/blobterm")],
        remembered_path: home.join(".config/blobterm/ai-workdirs.json"),
        history: None,
    });
    let call = |c: &mut Controller, op: &str, data: Value| {
        let (tx, r) = sync_channel(1);
        let Value::Object(data) = data else { unreachable!() };
        c.handle(AiRequest { op: op.into(), data, reply: tx });
        r
    };
    let open = call(&mut c, "open", json!({"agent": "a · m", "client": "opencode", "instance": "i1", "workdir": work}));
    let mut sid = None;
    let mut restarts = 0;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "the session never failed");
        if let Ok(w) = rx.recv_timeout(Duration::from_millis(10)) {
            c.on_wake(w);
        }
        c.tick(Instant::now());
        for n in c.take_notices() {
            if let Notice::ApprovalNeeded(o) = n {
                c.approve(&o.key, Some(o.workdir.clone()), false);
            }
        }
        if sid.is_none() {
            if let Ok(r) = open.try_recv() {
                sid = Some(r["session"].as_str().unwrap_or_else(|| panic!("{r}")).to_string());
            }
        }
        if let Some(s) = sid.as_ref().and_then(|s| c.sessions.get(s)) {
            if s.last_error.contains("restarted") {
                restarts += 1;
            }
            if !s.failed.is_empty() {
                assert!(s.failed.contains("exited while starting"), "{}", s.failed);
                break;
            }
        }
    }
    assert_eq!(restarts, 0, "a start failure must not be retried");
    let r = call(&mut c, "run", json!({"session": sid.unwrap(), "command": "echo x"}));
    let r = r.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(r["error"].is_string(), "{r}");
}
