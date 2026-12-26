//! AI sessions end to end: controller → real sandbox (ported from v1's tests/test_ai.py).

use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use blobterm_ai::{Config, Controller, Notice, Wake};
use blobterm_bridge::AiRequest;
use blobterm_core::history::HistoryStore;
use serde_json::{Map, Value, json};

struct H {
    c: Controller,
    rx: Receiver<Wake>,
    notices: Vec<Notice>,
    home: PathBuf,
    work: PathBuf,
    _t: tempfile::TempDir,
}

/// The sandbox helper lives in another crate: build it next to the test binaries.
fn ensure_helper() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if blobterm_sandbox::launch::helper_path().is_none() {
            let ok = std::process::Command::new(env!("CARGO"))
                .args(["build", "-q", "-p", "blobterm-sandbox", "--bin", "blobterm-sandbox-init"])
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok && blobterm_sandbox::launch::helper_path().is_some(), "could not build the sandbox helper");
        }
    });
}

fn setup() -> Option<H> {
    if !blobterm_sandbox::spec::available() {
        eprintln!("bwrap missing: skipped");
        return None;
    }
    ensure_helper();
    let t = tempfile::tempdir().unwrap();
    let home = t.path().canonicalize().unwrap().join("home");
    let work = home.join("proj");
    fs::create_dir_all(&work).unwrap();
    let cfg = Config {
        home: home.clone(),
        protected: vec![home.join(".config/blobterm")],
        remembered_path: home.join(".config/blobterm/ai-workdirs.json"),
        history: Some(HistoryStore::new(home.join("ai.gz"))),
    };
    let (c, rx) = Controller::new(cfg);
    Some(H { c, rx, notices: Vec::new(), home, work, _t: t })
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => panic!(),
    }
}

impl H {
    fn pump_once(&mut self) {
        if let Ok(w) = self.rx.recv_timeout(Duration::from_millis(10)) {
            self.c.on_wake(w);
            while let Ok(w) = self.rx.try_recv() {
                self.c.on_wake(w);
            }
        }
        self.c.tick(Instant::now());
        self.notices.extend(self.c.take_notices());
    }

    fn pump_until(&mut self, secs: u64, mut done: impl FnMut(&mut H) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !done(self) {
            assert!(Instant::now() < deadline, "timeout; notices: {:?}", self.notices);
            self.pump_once();
        }
    }

    fn send(&mut self, op: &str, data: Value) -> Receiver<Value> {
        let (tx, rx) = sync_channel(1);
        self.c.handle(AiRequest { op: op.into(), data: obj(data), reply: tx });
        rx
    }

    fn wait_reply(&mut self, rx: &Receiver<Value>, secs: u64) -> Value {
        let mut got = None;
        self.pump_until(secs, |_| {
            got = rx.try_recv().ok();
            got.is_some()
        });
        got.unwrap()
    }

    fn call(&mut self, op: &str, data: Value) -> Value {
        let rx = self.send(op, data);
        self.wait_reply(&rx, 30)
    }

    fn open_as(&mut self, instance: &str, workdir: &PathBuf, approve: bool) -> Value {
        let rx = self.send("open", json!({"agent": "build · test-model", "client": "opencode 2.6", "instance": instance,
                                         "opencode_session": "ses_1", "workdir": workdir}));
        self.pump_once();
        if let Some(Notice::ApprovalNeeded(o)) = self.notices.iter().rev().find(|n| matches!(n, Notice::ApprovalNeeded(_))).cloned() {
            self.notices.retain(|n| !matches!(n, Notice::ApprovalNeeded(_)));
            self.c.approve(&o.key, approve.then(|| o.workdir.clone()), false);
        }
        self.wait_reply(&rx, 10)
    }

    fn open(&mut self) -> String {
        let w = self.work.clone();
        let r = self.open_as("i1", &w, true);
        r["session"].as_str().unwrap_or_else(|| panic!("{r}")).to_string()
    }

    fn run(&mut self, sid: &str, cmd: &str) -> Value {
        self.call("run", json!({"session": sid, "command": cmd, "timeout_seconds": 20}))
    }

    fn warnings(&self) -> Vec<String> {
        self.notices.iter().filter_map(|n| if let Notice::Warning(_, w) = n { Some(w.clone()) } else { None }).collect()
    }
}

