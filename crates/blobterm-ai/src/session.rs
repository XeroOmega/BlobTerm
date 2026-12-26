//! One AI session: a sandboxed bash confined to one approved work dir, its own
//! feed, and the blobs it produced (the only blobs that AI can read back).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant, SystemTime};

use blobterm_core::ansi::strip_ansi;
use blobterm_core::feed::Feed;
use blobterm_core::osc::{Event, StreamParser};
use blobterm_core::paste_guard::PasteGuard;
use blobterm_core::shell_init::{Env, ShellLaunch, write_shell_init};
use blobterm_pty::{Pty, PtyEvent, SpawnOptions};
use blobterm_sandbox::plan::Plan;
use blobterm_sandbox::{launch, scan, spec, validate_workdir};
use serde_json::{Value, json};

use crate::watch::Watcher;
use crate::{Notice, Shared, Wake};

pub const MAX_CAPTURE: usize = 2 * 1024 * 1024;
pub const MAX_REPLY_CHARS: usize = 30_000;
pub const MAX_TIMEOUT: i64 = 1800;
pub const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SESSION_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_BLOBS: usize = 500;
/// Shell exits within [`RESTART_WINDOW`] before giving up.
pub const MAX_RESTARTS: usize = 3;
/// Protected entries replaced on the host within the window before giving up (own budget, review 6 L-2).
pub const MAX_IDENTITY_RESTARTS: usize = 6;
pub const RESTART_WINDOW: Duration = Duration::from_secs(20);
pub const SCAN_INTERVAL: Duration = Duration::from_secs(15);
pub const ENDED_BY_USER: &str = "ended by the user";

pub type Reply = SyncSender<Value>;

#[derive(Debug)]
pub struct AiBlob {
    pub id: String,
    pub command: String,
    pub display: String,
    pub by: String,
    pub started: SystemTime,
    started_mono: Instant,
    pub finished: Option<Instant>,
    pub exit_code: Option<i32>,
    pub output: Vec<u8>,
    pub output_dropped: usize,
    pub note: String,
}

impl AiBlob {
    pub fn running(&self) -> bool {
        self.finished.is_none()
    }

    fn capture(&mut self, chunk: &[u8]) {
        let room = MAX_CAPTURE.saturating_sub(self.output.len());
        let take = room.min(chunk.len());
        self.output.extend_from_slice(&chunk[..take]);
        self.output_dropped += chunk.len() - take;
    }

    pub fn text(&self) -> String {
        strip_ansi(&self.output)
    }

    fn summary(&self) -> Value {
        let first: String = self.display.lines().next().unwrap_or("").chars().take(200).collect();
        let started = self.started.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        json!({"blob_id": self.id, "command": first, "exit_code": self.exit_code, "running": self.running(),
               "started_unix": started})
    }
}

struct Waiter {
    reply: Reply,
    deadline: Instant,
    timeout: i64,
}

fn clip(text: &str) -> (String, bool) {
    let n = text.chars().count();
    if n <= MAX_REPLY_CHARS {
        return (text.to_string(), false);
    }
    let head = MAX_REPLY_CHARS / 3;
    let tail = MAX_REPLY_CHARS - head;
    let h: String = text.chars().take(head).collect();
    let t: String = text.chars().skip(n - tail).collect();
    (format!("{h}\n\n[... {} characters omitted ...]\n\n{t}", n - MAX_REPLY_CHARS), true)
}

fn send(reply: &Reply, v: Value) {
    let _ = reply.try_send(v);
}

