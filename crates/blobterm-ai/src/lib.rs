//! AI sessions: sandboxed shells driven by AI agents through the bridge.
//!
//! [`Controller`] is a single-threaded state machine owned by the app. Feed it
//! bridge requests ([`Controller::handle`]), wake-ups from the shells and file
//! watchers ([`Controller::on_wake`], via the receiver from [`Controller::new`])
//! and a regular [`Controller::tick`]; then drain [`Controller::take_notices`]
//! for what the GUI should show (approvals, warnings, activity).

pub mod session;
mod watch;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Instant;

use blobterm_bridge::AiRequest;
use blobterm_core::history::HistoryStore;
use blobterm_pty::PtyEvent;
use blobterm_sandbox::{scan, spec, validate_workdir, workdir::overlaps};
use serde_json::{Map, Value, json};

pub use session::{ENDED_BY_USER, Session};

pub const MAX_SESSIONS: usize = 8;
pub const MAX_PENDING_APPROVALS: usize = 3;
pub const MAX_WAITERS_PER_KEY: usize = 8;
pub const RESERVED_LABELS: [&str; 4] = ["you", "user", "me", ""];

/// Invisible format characters (zero-width, bidi, tags, variation selectors…).
fn invisible(c: char) -> bool {
    matches!(c as u32,
        0x00ad | 0x034f | 0x061c | 0x115f | 0x1160 | 0x17b4 | 0x17b5 | 0x180b..=0x180f | 0x200b..=0x200f
        | 0x202a..=0x202e | 0x2060..=0x206f | 0x3164 | 0xfe00..=0xfe0f | 0xfeff | 0xffa0 | 0xfff0..=0xfffb
        | 0x1d173..=0x1d17a | 0xe0000..=0xe0fff)
}

/// What a label looks like, for comparing with the reserved ones: letters and digits
/// only, lower case, fullwidth and common Cyrillic/Greek look-alikes folded, accents
/// dropped – so "Ｙｏｕ", "Yоu" (Cyrillic о) or "y o u" all read as "you" (review 8, L-5).
fn skeleton(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(*c as u32, 0x0300..=0x036f | 0x1ab0..=0x1aff | 0x20d0..=0x20ff))
        .map(|c| match c as u32 {
            0xff01..=0xff5e => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            _ => match c {
                'у' | 'У' | 'ү' | 'Ү' | 'γ' | 'ʏ' | 'ý' | 'ÿ' => 'y',
                'о' | 'О' | 'ο' | 'Ο' | 'օ' | 'ᴏ' | '0' => 'o',
                'υ' | 'ս' | 'ᴜ' | 'ü' | 'ú' | 'ù' | 'û' | 'µ' | 'μ' => 'u',
                'ѕ' | 'Ѕ' | 'ꜱ' => 's',
                'е' | 'Е' | 'ε' | 'Ε' | 'ҽ' | 'ᴇ' => 'e',
                'г' | 'ʀ' | 'ᴦ' => 'r',
                'м' | 'М' | 'Μ' | 'ᴍ' => 'm',
                'Υ' => 'y',
                _ => c,
            },
        })
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Printable, short, and never one that looks like *you*.
pub fn clean_label(raw: &str, fallback: &str) -> String {
    let text: String = raw.chars().filter(|c| !c.is_control() && !invisible(*c)).collect();
    let text: String = text.trim().chars().take(60).collect();
    let text = if RESERVED_LABELS.contains(&skeleton(&text).as_str()) { fallback.to_string() } else { text };
    if text.is_empty() { "AI".into() } else { text }
}

/// Wake-ups from other threads, delivered to [`Controller::on_wake`] on the app thread.
#[derive(Debug)]
pub enum Wake {
    Pty { sid: String, generation: u64, ev: PtyEvent },
    Fs { sid: String },
}

/// Things for the GUI.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    /// Ask the user; answer with [`Controller::approve`].
    ApprovalNeeded(OpenRequest),
    Opened(String),
    /// The AI started a command (auto-switch the view).
    Activity(String),
    Changed(String),
    Warning(String, String),
    Closed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRequest {
    pub key: String,
    pub label: String,
    pub client: String,
    pub workdir: PathBuf,
}

/// Placeholders shared by all sessions on one work dir (removed with the last one).
#[derive(Default)]
pub struct Placeholders {
    by_dir: HashMap<PathBuf, (Vec<PathBuf>, BTreeSet<String>)>,
}

impl Placeholders {
    pub fn acquire(&mut self, workdir: &Path, sid: &str) -> std::io::Result<()> {
        let e = self.by_dir.entry(workdir.into()).or_default();
        e.1.insert(sid.into());
        e.0.extend(scan::ensure_placeholders(workdir)?);
        Ok(())
    }

