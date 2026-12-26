//! Your terminal: the integrated shell, its feed and the full-screen view
//! (port of the shell lifecycle in v1's main_window.py). No GUI types here.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use blobterm_core::feed::Feed;
use blobterm_core::history::HistoryStore;
use blobterm_core::osc::{Event, StreamParser};
use blobterm_core::paste_guard::PasteGuard;
use blobterm_core::shell_init::{ShellLaunch, clean_bundle_env, current_env, resolve_shell, write_shell_init};
use blobterm_pty::{Pty, PtyEvent, SpawnOptions};

use crate::raw::RawTerm;

/// No prompt marks this long after start: a prompt theme / rc file broke the hooks.
pub const INTEGRATION_TIMEOUT: Duration = Duration::from_secs(8);
/// Canonical tty mode silently drops everything past this per line.
pub const MAX_TTY_LINE: usize = 4095;
const CLEAR_COMMANDS: [&str; 5] = ["clear", "reset", "tput clear", "tput reset", "cls"];

pub const NO_INTEGRATION: &str = "⚠ Shell integration not detected (no prompt marks). Something in your shell \
config (prompt theme, PROMPT_COMMAND, exec) overrides BlobTerm's hooks. Commands still run, but output isn't \
split into blobs and exit codes aren't shown.";

#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    Flash(String, u64),
    Banner(String),
    HideBanner,
    /// The full-screen view turned on / off.
    Alt(bool),
    Cwd(String),
    /// Put this text back into the input box (it could not be sent).
    Restore(String),
}

pub struct UserShell<T: Send + 'static> {
    pub feed: Feed,
    pub raw: RawTerm,
    pub cwd: String,
    pub alt: bool,
    pub busy: bool,
    pub ready: bool,
    pub integration: bool,
    pub history: HistoryStore,
    pub notes: Vec<Note>,
    shell: Option<String>,
    pty: Option<Pty>,
    parser: StreamParser,
    guard: PasteGuard,
    launch: Option<ShellLaunch>,
    queued: VecDeque<String>,
    pending_script: Option<PathBuf>,
    /// Between a command's D mark and its prompt (a command sent then would be
    /// finished as "interrupted" by that prompt): queue instead.
    awaiting_prompt: bool,
    started_at: Option<Instant>,
    generation: u64,
    rows: u16,
    cols: u16,
    tx: SyncSender<T>,
    wrap: fn(u64, PtyEvent) -> T,
}