pub struct Session {
    pub sid: String,
    pub label: String,
    pub client: String,
    pub workdir: PathBuf,
    pub cwd: String,
    pub network: bool,
    pub allow_host_network: bool,
    pub feed: Feed,
    pub blobs: VecDeque<AiBlob>,
    pub failed: String,
    pub last_error: String,
    pub ended_by_user: bool,
    pub closed: bool,
    pub ready: bool,
    /// The current shell has shown a prompt at least once (a start failure exits before that).
    prompted: bool,
    next_blob: u64,
    current: Option<String>,
    waiters: HashMap<String, Vec<Waiter>>,
    queued: Vec<(String, Reply, i64)>,
    exit_restarts: Vec<Instant>,
    identity_restarts: Vec<Instant>,
    markers_seen: BTreeSet<String>,
    scan_incomplete_warned: bool,
    /// Every path guarded in any start of this session: guarded on every restart too.
    guarded: BTreeSet<String>,
    identity: BTreeMap<String, (u64, u64)>,
    plan: Option<Plan>,
    pty: Option<Pty>,
    /// Bumped on every shell start: events from an old shell are ignored.
    generation: u64,
    parser: StreamParser,
    guard: PasteGuard,
    pending_script: Option<PathBuf>,
    launch: Option<ShellLaunch>,
    restart_at: Option<Instant>,
    next_scan: Instant,
    watcher: Option<Watcher>,
    released: bool,
}

impl Session {
    pub fn new(sid: &str, label: &str, client: &str, workdir: &Path, sh: &mut Shared) -> Session {
        let w = workdir.to_string_lossy().into_owned();
        // Existing markers (and unreadable folders) are yours: mounted read-only, never blamed on the AI.
        let first = scan::scan_markers(workdir);
        let mut seen: BTreeSet<String> = first.found.union(&first.unreadable).cloned().collect();
        seen.extend(scan::PROTECTED_NAMES.iter().map(|(n, _)| n.to_string()));
        let staging_base = std::env::temp_dir();
        let mut s = Session {
            sid: sid.into(),
            label: label.into(),
            client: client.into(),
            workdir: workdir.into(),
            cwd: w.clone(),
            network: false,
            allow_host_network: false,
            feed: Feed::new(Some(label.into()), &w),
            blobs: VecDeque::new(),
            failed: String::new(),
            last_error: String::new(),
            ended_by_user: false,
            closed: false,
            ready: false,
            prompted: false,
            next_blob: 1,
            current: None,
            waiters: HashMap::new(),
            queued: Vec::new(),
            exit_restarts: Vec::new(),
            identity_restarts: Vec::new(),
            markers_seen: seen,
            scan_incomplete_warned: false,
            guarded: BTreeSet::new(),
            identity: BTreeMap::new(),
            plan: None,
            pty: None,
            generation: 0,
            parser: StreamParser::new(None),
            guard: PasteGuard::with_base("/bin/bash", staging_base),
            pending_script: None,
            launch: None,
            restart_at: None,
            next_scan: Instant::now() + SCAN_INTERVAL,
            watcher: None,
            released: false,
        };
        let (tx, sid2) = (sh.wake_tx.clone(), s.sid.clone());
        s.watcher = Watcher::new(workdir, move || {
            let _ = tx.try_send(Wake::Fs { sid: sid2.clone() });
        })
        .ok();
        s.start_shell(sh);
        s
    }

