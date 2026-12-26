//! End-to-end: the integrated shell on a real PTY (ported from v1's tests/test_integration.py).

use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use blobterm_core::osc::{Event, StreamParser};
use blobterm_core::shell_init::{Env, write_shell_init, which};
use blobterm_pty::{Pty, PtyEvent, SpawnOptions};

struct Shell {
    pty: Pty,
    rx: Receiver<PtyEvent>,
    parser: StreamParser,
    exited: Option<i32>,
    _launch: blobterm_core::shell_init::ShellLaunch,
}

fn start(shell: &str) -> Shell {
    let home = std::env::temp_dir().join(format!("bt-pty-home-{}-{shell}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let mut env = Env::new();
    env.insert("HOME".into(), home.clone().into());
    env.insert("PATH".into(), std::env::var_os("PATH").unwrap());
    let launch = write_shell_init(Some(shell), env).unwrap();
    let (tx, rx) = sync_channel(16);
    let opts = SpawnOptions {
        argv: launch.argv.clone(),
        env: launch.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        cwd: "/tmp".into(),
        rows: 24,
        cols: 100,
        die_with_parent: true,
        keep_fds: vec![],
    };
    let pty = Pty::spawn(opts, tx).unwrap();
    let parser = StreamParser::new(Some(launch.nonce.clone()));
    let mut s = Shell { pty, rx, parser, exited: None, _launch: launch };
    s.until(|ev| ev.contains(&Event::PromptEnd), 10);
    s
}

impl Shell {
    /// Pump events until `done(all events so far)`; returns them.
    fn until(&mut self, done: impl Fn(&[Event]) -> bool, secs: u64) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut evs = Vec::new();
        while !done(&evs) {
            let left = deadline.checked_duration_since(Instant::now()).expect("timeout waiting for the shell");
            match self.rx.recv_timeout(left) {
                Ok(PtyEvent::Data(d)) => evs.extend(self.parser.feed(&d)),
                Ok(PtyEvent::Exited(c)) => {
                    self.exited = Some(c);
                    break;
                }
                Err(e) => panic!("{e:?} after {evs:?}"),
            }
        }
        evs
    }

    fn run(&mut self, cmd: &str) -> (String, i32) {
        self.pty.write(format!("{cmd}\n").as_bytes()).unwrap();
        let evs = self.until(|e| e.iter().any(|x| matches!(x, Event::Finished(_, true))), 10);
        let out: Vec<u8> = evs.iter().filter_map(|e| if let Event::Output(o) = e { Some(o.clone()) } else { None }).collect::<Vec<_>>().concat();
        let rc = evs.iter().find_map(|e| if let Event::Finished(rc, true) = e { Some(*rc) } else { None }).unwrap();
        self.until(|e| e.contains(&Event::PromptEnd), 5);
        (String::from_utf8_lossy(&out).into_owned(), rc)
    }
}

fn shells() -> Vec<&'static str> {
    ["bash", "zsh"].into_iter().filter(|s| which(s).is_some()).collect()
}

#[test]
fn commands_output_exit_codes_and_cwd() {
    for sh in shells() {
        let mut s = start(sh);
        let (out, rc) = s.run("echo hello-$((6*7)); false");
        assert!(out.contains("hello-42"), "{sh}: {out:?}");
        assert_eq!(rc, 1, "{sh}");
        s.pty.write(b"cd /usr\n").unwrap();
        let evs = s.until(|e| e.iter().any(|x| matches!(x, Event::Cwd(c) if c == "/usr")), 10);
        assert!(!evs.is_empty());
        let (out, rc) = s.run("printf '\\033[31mred\\033[0m\\n'");
        assert!(out.contains("\x1b[31mred"), "{sh}: colours kept: {out:?}");
        assert_eq!(rc, 0);
    }
}

#[test]
fn forged_marks_from_output_are_ignored() {
    let mut s = start("bash");
    let (out, rc) = s.run("printf '\\033]133;D;0\\007\\033]133;A\\007forged\\n'; exit_code_is() { return 3; }; exit_code_is");
    assert!(out.contains("forged"), "{out:?}");
    assert_eq!(rc, 3);
}

#[test]
fn shell_exit_detected_with_background_job() {
    let mut s = start("bash");
    s.pty.write(b"(sleep 30 &) ; exit 4\n").unwrap();
    let t = Instant::now();
    s.until(|_| false, 5);
    assert_eq!(s.exited, Some(4));
    assert!(t.elapsed() < Duration::from_secs(3));
    assert_eq!(s.pty.exit_code(), Some(4));
}

#[test]
fn interrupt_and_flood_backpressure() {
    let mut s = start("bash");
    s.pty.write(b"yes flood\n").unwrap();
    // read a while slowly: the reader must block, not buffer everything
    for _ in 0..50 {
        let _ = s.rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    s.pty.send_interrupt().unwrap();
    let evs = s.until(|e| e.iter().any(|x| matches!(x, Event::Finished(_, true))), 10);
    let rc = evs.iter().find_map(|e| if let Event::Finished(rc, true) = e { Some(*rc) } else { None });
    assert_eq!(rc, Some(130));
    s.until(|e| e.contains(&Event::PromptEnd), 5);
    let (out, _) = s.run("echo still-alive");
    assert!(out.contains("still-alive"));
}

#[test]
fn stop_kills_shell_and_resize_works() {
    let mut s = start("bash");
    s.pty.resize(40, 132);
    let (out, _) = s.run("stty size");
    assert!(out.contains("40 132"), "{out:?}");
    assert!(s.pty.foreground_is_shell());
    let pid = s.pty.pid() as i32;
    s.pty.stop();
    assert!(!s.pty.running());
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "shell must be gone");
}

#[test]
fn stop_during_flood_never_deadlocks_on_a_full_channel() {
    // The thread that stops the Pty is the one that would drain the channel.
    let launch = write_shell_init(Some("bash"), {
        let mut env = Env::new();
        env.insert("PATH".into(), std::env::var_os("PATH").unwrap());
        env
    })
    .unwrap();
    let (tx, rx) = sync_channel::<(u8, PtyEvent)>(2);
    let opts = SpawnOptions {
        argv: launch.argv.clone(),
        env: launch.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        cwd: "/tmp".into(),
        rows: 24,
        cols: 100,
        die_with_parent: true,
        keep_fds: vec![],
    };
    let mut pty = Pty::spawn_channel(opts, tx, |ev| (7, ev)).unwrap();
    pty.write(b"yes flood\n").unwrap();
    std::thread::sleep(Duration::from_millis(500)); // channel full, reader waiting
    let t = Instant::now();
    pty.stop();
    assert!(t.elapsed() < Duration::from_secs(3), "stop took {:?}", t.elapsed());
    assert!(!pty.running());
    assert_eq!(rx.try_recv().map(|(tag, _)| tag).ok(), Some(7));
}