#[test]
fn end_to_end() {
    let Some(mut h) = setup() else { return };
    let sid = h.open();
    let r = h.run(&sid, "echo hello-$((6*7)); pwd");
    assert_eq!(r["exit_code"], 0, "{r}");
    assert!(r["output"].as_str().unwrap().contains("hello-42"));
    assert!(r["output"].as_str().unwrap().contains(h.work.to_str().unwrap()));
    assert_eq!(h.run(&sid, "false")["exit_code"], 1);
    let r = h.call("write_file", json!({"session": sid, "path": "sub/a.txt", "content": "it's \"quoted\" – ünïcode\nline2\n"}));
    assert_eq!(r["exit_code"], 0, "{r}");
    assert_eq!(fs::read_to_string(h.work.join("sub/a.txt")).unwrap(), "it's \"quoted\" – ünïcode\nline2\n");
    for bad in ["../escape.txt", "/etc/passwd", "sub/../../x", "."] {
        let r = h.call("write_file", json!({"session": sid, "path": bad, "content": "x"}));
        assert!(r["error"].is_string(), "{bad}: {r}");
    }
    let r = h.run(&sid, "seq 1 20000");
    assert_eq!(r["output_truncated"], true);
    let id = r["blob_id"].as_str().unwrap().to_string();
    let page = h.call("read_blob", json!({"session": sid, "blob_id": id, "offset": 0}));
    assert_eq!(page["total_chars"], 108894);
    assert_eq!(page["next_offset"], 30000);
    let last = h.call("read_blob", json!({"session": sid, "blob_id": id, "offset": 90000}));
    assert!(last["output"].as_str().unwrap().ends_with("20000\n") && last["next_offset"].is_null());
    let list = h.call("read_blobs", json!({"session": sid, "last": 2}));
    assert_eq!(list["total"], 4);
    assert_eq!(list["blobs"].as_array().unwrap().len(), 2);
    let st = h.call("status", json!({"session": sid}));
    assert_eq!(st["agent"], "build · test-model");
    assert_eq!(st["network"], false);
    // long command: timeout, wait, interrupt
    let r = h.call("run", json!({"session": sid, "command": "sleep 30", "timeout_seconds": 1}));
    assert_eq!(r["running"], true);
    assert!(r["note"].as_str().unwrap().contains("still running"));
    let id = r["blob_id"].as_str().unwrap().to_string();
    let busy = h.run(&sid, "echo no");
    assert!(busy["error"].as_str().unwrap().contains("still running"));
    let w = h.send("wait", json!({"session": sid, "blob_id": id, "timeout_seconds": 20}));
    h.call("interrupt", json!({"session": sid}));
    let done = h.wait_reply(&w, 10);
    assert_eq!(done["exit_code"], 130, "{done}");
    assert!(h.notices.iter().any(|n| matches!(n, Notice::Activity(_))));
    // the AI history records who ran what
    let mut hist = HistoryStore::new(h.home.join("ai.gz"));
    let e = hist.load();
    assert!(e.iter().any(|x| x.cmd.starts_with("✎ write sub/a.txt") && x.by == "build · test-model"));
    assert!(e.iter().all(|x| x.extra.iter().any(|(k, v)| k == "session" && *v == sid)));
    // the feed has cards
    assert!(h.c.sessions[&sid].feed.blocks.len() >= 8);
    assert_eq!(h.call("status", json!({"session": "nope"}))["error"], "unknown or ended session");
}