    // -- shell ---------------------------------------------------------------------
    fn start_shell(&mut self, sh: &mut Shared) {
        self.ready = false;
        self.prompted = false;
        // Re-check on every (re)start: the work dir may have been swapped since approval.
        match validate_workdir(&self.workdir.to_string_lossy(), &sh.home, &sh.protected) {
            Ok(p) if p == self.workdir => {}
            Ok(_) => return self.fail(&format!("work directory no longer allowed: {} changed", self.workdir.display()), sh),
            Err(e) => return self.fail(&format!("work directory no longer allowed: {e}"), sh),
        }
        if let Err(e) = sh.placeholders.acquire(&self.workdir, &self.sid) {
            return self.fail(&format!("could not protect .git / OpenCode config in the work dir: {e}"), sh);
        }
        let staging = match self.guard.staging_dir() {
            Ok(d) => d,
            Err(e) => return self.fail(&format!("could not create a staging dir: {e}"), sh),
        };
        let base: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let env: Env = spec::minimal_env(&base, &self.workdir, &sh.home).into_iter().collect();
        let shell = match write_shell_init(Some("bash"), env) {
            Ok(s) => s,
            Err(e) => return self.fail(&format!("could not start the shell: {e}"), sh),
        };
        let opts = launch::Options {
            network: self.network,
            allow_host_network: self.allow_host_network,
            extra_ro: vec![staging],
            hostname: "blobterm-ai".into(),
            keep: self.guarded.clone(),
        };
        let prepared = match launch::prepare(&self.workdir, &sh.home, &shell.init_dir, &shell.argv, &opts) {
            Ok(p) => p,
            Err(e) => return self.fail(&e, sh),
        };
        self.identity = scan::protected_identity(&self.workdir);
        self.guarded.extend(prepared.plan.read_only().map(|g| g.rel.clone()));
        sh.placeholders.add(&self.workdir, prepared.placeholders);
        self.plan = Some(prepared.plan);
        self.generation += 1;
        let (tx, sid, generation) = (sh.wake_tx.clone(), self.sid.clone(), self.generation);
        let spawned = Pty::spawn_channel(
            SpawnOptions {
                argv: prepared.argv,
                env: shell.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                cwd: self.workdir.clone(),
                rows: 40,
                cols: 160,
                die_with_parent: true,
                keep_fds: Vec::new(),
            },
            tx,
            move |ev: PtyEvent| Wake::Pty { sid: sid.clone(), generation, ev },
        );
        match spawned {
            Ok(p) => {
                self.parser.reset(Some(shell.nonce.clone()));
                self.pty = Some(p);
                self.launch = Some(shell);
            }
            Err(e) => self.fail(&format!("the sandboxed shell could not start: {e}"), sh),
        }
    }

    fn stop_shell(&mut self) {
        self.generation += 1;
        self.pty = None; // Drop stops it
        self.launch = None;
        self.ready = false;
    }

    fn fail(&mut self, msg: &str, sh: &mut Shared) {
        self.failed = msg.into();
        self.last_error = msg.into();
        self.abort_current(msg);
        self.stop_shell();
        self.feed.note(&format!("[{msg}]"), "31");
        sh.notices.push(Notice::Changed(self.sid.clone()));
    }

    pub fn busy(&self) -> bool {
        self.current.is_some()
    }

    pub fn running_since(&self) -> Option<Instant> {
        self.current.as_ref().and_then(|id| self.find(id).ok()).map(|b| b.started_mono)
    }

    pub fn alive(&self) -> bool {
        !self.closed && self.failed.is_empty()
    }

    // -- events --------------------------------------------------------------------
    pub fn on_pty(&mut self, generation: u64, ev: PtyEvent, sh: &mut Shared) {
        if generation != self.generation {
            return; // from a shell that was stopped
        }
        match ev {
            PtyEvent::Data(d) => {
                for e in self.parser.feed(&d) {
                    self.on_event(e, sh);
                }
            }
            PtyEvent::Exited(code) => self.on_shell_exit(code, sh),
        }
    }

    fn on_event(&mut self, e: Event, sh: &mut Shared) {
        match &e {
            Event::PromptEnd => return self.on_ready(sh),
            Event::Output(d) | Event::AltData(d) => {
                if let Some(id) = self.current.clone() {
                    if let Ok(b) = self.find_mut(&id) {
                        b.capture(d);
                    }
                }
                if let Event::AltData(d) = &e {
                    // AIs can't drive full-screen apps; keep the bytes in the feed
                    self.feed.on_event(&Event::Output(d.clone()));
                    return;
                }
            }
            Event::Cwd(c) => self.cwd = c.clone(),
            Event::Finished(rc, ran) => {
                self.feed.on_event(&e);
                return self.on_finished(*rc, *ran, sh);
            }
            _ => {}
        }
        self.feed.on_event(&e);
    }