    /// More placeholders for `workdir` (hook folders made by a sandbox start).
    pub fn add(&mut self, workdir: &Path, created: Vec<PathBuf>) {
        if let Some(e) = self.by_dir.get_mut(workdir) {
            e.0.extend(created);
        } else {
            scan::remove_placeholders(&created);
        }
    }

    pub fn release(&mut self, workdir: &Path, sid: &str) {
        if let Some(e) = self.by_dir.get_mut(workdir) {
            e.1.remove(sid);
            if e.1.is_empty() {
                let (created, _) = self.by_dir.remove(workdir).unwrap_or_default();
                scan::remove_placeholders(&created);
            }
        }
    }
}

pub struct Config {
    pub home: PathBuf,
    pub protected: Vec<PathBuf>,
    pub remembered_path: PathBuf,
    pub history: Option<HistoryStore>,
}

impl Config {
    pub fn from_env() -> Config {
        let home = blobterm_sandbox::workdir::home();
        Config {
            home: home.canonicalize().unwrap_or(home),
            protected: blobterm_sandbox::workdir::protected_dirs(),
            remembered_path: blobterm_bridge::auth::config_dir().join("blobterm/ai-workdirs.json"),
            history: Some(HistoryStore::new(blobterm_core::history::default_ai_path())),
        }
    }
}

/// State the sessions share with the controller.
pub struct Shared {
    pub home: PathBuf,
    pub protected: Vec<PathBuf>,
    pub history: Option<HistoryStore>,
    pub placeholders: Placeholders,
    pub notices: Vec<Notice>,
    pub wake_tx: SyncSender<Wake>,
}

struct Pending {
    requests: Vec<AiRequest>,
    open: OpenRequest,
}

pub struct Controller {
    pub shared: Shared,
    pub sessions: BTreeMap<String, Session>,
    remembered_path: PathBuf,
    by_key: HashMap<String, String>,
    key_of: HashMap<String, String>,
    ended_sids: HashSet<String>,
    ended_keys: HashSet<String>,
    pending: HashMap<String, Pending>,
    next_id: u64,
}

fn int_arg(p: &Map<String, Value>, k: &str, default: i64) -> Result<i64, String> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).ok_or_else(|| format!("bad arguments: {k}")),
        Some(Value::String(s)) if s.trim().parse::<i64>().is_ok() => Ok(s.trim().parse().unwrap()),
        Some(_) => Err(format!("bad arguments: {k} must be an integer")),
    }
}

fn str_arg(p: &Map<String, Value>, k: &str) -> String {
    match p.get(k) {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(v) => v.to_string(),
    }
}