#[test]
fn safety_rules_and_marker_warnings() {
    let Some(mut h) = setup() else { return };
    fs::create_dir_all(h.work.join("old/.git")).unwrap();
    fs::create_dir_all(h.work.join("locked/x")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(h.work.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let sid = h.open();
    let r = h.run(&sid, "echo '{\"mcp\":{}}' > opencode.json; mkdir -p .opencode/agents; touch .git/hooks-x; touch old/.git/x; echo z > ok.txt; touch old/.git/y");
    assert_ne!(r["exit_code"], 0);
    assert!(r["output"].as_str().unwrap().contains("Read-only file system"), "{r}");
    assert_eq!(fs::read_to_string(h.work.join("ok.txt")).unwrap(), "z\n");
    assert_eq!(fs::read_to_string(h.work.join("opencode.json")).unwrap(), "{}\n");
    assert!(h.warnings().is_empty(), "pre-existing unreadable folder isn't blamed on the AI (L-1): {:?}", h.warnings());
    h.run(&sid, "mkdir -p new/.git && echo hi > new/CLAUDE.md");
    let w = h.warnings();
    assert!(w.iter().any(|x| x.contains("created new/.git, new/CLAUDE.md")), "{w:?}");
    fs::set_permissions(h.work.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn declined_and_ended_by_user() {
    let Some(mut h) = setup() else { return };
    let w = h.work.clone();
    let r = h.open_as("i1", &w, false);
    assert!(r["error"].as_str().unwrap().contains("declined"));
    let sid = h.open();
    h.c.close(&sid, true);
    let r = h.run(&sid, "echo x");
    assert!(r["error"].as_str().unwrap().contains("ended by the user"), "{r}");
    // same OpenCode session again: must be approved again (not silently reopened)
    let rx = h.send("open", json!({"agent": "build · test-model", "client": "opencode 2.6", "instance": "i1",
                                   "opencode_session": "ses_1", "workdir": w}));
    h.pump_once();
    assert!(h.notices.iter().any(|n| matches!(n, Notice::ApprovalNeeded(_))));
    assert!(rx.try_recv().is_err(), "waits for the user");
    // placeholders were removed when the last session ended
    assert!(!h.work.join(".opencode").exists() && !h.work.join("opencode.jsonc").exists());
}

#[test]
fn two_sessions_share_placeholders_and_nesting_refused() {
    let Some(mut h) = setup() else { return };
    let w = h.work.clone();
    let a = h.open_as("i1", &w, true)["session"].as_str().unwrap().to_string();
    let b = h.open_as("i2", &w, true)["session"].as_str().unwrap().to_string();
    assert_ne!(a, b);
    let sub = w.join("inner");
    fs::create_dir(&sub).unwrap();
    let r = h.open_as("i3", &sub, true);
    assert!(r["error"].as_str().unwrap().contains("overlaps"), "{r}");
    h.c.close(&a, true);
    assert!(h.work.join(".opencode").is_dir(), "still used by b");
    assert!(h.run(&b, "touch .opencode/x")["exit_code"] != 0);
    h.c.close(&b, true);
    assert!(!h.work.join(".opencode").exists());
}

#[test]
fn host_replacement_relocks_root_and_nested() {
    let Some(mut h) = setup() else { return };
    fs::write(h.work.join("AGENTS.md"), "rules\n").unwrap();
    fs::create_dir_all(h.work.join("sub/.git")).unwrap();
    let sid = h.open();
    assert_eq!(h.run(&sid, "echo ready")["exit_code"], 0);
    // root: replaced on the host → restart + warning, new file locked again
    fs::remove_file(h.work.join("AGENTS.md")).unwrap();
    fs::write(h.work.join("AGENTS.md"), "new rules\n").unwrap();
    h.pump_until(10, |h| h.warnings().iter().any(|w| w.contains("AGENTS.md") && w.contains("replaced")));
    let r = h.run(&sid, "echo pwn >> AGENTS.md");
    assert_ne!(r["exit_code"], 0, "{r}");
    assert_eq!(fs::read_to_string(h.work.join("AGENTS.md")).unwrap(), "new rules\n");
    // nested (review 6, M-2): noticed after the next command, relocked
    fs::remove_dir(h.work.join("sub/.git")).unwrap();
    fs::create_dir(h.work.join("sub/.git")).unwrap();
    h.run(&sid, "true");
    h.pump_until(10, |h| h.warnings().iter().any(|w| w.contains("sub/.git") && w.contains("replaced")));
    let r = h.run(&sid, "touch sub/.git/x");
    assert_ne!(r["exit_code"], 0, "{r}");
}

#[test]
fn restart_loop_stops() {
    let Some(mut h) = setup() else { return };
    let sid = h.open();
    h.run(&sid, "true");
    for i in 0..4 {
        h.pump_until(15, |h| h.c.sessions[&sid].ready || !h.c.sessions[&sid].failed.is_empty());
        if !h.c.sessions[&sid].failed.is_empty() {
            break;
        }
        h.c.sessions[&sid].pty_write(b"exit 3\n");
        h.pump_until(15, |h| !h.c.sessions[&sid].ready);
        let _ = i;
    }
    h.pump_until(15, |h| !h.c.sessions[&sid].failed.is_empty());
    assert!(h.c.sessions[&sid].failed.contains("keeps exiting"));
    let r = h.run(&sid, "echo x");
    assert!(r["error"].as_str().unwrap().contains("broken"), "{r}");
}

#[test]
fn ending_a_flooding_session_does_not_hang() {
    let Some(mut h) = setup() else { return };
    let sid = h.open();
    let r = h.call("run", json!({"session": sid, "command": "yes flood", "timeout_seconds": 1}));
    assert_eq!(r["running"], true);
    std::thread::sleep(Duration::from_millis(500)); // stop pumping: the wake channel fills up
    let t = Instant::now();
    h.c.close(&sid, true);
    assert!(t.elapsed() < Duration::from_secs(5), "close took {:?}", t.elapsed());
}

/// Review 8, H-2: an AI that makes the next scan stop early (or skip a folder) and
/// then restarts its shell must not lose any guard.
#[test]
fn guards_survive_a_restart_with_an_incomplete_scan() {
    let Some(mut h) = setup() else { return };
    fs::create_dir_all(h.work.join("deep/sub/.git")).unwrap();
    fs::write(h.work.join("deep/sub/.git/config"), "[core]\n").unwrap();
    let sid = h.open();
    assert_ne!(h.run(&sid, "echo x >> deep/sub/.git/config")["exit_code"], 0);
    // > MAX_SCAN_ENTRIES entries in the root itself: a fresh scan stops before it enters deep/
    let r = h.call(
        "run",
        json!({"session": sid, "command": "seq -f j%.0f 1 200100 | xargs touch && ls | wc -l",
               "timeout_seconds": 120}),
    );
    assert_eq!(r["exit_code"], 0, "{r}");
    h.c.sessions.get_mut(&sid).unwrap().pty_write(b"exit 0\n");
    h.pump_until(15, |h| !h.c.sessions[&sid].ready);
    h.pump_until(30, |h| h.c.sessions[&sid].ready || !h.c.sessions[&sid].failed.is_empty());
    let r = h.run(&sid, "echo pwned >> deep/sub/.git/config; touch deep/sub/.git/hooks-x");
    assert_ne!(r["exit_code"], 0, "guard lost after the restart: {r}");
    assert_eq!(fs::read_to_string(h.work.join("deep/sub/.git/config")).unwrap(), "[core]\n");
}