    fn on_ready(&mut self, sh: &mut Shared) {
        if !self.ready {
            self.launch = None; // rc files read: remove the init dir
        }
        if self.current.is_some() {
            self.on_finished(130, false, sh); // a prompt without a D mark (e.g. Ctrl+C)
        }
        self.ready = true;
        self.prompted = true;
        if self.current.is_none() && !self.queued.is_empty() {
            let (id, reply, timeout) = self.queued.remove(0);
            self.launch_blob(&id, reply, timeout, sh);
        }
        sh.notices.push(Notice::Changed(self.sid.clone()));
    }

    fn on_finished(&mut self, rc: i32, _ran: bool, sh: &mut Shared) {
        let Some(id) = self.current.take() else { return };
        // Its prompt mark is still on the way: a command sent before it arrives would be
        // taken as interrupted by that prompt. Queue new ones until then.
        self.ready = false;
        if let Ok(b) = self.find_mut(&id) {
            b.exit_code = Some(rc);
            b.finished = Some(Instant::now());
        }
        if let Some(p) = self.pending_script.take() {
            self.guard.cleanup_script(&p);
        }
        self.check_markers(sh);
        self.fire(&id);
        sh.notices.push(Notice::Changed(self.sid.clone()));
    }

    fn fire(&mut self, id: &str) {
        let waiters = self.waiters.remove(id).unwrap_or_default();
        if waiters.is_empty() {
            return;
        }
        let Ok(b) = self.find(id) else { return };
        let res = self.result(b);
        for w in waiters {
            send(&w.reply, res.clone());
        }
    }

    fn on_shell_exit(&mut self, code: i32, sh: &mut Shared) {
        if self.closed || !self.failed.is_empty() {
            return;
        }
        // The helper refused to start (a guard or the firewall couldn't be set up):
        // retrying can't help and must never fall back to a weaker sandbox.
        if code == blobterm_sandbox::EXIT_GUARD_FAILED {
            return self.fail("the sandbox could not lock the protected files (see the message above); the session was stopped", sh);
        }
        if code == blobterm_sandbox::EXIT_FIREWALL_FAILED {
            return self.fail("the sandbox firewall could not be set up, so the network stays off; the session was stopped", sh);
        }
        if !self.prompted {
            let hint = blobterm_sandbox::launch::start_failure_hint().map(|h| format!(" – {h}")).unwrap_or_default();
            return self.fail(&format!("the sandboxed shell exited while starting (status {code}){hint}"), sh);
        }
        let now = Instant::now();
        self.exit_restarts.retain(|t| now - *t < RESTART_WINDOW);
        self.exit_restarts.push(now);
        if self.exit_restarts.len() > MAX_RESTARTS {
            return self.fail(&format!("the sandboxed shell keeps exiting (status {code}); stopped restarting it"), sh);
        }
        self.abort_current(&format!("the sandboxed shell exited (status {code}); it was restarted"));
        self.stop_shell();
        self.restart_at = Some(now + Duration::from_millis(500 * self.exit_restarts.len() as u64));
        sh.notices.push(Notice::Changed(self.sid.clone()));
    }

    /// Timers: waiter timeouts, delayed restarts, the periodic marker scan.
    pub fn tick(&mut self, now: Instant, sh: &mut Shared) {
        let mut expired = Vec::new();
        for (id, ws) in self.waiters.iter_mut() {
            let mut i = 0;
            while i < ws.len() {
                if ws[i].deadline <= now {
                    expired.push((id.clone(), ws.remove(i)));
                } else {
                    i += 1;
                }
            }
        }
        self.waiters.retain(|_, ws| !ws.is_empty());
        for (id, w) in expired {
            if let Ok(b) = self.find(&id) {
                let mut res = self.result(b);
                res["note"] = format!(
                    "still running after {}s – call wait with blob_id '{id}' to keep waiting, or interrupt to stop it",
                    w.timeout
                )
                .into();
                send(&w.reply, res);
            }
        }
        if self.restart_at.is_some_and(|t| t <= now) {
            self.restart_at = None;
            if self.alive() {
                self.start_shell(sh);
            }
        }
        if now >= self.next_scan {
            self.next_scan = now + SCAN_INTERVAL;
            if self.alive() {
                self.check_markers(sh);
            }
        }
    }