impl Controller {
    pub fn new(cfg: Config) -> (Controller, Receiver<Wake>) {
        let (tx, rx) = sync_channel(1024);
        let c = Controller {
            shared: Shared {
                home: cfg.home,
                protected: cfg.protected,
                history: cfg.history,
                placeholders: Placeholders::default(),
                notices: Vec::new(),
                wake_tx: tx,
            },
            sessions: BTreeMap::new(),
            remembered_path: cfg.remembered_path,
            by_key: HashMap::new(),
            key_of: HashMap::new(),
            ended_sids: HashSet::new(),
            ended_keys: HashSet::new(),
            pending: HashMap::new(),
            next_id: 1,
        };
        (c, rx)
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.shared.notices)
    }

    pub fn on_wake(&mut self, w: Wake) {
        match w {
            Wake::Pty { sid, generation, ev } => {
                if let Some(s) = self.sessions.get_mut(&sid) {
                    s.on_pty(generation, ev, &mut self.shared);
                }
            }
            Wake::Fs { sid } => {
                if let Some(s) = self.sessions.get_mut(&sid) {
                    s.check_identity(&mut self.shared);
                }
            }
        }
    }

    pub fn tick(&mut self, now: Instant) {
        for s in self.sessions.values_mut() {
            s.tick(now, &mut self.shared);
        }
    }

    /// A request from the bridge.
    pub fn handle(&mut self, req: AiRequest) {
        if req.op == "open" {
            return self.open(req);
        }
        if let Err(e) = self.dispatch(&req) {
            req.answer(json!({"error": e}));
        }
    }

    fn session(&mut self, sid: &str) -> Result<&mut Session, String> {
        match self.sessions.get_mut(sid) {
            Some(s) => Ok(s),
            None if self.ended_sids.contains(sid) => Err(format!("this BlobTerm session was {ENDED_BY_USER}")),
            None => Err("unknown or ended session".into()),
        }
    }

    fn dispatch(&mut self, req: &AiRequest) -> Result<(), String> {
        let p = &req.data;
        let sid = str_arg(p, "session");
        let reply = req.reply.clone();
        match req.op.as_str() {
            "run" => {
                let t = int_arg(p, "timeout_seconds", 120)?;
                let cmd = str_arg(p, "command");
                let s = self.sessions.get_mut(&sid);
                let Some(s) = s else { return Err(self.missing(&sid)) };
                s.run(&cmd, reply, t, None, &mut self.shared)
            }
            "wait" => {
                let t = int_arg(p, "timeout_seconds", 120)?;
                self.session(&sid)?.wait(&str_arg(p, "blob_id"), reply, t)
            }
            "write_file" => {
                let (path, content) = (str_arg(p, "path"), str_arg(p, "content"));
                let Some(s) = self.sessions.get_mut(&sid) else { return Err(self.missing(&sid)) };
                s.write_file(&path, &content, reply, &mut self.shared)
            }
            "read_blob" => {
                let off = int_arg(p, "offset", 0)?;
                let v = self.session(&sid)?.read_blob(&str_arg(p, "blob_id"), off)?;
                req.answer(v);
                Ok(())
            }
            "read_blobs" => {
                let last = int_arg(p, "last", 10)?;
                let v = self.session(&sid)?.list_blobs(last);
                req.answer(v);
                Ok(())
            }
            "status" => {
                let v = self.session(&sid)?.status();
                req.answer(v);
                Ok(())
            }
            "interrupt" => {
                let v = self.session(&sid)?.interrupt();
                req.answer(v);
                Ok(())
            }
            op => Err(format!("unknown operation '{op}'")),
        }
    }

    fn missing(&self, sid: &str) -> String {
        if self.ended_sids.contains(sid) { format!("this BlobTerm session was {ENDED_BY_USER}") } else { "unknown or ended session".into() }
    }

    fn open(&mut self, req: AiRequest) {
        let p = &req.data;
        let client: String = clean_label(&str_arg(p, "client"), "AI").chars().take(80).collect();
        let agent = str_arg(p, "agent");
        let label = if agent.is_empty() { client.clone() } else { clean_label(&agent, &client) };
        let oc: String = str_arg(p, "opencode_session").chars().take(120).collect();
        let instance: String = str_arg(p, "instance").chars().take(40).collect();
        let key = format!("{client}|{instance}\u{0}{oc}");
        if let Some(s) = self.by_key.get(&key).and_then(|sid| self.sessions.get(sid)) {
            req.answer(s.status());
            return;
        }
        if let Some(pend) = self.pending.get_mut(&key) {
            // a retry while the approval dialog is still open
            if pend.requests.len() < MAX_WAITERS_PER_KEY {
                pend.requests.push(req);
            } else {
                req.answer(json!({"error": "already waiting for the user's approval"}));
            }
            return;
        }
        let refuse = |m: &str| json!({"error": m});
        if self.pending.len() >= MAX_PENDING_APPROVALS {
            req.answer(refuse("too many AI sessions are waiting for approval in BlobTerm"));
            return;
        }
        if !spec::available() {
            req.answer(refuse("BlobTerm can't sandbox AI commands: install bubblewrap (bwrap)"));
            return;
        }
        if self.sessions.len() >= MAX_SESSIONS {
            req.answer(refuse("too many AI sessions open in BlobTerm"));
            return;
        }
        let workdir = match validate_workdir(&str_arg(p, "workdir"), &self.shared.home, &self.shared.protected) {
            Ok(w) => w,
            Err(e) => {
                req.answer(json!({"error": format!("work directory rejected: {e}")}));
                return;
            }
        };
        let open = OpenRequest { key: key.clone(), label, client, workdir: workdir.clone() };
        let remembered = self.load_remembered().contains(&workdir) && !self.ended_keys.contains(&key);
        self.pending.insert(key.clone(), Pending { requests: vec![req], open: open.clone() });
        if remembered {
            self.approve(&key, Some(workdir), false);
        } else {
            self.shared.notices.push(Notice::ApprovalNeeded(open));
        }
    }

    /// The user's answer to [`Notice::ApprovalNeeded`]: a work dir (maybe changed) or `None`.
    pub fn approve(&mut self, key: &str, chosen: Option<PathBuf>, remember: bool) {
        let Some(pend) = self.pending.remove(key) else { return };
        let answer = |v: Value| {
            for r in &pend.requests {
                r.answer(v.clone());
            }
        };
        let Some(chosen) = chosen else {
            return answer(json!({"error": "the user declined this work directory"}));
        };
        let checked = validate_workdir(&chosen.to_string_lossy(), &self.shared.home, &self.shared.protected).and_then(|w| {
            for o in self.sessions.values() {
                // Nested work dirs would let one AI swap the other's dir for a symlink.
                if o.workdir != w && overlaps(&o.workdir, &w) {
                    return Err(blobterm_sandbox::WorkdirRejected(format!(
                        "it overlaps {}'s work dir {}",
                        o.label,
                        o.workdir.display()
                    )));
                }
            }
            Ok(w)
        });
        let w = match checked {
            Ok(w) => w,
            Err(e) => return answer(json!({"error": format!("work directory rejected: {e}")})),
        };
        if remember {
            self.remember(&w);
        }
        self.ended_keys.remove(key);
        let sid = format!("ai{}", self.next_id);
        self.next_id += 1;
        let s = Session::new(&sid, &pend.open.label, &pend.open.client, &w, &mut self.shared);
        let status = s.status();
        self.sessions.insert(sid.clone(), s);
        self.by_key.insert(key.into(), sid.clone());
        self.key_of.insert(sid.clone(), key.into());
        self.shared.notices.push(Notice::Opened(sid));
        answer(status);
    }

    pub fn pending_approvals(&self) -> Vec<OpenRequest> {
        self.pending.values().map(|p| p.open.clone()).collect()
    }

    /// End one session (the user's ✕, or BlobTerm closing).
    pub fn close(&mut self, sid: &str, by_user: bool) {
        let Some(mut s) = self.sessions.remove(sid) else { return };
        s.close(by_user, &mut self.shared);
        s.release(&mut self.shared);
        self.forget(&s);
    }

    fn forget(&mut self, s: &Session) {
        if let Some(key) = self.key_of.remove(&s.sid) {
            if self.by_key.get(&key) == Some(&s.sid) {
                self.by_key.remove(&key);
            }
            if s.ended_by_user {
                self.ended_keys.insert(key);
            }
        }
        if s.ended_by_user {
            self.ended_sids.insert(s.sid.clone());
        }
        self.shared.notices.push(Notice::Closed(s.sid.clone()));
    }

    /// Stop every sandbox first, then remove placeholders nobody uses any more.
    pub fn close_all(&mut self) {
        let mut all: Vec<Session> = std::mem::take(&mut self.sessions).into_values().collect();
        for s in &mut all {
            s.close(false, &mut self.shared);
        }
        for s in &mut all {
            s.release(&mut self.shared);
        }
        for s in &all {
            self.forget(s);
        }
        for (_, p) in self.pending.drain() {
            for r in p.requests {
                r.answer(json!({"error": "BlobTerm is closing"}));
            }
        }
    }

    pub fn set_network(&mut self, sid: &str, on: bool, allow_host_network: bool) {
        if let Some(s) = self.sessions.get_mut(sid) {
            s.set_network(on, allow_host_network, &mut self.shared);
        }
    }

    pub fn load_remembered(&self) -> BTreeSet<PathBuf> {
        let Ok(text) = std::fs::read_to_string(&self.remembered_path) else { return BTreeSet::new() };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(PathBuf::from)).collect(),
            _ => BTreeSet::new(),
        }
    }

    fn remember(&self, w: &Path) {
        let mut items = self.load_remembered();
        items.insert(w.into());
        let list: Vec<String> = items.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let target = &self.remembered_path;
        if let Some(d) = target.parent() {
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d);
        }
        let tmp = target.with_extension("json.tmp");
        let _ = std::fs::remove_file(&tmp);
        let ok = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)
            .and_then(|mut f| f.write_all(serde_json::to_string_pretty(&list).unwrap_or_default().as_bytes()));
        if ok.is_ok() {
            let _ = std::fs::rename(&tmp, target);
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.close_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(clean_label("You", "opencode"), "opencode");
        assert_eq!(clean_label(" build · x\u{202e}\n ", "AI"), "build · x");
        assert_eq!(clean_label("", ""), "AI");
        assert_eq!(clean_label(&"a".repeat(100), "AI").len(), 60);
        for fake in ["Ｙｏｕ", "Y\u{43e}u", "y o u", "YOU!", "Yo\u{301}u", "\u{2060}you\u{e0041}", "Me", "u\u{455}er", "[user]"] {
            assert_eq!(clean_label(fake, "opencode"), "opencode", "{fake:?}");
        }
        for ok in ["Your helper", "build · claude", "youtube-bot", "Mel"] {
            assert_eq!(clean_label(ok, "opencode"), ok);
        }
    }
}