impl<T: Send + 'static> UserShell<T> {
    pub fn new(shell: Option<String>, cwd: &str, history: HistoryStore, tx: SyncSender<T>, wrap: fn(u64, PtyEvent) -> T) -> Self {
        let (path, _) = resolve_shell(shell.as_deref());
        UserShell {
            feed: Feed::new(None, cwd),
            raw: RawTerm::new(24, 80),
            cwd: cwd.into(),
            alt: false,
            busy: false,
            ready: false,
            integration: true,
            history,
            notes: Vec::new(),
            shell,
            pty: None,
            parser: StreamParser::new(None),
            guard: PasteGuard::new(&path.to_string_lossy()),
            launch: None,
            queued: VecDeque::new(),
            pending_script: None,
            awaiting_prompt: false,
            started_at: None,
            generation: 0,
            rows: 24,
            cols: 100,
            tx,
            wrap,
        }
    }

    /// The integration timeout is pending.
    pub fn waiting_for_prompt(&self) -> bool {
        self.started_at.is_some()
    }

    pub fn running(&self) -> bool {
        self.pty.as_ref().is_some_and(|p| p.running())
    }

    pub fn shell_name(&self) -> String {
        let (path, _) = resolve_shell(self.shell.as_deref());
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "shell".into())
    }

    fn flash(&mut self, text: impl Into<String>, ms: u64) {
        self.notes.push(Note::Flash(text.into(), ms));
    }

    pub fn start(&mut self) {
        self.ready = false;
        self.awaiting_prompt = false;
        self.integration = true;
        let mut env = current_env();
        clean_bundle_env(&mut env);
        env.remove(std::ffi::OsStr::new("BLOBTERM_SANDBOX_INIT"));
        let launch = match write_shell_init(self.shell.as_deref(), env) {
            Ok(l) => l,
            Err(e) => {
                self.notes.push(Note::Banner(format!("⚠ Shell error: could not prepare the shell: {e}")));
                return;
            }
        };
        self.generation += 1;
        let (generation, wrap) = (self.generation, self.wrap);
        let cwd = PathBuf::from(&self.cwd);
        let opts = SpawnOptions {
            argv: launch.argv.clone(),
            env: launch.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            cwd: if cwd.is_dir() { cwd } else { blobterm_core::history::home_dir() },
            rows: self.rows,
            cols: self.cols,
            die_with_parent: true,
            keep_fds: Vec::new(),
        };
        match Pty::spawn_channel(opts, self.tx.clone(), move |ev| wrap(generation, ev)) {
            Ok(p) => {
                // Only marks carrying this session's secret are trusted.
                self.parser.reset(Some(launch.nonce.clone()));
                self.pty = Some(p);
                self.launch = Some(launch);
                self.started_at = Some(Instant::now());
                self.notes.push(Note::HideBanner);
                let name = self.shell_name();
                self.flash(format!("{name} started"), 4000);
            }
            Err(e) => self.notes.push(Note::Banner(format!("⚠ Shell error: {e}"))),
        }
    }

    fn stop(&mut self) {
        self.generation += 1;
        self.pty = None; // Drop stops it
        self.launch = None;
    }

    pub fn restart(&mut self) {
        self.feed.abandon("");
        self.busy = false;
        self.cleanup_script();
        self.leave_alt();
        self.stop();
        self.start();
    }

    fn leave_alt(&mut self) {
        if self.alt {
            self.alt = false;
            self.notes.push(Note::Alt(false));
        }
    }

    fn cleanup_script(&mut self) {
        if let Some(p) = self.pending_script.take() {
            self.guard.cleanup_script(&p);
        }
    }

    pub fn on_pty(&mut self, generation: u64, ev: PtyEvent) {
        if generation != self.generation {
            return; // from a shell that was stopped
        }
        match ev {
            PtyEvent::Data(d) => {
                for e in self.parser.feed(&d) {
                    self.on_event(e);
                }
            }
            PtyEvent::Exited(code) => self.on_exit(code),
        }
    }

    fn on_event(&mut self, e: Event) {
        match e {
            Event::PromptEnd => self.on_prompt_ready(),
            Event::Finished(rc, ran) => {
                self.feed.on_event(&Event::Finished(rc, ran));
                if self.busy {
                    self.busy = false;
                    self.cleanup_script();
                    self.awaiting_prompt = true;
                }
            }
            Event::Cwd(c) => {
                self.feed.set_cwd(&c);
                self.cwd = c.clone();
                self.notes.push(Note::Cwd(c));
            }
            Event::Alt(on) => {
                if on {
                    self.raw.reset();
                    self.alt = true;
                    self.notes.push(Note::Alt(true));
                } else {
                    self.leave_alt();
                }
            }
            Event::AltData(d) => {
                self.raw.feed(&d);
                let replies = self.raw.take_replies();
                if !replies.is_empty() {
                    self.write(&replies);
                }
            }
            Event::Clear => {
                // Only an explicit `clear` wipes the feed – not any program's output.
                if self.feed.current_command().is_some_and(|c| CLEAR_COMMANDS.contains(&c.trim())) {
                    self.feed.on_event(&Event::Clear);
                }
            }
            other => self.feed.on_event(&other),
        }
    }

    fn on_prompt_ready(&mut self) {
        if !self.ready {
            self.launch = None; // rc files read: remove the init dir
        }
        self.started_at = None;
        if !self.integration {
            self.integration = true;
            self.notes.push(Note::HideBanner);
        }
        if self.busy {
            // the prompt came back without a D mark (e.g. Ctrl+C at PS2)
            self.feed.finish(130);
            self.busy = false;
            self.cleanup_script();
        }
        self.ready = true;
        self.awaiting_prompt = false;
        self.flush_queue();
    }

    fn flush_queue(&mut self) {
        if let Some(cmd) = self.queued.pop_front() {
            self.run_command(&cmd);
        }
    }

    fn on_exit(&mut self, code: i32) {
        self.ready = false;
        self.busy = false;
        self.awaiting_prompt = false;
        self.cleanup_script();
        self.feed.abandon(&format!("[shell exited with status {code}]"));
        self.leave_alt();
        self.pty = None;
        self.launch = None;
        self.notes.push(Note::Banner(format!(
            "⚠ The shell exited with status {code}. Press Restart or run a command to start a new one."
        )));
    }

    /// Integration timeout.
    pub fn tick(&mut self, now: Instant) {
        if let Some(t) = self.started_at {
            if !self.ready && self.running() && now.duration_since(t) >= INTEGRATION_TIMEOUT {
                self.started_at = None;
                self.integration = false;
                self.ready = true;
                self.notes.push(Note::Banner(NO_INTEGRATION.into()));
                self.flush_queue();
            }
        }
    }

    /// The input box's Enter: stdin for a running program, else a new command.
    pub fn submit(&mut self, text: &str) -> bool {
        if self.busy {
            let data = text.replace("\r\n", "\n");
            if data.split('\n').any(|l| l.len() > MAX_TTY_LINE) {
                self.notes.push(Note::Restore(text.into()));
                self.flash(
                    "Line too long for terminal input (max 4095 bytes) – save it to a file with Ctrl+B and redirect it instead",
                    8000,
                );
                return false;
            }
            self.write(format!("{data}\n").as_bytes());
            return true;
        }
        self.run_command(text)
    }

    /// Returns whether the command was accepted (run now or queued).
    pub fn run_command(&mut self, text: &str) -> bool {
        let text = text.replace("\r\n", "\n");
        let cmd = text.trim_matches('\n');
        if cmd.trim().is_empty() {
            return false;
        }
        if self.busy {
            self.flash("A command is still running – Ctrl+C to interrupt it first", 4000);
            return false;
        }
        if !self.running() {
            self.start();
        }
        if !self.ready || self.awaiting_prompt {
            if !self.awaiting_prompt {
                self.flash("Waiting for the shell to start…", 4000);
            }
            self.queued.push_back(cmd.to_string());
            return true;
        }
        self.feed.record_input(cmd);
        if !self.history.add(cmd, &self.cwd) {
            if let Some(e) = self.history.error.take() {
                self.flash(format!("History not saved: {e}"), 6000);
            }
        }
        let prepared = match self.guard.prepare(cmd) {
            Ok(p) => p,
            Err(e) => {
                self.feed.abandon(&format!("[could not stage the command: {e}]"));
                return false;
            }
        };
        if self.integration {
            self.busy = true;
            self.pending_script = prepared.script.clone();
        } else {
            // Without prompt marks we can't tell when it ends: never lock the input.
            // PasteGuard deletes the script on exit.
            self.feed.on_event(&Event::OutputStart);
        }
        self.write(&prepared.pty_bytes);
        true
    }

    pub fn write(&mut self, data: &[u8]) {
        if let Some(p) = &self.pty {
            if let Err(e) = p.write(data) {
                self.flash(format!("Could not write to the shell: {e}"), 6000);
            }
        }
    }

    pub fn interrupt(&mut self) {
        if let Some(p) = &self.pty {
            let _ = p.send_interrupt();
        }
    }

    pub fn eof(&mut self) {
        if let Some(p) = &self.pty {
            let _ = p.send_eof();
        }
    }

    pub fn suspend(&mut self) {
        self.write(b"\x1a");
    }

    /// Feed mode: size of a card body; full-screen mode: the raw view's grid.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.rows = rows.max(2);
        self.cols = cols.max(10);
        if let Some(p) = &mut self.pty {
            p.resize(self.rows, self.cols);
        }
        if self.alt {
            self.raw.resize(self.rows, self.cols);
        }
    }

    pub fn clear(&mut self) {
        self.feed.on_event(&Event::Clear);
    }

    pub fn take_notes(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.notes)
    }

    /// Stop the shell and remove temp files (idempotent).
    pub fn shutdown(&mut self) {
        self.stop();
        self.guard.cleanup_all();
    }
}