    /// Warn about git repos / OpenCode config / hook files the AI created; after every
    /// command, every 15 s and on close. Ones existing at (re)start are mounted read-only.
    pub fn check_markers(&mut self, sh: &mut Shared) {
        self.check_identity(sh);
        let r = scan::scan_markers(&self.workdir);
        let mut complete = r.complete;
        let hidden: Vec<String> = r.unreadable.difference(&self.markers_seen).cloned().collect();
        if !hidden.is_empty() {
            self.markers_seen.extend(hidden.iter().cloned());
            let list: String = hidden.join(", ").chars().take(200).collect();
            sh.notices.push(Notice::Warning(self.sid.clone(), format!(
                "⚠ {} made folders BlobTerm can't look into: {list} – they may hide a git repo or config. Check them before using git there.",
                self.label
            )));
            complete = true;
        }
        let new: Vec<String> = r.found.difference(&self.markers_seen).cloned().collect();
        if !new.is_empty() {
            self.markers_seen.extend(new.iter().cloned());
            let list: String = new.join(", ").chars().take(240).collect();
            sh.notices.push(Notice::Warning(self.sid.clone(), format!(
                "⚠ {} created {list} in {}. git, OpenCode or hook tools run settings from these OUTSIDE the sandbox – check them before using git or OpenCode there.",
                self.label,
                self.workdir.display()
            )));
        }
        if !complete && !self.scan_incomplete_warned {
            self.scan_incomplete_warned = true;
            sh.notices.push(Notice::Warning(self.sid.clone(), format!(
                "⚠ {} is too big/deep for BlobTerm to check completely for git repos or config the AI creates. Everything protected so far stays protected.",
                self.workdir.display()
            )));
        }
    }

    /// A protected entry (root or nested) was replaced on the host: its read-only mount no
    /// longer covers the name, so stop the sandbox at once and start a fresh, re-locked one.
    pub fn check_identity(&mut self, sh: &mut Shared) {
        if !self.alive() || self.pty.is_none() || self.identity.is_empty() {
            return;
        }
        let now_id = scan::protected_identity(&self.workdir);
        let mut replaced: Vec<String> = now_id
            .iter()
            .filter(|(n, id)| self.identity.get(*n).is_some_and(|old| *old != (0, 0) && old != *id))
            .map(|(n, _)| n.clone())
            .collect();
        if let Some(plan) = &self.plan {
            for rel in plan.replaced() {
                if !replaced.contains(&rel) {
                    replaced.push(rel); // nested (review 6, M-2)
                }
            }
        }
        if replaced.is_empty() {
            self.identity = now_id; // only newly created entries: the marker scan reports those
            return;
        }
        let t = Instant::now();
        self.identity_restarts.retain(|x| t - *x < RESTART_WINDOW);
        self.identity_restarts.push(t);
        let list = replaced.join(", ");
        if self.identity_restarts.len() > MAX_IDENTITY_RESTARTS {
            return self.fail(&format!("protected files in {} keep being replaced ({list}); stopped", self.workdir.display()), sh);
        }
        sh.notices.push(Notice::Warning(self.sid.clone(), format!(
            "⚠ {list} in {} was replaced or deleted on your side – {}'s sandbox was restarted to lock it again. An AI racing in the background could have written to the new file in that instant: re-check its contents before git / OpenCode use it.",
            self.workdir.display(),
            self.label
        )));
        self.abort_current("a protected file changed on the host; the sandbox was restarted");
        self.stop_shell();
        self.start_shell(sh);
    }

    fn abort_current(&mut self, note: &str) {
        if self.current.is_some() || self.feed.running() {
            self.feed.abandon(&format!("[{note}]"));
        }
        if let Some(id) = self.current.take() {
            if let Ok(b) = self.find_mut(&id) {
                b.finished = Some(Instant::now());
                b.note = note.into();
            }
            self.fire(&id);
        }
        for (id, reply, _) in std::mem::take(&mut self.queued) {
            if let Ok(b) = self.find_mut(&id) {
                b.finished = Some(Instant::now());
                b.note = note.into();
            }
            if let Ok(b) = self.find(&id) {
                send(&reply, self.result(b));
            }
        }
        if let Some(p) = self.pending_script.take() {
            self.guard.cleanup_script(&p);
        }
    }

    // -- operations ------------------------------------------------------------------
    pub fn find(&self, id: &str) -> Result<&AiBlob, String> {
        self.blobs.iter().find(|b| b.id == id).ok_or_else(|| format!("no blob '{id}' in this session"))
    }

    fn find_mut(&mut self, id: &str) -> Result<&mut AiBlob, String> {
        self.blobs.iter_mut().find(|b| b.id == id).ok_or_else(|| format!("no blob '{id}' in this session"))
    }

    pub fn result(&self, b: &AiBlob) -> Value {
        let (text, clipped) = clip(&b.text());
        let end = b.finished.unwrap_or_else(Instant::now);
        let dur = ((end - b.started_mono).as_secs_f64() * 100.0).round() / 100.0;
        let mut out = json!({"blob_id": b.id, "command": b.display, "exit_code": b.exit_code, "running": b.running(),
                             "cwd": self.cwd, "duration_s": dur, "output": text,
                             "output_truncated": clipped || b.output_dropped > 0});
        if !b.note.is_empty() {
            out["note"] = b.note.clone().into();
        }
        out
    }

    fn check_usable(&self) -> Result<(), String> {
        if self.closed {
            return Err(if self.ended_by_user { format!("session {ENDED_BY_USER}") } else { "session closed".into() });
        }
        if !self.failed.is_empty() {
            return Err(format!("this BlobTerm session is broken: {}", self.failed));
        }
        Ok(())
    }

    pub fn run(&mut self, command: &str, reply: Reply, timeout: i64, display: Option<String>, sh: &mut Shared) -> Result<(), String> {
        self.check_usable()?;
        let command = command.replace("\r\n", "\n");
        let command = command.trim_matches('\n');
        if command.trim().is_empty() {
            return Err("empty command".into());
        }
        if let Some(cur) = self.current.clone().or_else(|| self.queued.first().map(|q| q.0.clone())) {
            return Err(format!("blob {cur} is still running – use wait or interrupt first"));
        }
        let id = format!("{}-{}", self.sid, self.next_blob);
        self.next_blob += 1;
        let display = display.unwrap_or_else(|| command.to_string());
        if let Some(h) = sh.history.as_mut() {
            // Always recorded (even with a leading space or huge): this is the audit trail.
            let w = self.workdir.to_string_lossy();
            h.add_entry(&display, &self.cwd, &self.label, &[("client", &self.client), ("session", &self.sid), ("workdir", &w)], true);
        }
        self.blobs.push_back(AiBlob {
            id: id.clone(),
            command: command.into(),
            display,
            by: self.label.clone(),
            started: SystemTime::now(),
            started_mono: Instant::now(),
            finished: None,
            exit_code: None,
            output: Vec::new(),
            output_dropped: 0,
            note: String::new(),
        });
        while self.blobs.len() > MAX_BLOBS {
            self.blobs.pop_front();
        }
        self.trim_captures();
        let timeout = timeout.clamp(1, MAX_TIMEOUT);
        if !self.ready {
            self.queued.push((id, reply, timeout));
            return Ok(());
        }
        self.launch_blob(&id, reply, timeout, sh);
        Ok(())
    }