impl<T: Send + 'static> Drop for UserShell<T> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, sync_channel};

    type Msg = (u64, PtyEvent);

    fn wrap(g: u64, ev: PtyEvent) -> Msg {
        (g, ev)
    }

    struct H {
        s: UserShell<Msg>,
        rx: Receiver<Msg>,
        _t: tempfile::TempDir,
    }

    fn start() -> H {
        let t = tempfile::tempdir().unwrap();
        let (tx, rx) = sync_channel(64);
        let hist = HistoryStore::new(t.path().join("h.gz"));
        let mut s = UserShell::new(Some("bash".into()), t.path().to_str().unwrap(), hist, tx, wrap);
        s.start();
        let mut h = H { s, rx, _t: t };
        h.until(5, |s| s.ready);
        h
    }

    impl H {
        fn until(&mut self, secs: u64, done: impl Fn(&UserShell<Msg>) -> bool) {
            let end = Instant::now() + Duration::from_secs(secs);
            while !done(&self.s) {
                assert!(Instant::now() < end, "timeout; notes {:?}", self.s.notes);
                if let Ok((g, ev)) = self.rx.recv_timeout(Duration::from_millis(20)) {
                    self.s.on_pty(g, ev);
                }
                self.s.tick(Instant::now());
            }
        }

        fn outputs(&self) -> Vec<String> {
            self.s.feed.blocks.iter().filter(|b| !b.is_input()).map(|b| b.clean_text()).collect()
        }
    }

    #[test]
    fn commands_back_to_back_stdin_and_exit() {
        let mut h = start();
        // sent right after each other: the second must not be cut off as "interrupted"
        for i in 0..5 {
            assert!(h.s.run_command(&format!("echo n{i}; (exit {i})")));
            h.until(5, |s| !s.busy && s.feed.blocks.iter().filter(|b| b.is_input() && b.finished).count() > i);
        }
        let codes: Vec<_> = h.s.feed.blocks.iter().filter(|b| b.is_input()).map(|b| b.exit_code).collect();
        assert_eq!(codes, (0..5).map(Some).collect::<Vec<_>>());
        // stdin for a running program
        h.until(5, |s| s.ready && !s.awaiting_prompt);
        h.s.run_command("read x; echo got-$x");
        h.until(5, |s| s.busy);
        assert!(h.s.submit("hello"));
        h.until(5, |s| !s.busy);
        assert!(h.outputs().iter().any(|o| o.contains("got-hello")), "{:?}", h.outputs());
        // too long for the tty: restored, not sent
        h.until(5, |s| s.ready && !s.awaiting_prompt);
        h.s.run_command("cat >/dev/null");
        h.until(5, |s| s.busy);
        assert!(!h.s.submit(&"x".repeat(5000)));
        assert!(h.s.notes.iter().any(|n| matches!(n, Note::Restore(_))));
        h.s.interrupt();
        h.until(5, |s| !s.busy);
        assert_eq!(h.s.feed.blocks.iter().rev().find(|b| b.is_input()).unwrap().exit_code, Some(130));
        // history recorded
        assert!(h.s.history.commands().contains(&"read x; echo got-$x".to_string()));
        // cwd follows cd
        h.until(5, |s| s.ready && !s.awaiting_prompt);
        h.s.run_command("cd /");
        h.until(5, |s| s.cwd == "/");
        // clear only on an explicit clear
        h.until(5, |s| s.ready && !s.awaiting_prompt && !s.busy);
        h.s.run_command("clear");
        h.until(5, |s| s.feed.blocks.len() <= 2 && !s.busy);
        // the shell exits: banner, restart on the next command
        h.until(5, |s| s.ready && !s.awaiting_prompt);
        h.s.run_command("exit 3");
        h.until(5, |s| !s.running() && s.notes.iter().any(|n| matches!(n, Note::Banner(b) if b.contains("status 3"))));
        h.s.run_command("echo again");
        h.until(10, |s| s.feed.blocks.iter().any(|b| !b.is_input() && b.clean_text().contains("again")));
    }

    #[test]
    fn full_screen_programs_use_the_raw_view() {
        let mut h = start();
        h.s.run_command("printf '\\033[?1049hFULL\\033[6n'; sleep 0.3; printf '\\033[?1049l'");
        h.until(5, |s| s.alt);
        assert!(h.s.notes.contains(&Note::Alt(true)));
        h.until(5, |s| !s.alt && !s.busy);
        assert!(h.s.notes.contains(&Note::Alt(false)));
        assert!(!h.outputs().iter().any(|o| o.contains("FULL")), "alt-screen bytes stay out of the feed");
    }
}