    fn trim_captures(&mut self) {
        let mut total: usize = self.blobs.iter().map(|b| b.output.len()).sum();
        let n = self.blobs.len();
        for b in self.blobs.iter_mut().take(n.saturating_sub(1)) {
            if total <= MAX_SESSION_BYTES {
                break;
            }
            if !b.output.is_empty() && !b.running() {
                total -= b.output.len();
                b.output_dropped += b.output.len();
                b.output = Vec::new();
                if b.note.is_empty() {
                    b.note = "output discarded to save memory".into();
                }
            }
        }
    }

    fn launch_blob(&mut self, id: &str, reply: Reply, timeout: i64, sh: &mut Shared) {
        let Ok(b) = self.find(id) else { return };
        let (command, display) = (b.command.clone(), b.display.clone());
        self.feed.record_input(&display);
        let prepared = match self.guard.prepare(&command) {
            Ok(p) => p,
            Err(e) => {
                self.current = Some(id.into());
                self.waiters.entry(id.into()).or_default().push(Waiter { reply, deadline: Instant::now(), timeout });
                self.abort_current(&format!("could not stage the command: {e}"));
                return;
            }
        };
        self.pending_script = prepared.script.clone();
        self.current = Some(id.into());
        self.waiters.entry(id.into()).or_default().push(Waiter {
            reply,
            deadline: Instant::now() + Duration::from_secs(timeout as u64),
            timeout,
        });
        let written = self.pty.as_ref().map(|p| p.write(&prepared.pty_bytes));
        match written {
            Some(Ok(())) => {}
            Some(Err(e)) => self.abort_current(&format!("could not send the command: {e}")),
            None => self.abort_current("the sandboxed shell is not running"),
        }
        sh.notices.push(Notice::Activity(self.sid.clone()));
        sh.notices.push(Notice::Changed(self.sid.clone()));
    }

    pub fn wait(&mut self, id: &str, reply: Reply, timeout: i64) -> Result<(), String> {
        let b = self.find(id)?;
        if !b.running() {
            send(&reply, self.result(b));
            return Ok(());
        }
        let timeout = timeout.clamp(1, MAX_TIMEOUT);
        self.waiters.entry(id.into()).or_default().push(Waiter {
            reply,
            deadline: Instant::now() + Duration::from_secs(timeout as u64),
            timeout,
        });
        Ok(())
    }

    pub fn read_blob(&self, id: &str, offset: i64) -> Result<Value, String> {
        let b = self.find(id)?;
        let text = b.text();
        let total = text.chars().count();
        let offset = offset.max(0) as usize;
        let chunk: String = text.chars().skip(offset).take(MAX_REPLY_CHARS).collect();
        let end = offset + chunk.chars().count();
        let mut res = self.result(b);
        res["output"] = chunk.into();
        res["offset"] = offset.into();
        res["total_chars"] = total.into();
        res["next_offset"] = if end < total { end.into() } else { Value::Null };
        Ok(res)
    }

    pub fn list_blobs(&self, last: i64) -> Value {
        let last = last.clamp(1, 100) as usize;
        let skip = self.blobs.len().saturating_sub(last);
        json!({"blobs": self.blobs.iter().skip(skip).map(AiBlob::summary).collect::<Vec<_>>(), "total": self.blobs.len()})
    }

    /// Relative path inside the work dir (lexical: no `..` escapes, no NUL).
    pub fn relative_path(&self, path: &str) -> Result<String, String> {
        if path.is_empty() || path.contains('\0') {
            return Err("invalid path".into());
        }
        // shown in the user's feed: no control or bidi characters that could fake text there
        let hidden = |c: char| c.is_control() || matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        if path.chars().any(hidden) {
            return Err("the path contains control or bidi characters; use a plain file name".into());
        }
        let p = Path::new(path);
        let full = if p.is_absolute() { p.to_path_buf() } else { self.workdir.join(p) };
        let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
        for c in full.components() {
            match c {
                Component::RootDir | Component::Prefix(_) => parts.clear(),
                Component::CurDir => {}
                Component::ParentDir => {
                    parts.pop();
                }
                Component::Normal(n) => parts.push(n),
            }
        }
        let norm: PathBuf = std::iter::once(std::ffi::OsStr::new("/")).chain(parts).collect();
        let rel = norm.strip_prefix(&self.workdir).map_err(|_| format!("'{path}' is outside the work directory {}", self.workdir.display()))?;
        if rel.as_os_str().is_empty() {
            return Err("path must name a file".into());
        }
        Ok(rel.to_string_lossy().into_owned())
    }

    pub fn write_file(&mut self, path: &str, content: &str, reply: Reply, sh: &mut Shared) -> Result<(), String> {
        let rel = self.relative_path(path)?;
        let data = content.as_bytes();
        if data.len() > MAX_FILE_BYTES {
            return Err(format!("file too large ({} bytes, max {MAX_FILE_BYTES})", data.len()));
        }
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(data);
        let mut wrapped = String::with_capacity(b64.len() + b64.len() / 76 + 2);
        for chunk in b64.as_bytes().chunks(76) {
            wrapped.push_str(std::str::from_utf8(chunk).unwrap_or(""));
            wrapped.push('\n');
        }
        let target = self.workdir.join(&rel);
        let q = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"));
        let parent = target.parent().unwrap_or(&self.workdir);
        let cmd = format!(
            "mkdir -p -- {} && base64 -d > {} <<'__BLOBTERM_EOF__'\n{wrapped}__BLOBTERM_EOF__",
            q(parent),
            q(&target)
        );
        self.run(&cmd, reply, 60, Some(format!("✎ write {rel}  ({} bytes)", data.len())), sh)
    }

    pub fn interrupt(&self) -> Value {
        if let Some(p) = &self.pty {
            let _ = p.send_interrupt();
        }
        json!({"interrupted": self.current})
    }

    pub fn set_network(&mut self, on: bool, allow_host_network: bool, sh: &mut Shared) {
        if on == self.network || self.closed {
            return;
        }
        self.network = on;
        self.allow_host_network = on && allow_host_network;
        self.failed.clear();
        self.exit_restarts.clear();
        self.identity_restarts.clear();
        self.abort_current(&format!("network turned {} by the user; the shell was restarted", if on { "ON" } else { "OFF" }));
        self.stop_shell();
        self.start_shell(sh);
        sh.notices.push(Notice::Changed(self.sid.clone()));
    }

    pub fn status(&self) -> Value {
        let mut v = json!({"session": self.sid, "agent": self.label, "workdir": self.workdir, "cwd": self.cwd,
                           "network": self.network, "busy": self.busy(), "ready": self.ready,
                           "running_blob": self.current, "blobs": self.blobs.len(),
                           "rules": "Commands run in a sandbox: only the work directory is visible and writable in your home; system dirs are read-only; network only if the user enabled it."});
        if !self.failed.is_empty() {
            v["error"] = format!("session broken: {}", self.failed).into();
        }
        v
    }

    /// Write raw bytes to the shell (tests; Ctrl+C from the GUI uses [`Session::interrupt`]).
    pub fn pty_write(&self, data: &[u8]) {
        if let Some(p) = &self.pty {
            let _ = p.write(data);
        }
    }

    /// Stop the shell. `release` must follow (after all sessions stopped, see `close_all`).
    pub fn close(&mut self, by_user: bool, sh: &mut Shared) {
        if self.closed {
            return;
        }
        self.ended_by_user = by_user;
        self.abort_current(if by_user { "session ended by the user" } else { "BlobTerm is closing" });
        self.closed = true;
        self.stop_shell();
        self.watcher = None;
        self.check_markers(sh); // last look for markers the AI created
    }

    /// Give up this session's claim on the work dir's placeholders (its shell has stopped).
    pub fn release(&mut self, sh: &mut Shared) {
        if !self.released {
            self.released = true;
            sh.placeholders.release(&self.workdir, &self.sid);
        }
        self.guard.cleanup_all();
    }
}
