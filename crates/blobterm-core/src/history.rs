//! Persistent command history in a small gzip file (same format as v1).
//!
//! Location: `$BLOBTERM_HISTFILE` or `$XDG_STATE_HOME/blobterm/history.jsonl.gz`.
//! AI sessions use `ai-history.jsonl.gz` next to it (`$BLOBTERM_AI_HISTFILE`);
//! their entries also record who ran the command (`by`, `client`, `session`, `workdir`).
//!
//! Format: gzip JSON lines `{"cmd": …, "cwd": …, "ts": …}`, one gzip member per
//! append (concatenated members are a valid gzip stream). After
//! [`COMPACT_EVERY`] appends the file is rewritten as one member holding the
//! newest [`MAX_ENTRIES`] entries. The file is `0600` in a `0700` directory;
//! commands starting with a space aren't stored (bash's `ignorespace`).
//! A torn or corrupt file is read up to the damage and repaired on the next write.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde_json::{Map, Value};

pub const MAX_ENTRIES: usize = 5000;
pub const MAX_ENTRY_CHARS: usize = 100_000;
pub const COMPACT_EVERY: usize = 200;
/// Never decompress more than this (a hostile or broken file can't eat memory).
const MAX_DECOMPRESSED: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub cmd: String,
    pub cwd: String,
    pub ts: f64,
    pub by: String,
    /// Extra string fields (`client`, `session`, `workdir`, …), in insertion order.
    pub extra: Vec<(String, String)>,
}

impl Entry {
    fn to_json(&self) -> String {
        let mut m = Map::new();
        m.insert("cmd".into(), self.cmd.clone().into());
        m.insert("cwd".into(), self.cwd.clone().into());
        m.insert("ts".into(), serde_json::Number::from_f64(self.ts).map(Value::Number).unwrap_or(Value::from(0)));
        if self.by != "you" {
            m.insert("by".into(), self.by.clone().into());
        }
        for (k, v) in &self.extra {
            if !matches!(k.as_str(), "cmd" | "cwd" | "ts" | "by") {
                m.insert(k.clone(), v.clone().into());
            }
        }
        Value::Object(m).to_string()
    }

    fn parse(line: &str) -> Option<Entry> {
        let Value::Object(m) = serde_json::from_str::<Value>(line).ok()? else { return None };
        let cmd = m.get("cmd")?.as_str()?.to_string();
        let s = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
        let extra = m
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "cmd" | "cwd" | "ts" | "by"))
            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
            .collect();
        Some(Entry {
            cmd,
            cwd: s("cwd").unwrap_or_default(),
            ts: m.get("ts").and_then(Value::as_f64).unwrap_or(0.0),
            by: s("by").unwrap_or_else(|| "you".into()),
            extra,
        })
    }
}

fn state_dir() -> PathBuf {
    match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(s) => PathBuf::from(s),
        None => home_dir().join(".local/state"),
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn expand_user(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home_dir().join(rest),
        None if p == "~" => home_dir(),
        None => PathBuf::from(p),
    }
}

pub fn default_path() -> PathBuf {
    match std::env::var("BLOBTERM_HISTFILE") {
        Ok(p) if !p.is_empty() => expand_user(&p),
        _ => state_dir().join("blobterm/history.jsonl.gz"),
    }
}

pub fn default_ai_path() -> PathBuf {
    match std::env::var("BLOBTERM_AI_HISTFILE") {
        Ok(p) if !p.is_empty() => expand_user(&p),
        _ => default_path().with_file_name("ai-history.jsonl.gz"),
    }
}

pub fn should_store(cmd: &str) -> bool {
    !cmd.trim().is_empty() && !cmd.starts_with(' ') && cmd.chars().count() <= MAX_ENTRY_CHARS
}

fn now() -> f64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    (t * 1000.0).round() / 1000.0
}

#[derive(Debug)]
pub struct HistoryStore {
    pub path: PathBuf,
    pub max_entries: usize,
    pub compact_every: usize,
    appends: usize,
    pub error: Option<String>,
    /// Set when a read hit a corrupt / torn tail.
    pub damaged: bool,
}

impl HistoryStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_limits(path, MAX_ENTRIES, COMPACT_EVERY)
    }

    pub fn with_limits(path: impl Into<PathBuf>, max_entries: usize, compact_every: usize) -> Self {
        Self { path: path.into(), max_entries, compact_every, appends: 0, error: None, damaged: false }
    }

    /// Newest-last entries (at most `max_entries`), adjacent duplicates collapsed.
    pub fn load(&mut self) -> Vec<Entry> {
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.damaged = false;
                return Vec::new();
            }
            Err(e) => {
                self.error = Some(e.to_string());
                self.damaged = true;
                return Vec::new();
            }
        };
        let mut data = Vec::new();
        let damaged = MultiGzDecoder::new(file).take(MAX_DECOMPRESSED).read_to_end(&mut data).is_err();
        self.damaged = damaged;
        let mut text = String::from_utf8_lossy(&data).into_owned();
        if damaged {
            // drop a partial last line
            let keep = text.rfind('\n').map(|i| i + 1).unwrap_or(0);
            text.truncate(keep);
        }
        let mut out: Vec<Entry> = Vec::new();
        for line in text.lines() {
            if let Some(e) = Entry::parse(line) {
                match out.last_mut() {
                    Some(last) if last.cmd == e.cmd => *last = e,
                    _ => out.push(e),
                }
            }
        }
        let skip = out.len().saturating_sub(self.max_entries);
        out.drain(..skip);
        out
    }

    pub fn commands(&mut self) -> Vec<String> {
        self.load().into_iter().map(|e| e.cmd).collect()
    }

    /// Append `cmd` as yours.
    pub fn add(&mut self, cmd: &str, cwd: &str) -> bool {
        self.add_entry(cmd, cwd, "you", &[], false)
    }

    /// Append an entry; returns false if skipped or not written.
    /// `always` (AI audit trail): ignore the leading-space rule and truncate instead of skipping.
    pub fn add_entry(&mut self, cmd: &str, cwd: &str, by: &str, extra: &[(&str, &str)], always: bool) -> bool {
        let cmd = if always {
            if cmd.trim().is_empty() {
                return false;
            }
            let n = cmd.chars().count();
            if n > MAX_ENTRY_CHARS {
                let head: String = cmd.chars().take(MAX_ENTRY_CHARS - 40).collect();
                format!("{head}\n[... {} chars total, truncated]", group_thousands(n))
            } else {
                cmd.to_string()
            }
        } else if should_store(cmd) {
            cmd.to_string()
        } else {
            return false;
        };
        let entry = Entry {
            cmd,
            cwd: cwd.into(),
            ts: now(),
            by: by.into(),
            extra: extra.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        };
        let mut line = entry.to_json();
        line.push('\n');
        match self.append_locked(line.as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                self.error = Some(e.to_string());
                false
            }
        }
    }

    fn append_locked(&mut self, line: &[u8]) -> io::Result<()> {
        self.ensure_dir()?;
        let _lock = self.lock()?;
        if self.damaged || (self.appends == 0 && self.has_damage()) {
            // appending after a torn member would make the new entry unreadable
            self.compact_locked()?;
        }
        let mut f = OpenOptions::new().append(true).create(true).mode(0o600).open(&self.path)?;
        let mut enc = GzEncoder::new(Vec::new(), Compression::new(6));
        enc.write_all(line)?;
        f.write_all(&enc.finish()?)?;
        self.appends += 1;
        if self.appends >= self.compact_every {
            self.compact_locked()?;
        }
        Ok(())
    }

    pub fn compact(&mut self) {
        let r = self.ensure_dir().and_then(|_| {
            let _lock = self.lock()?;
            self.compact_locked()
        });
        if let Err(e) = r {
            self.error = Some(e.to_string());
        }
    }

    pub fn clear(&mut self) {
        let r = self.lock().and_then(|_lock| fs::remove_file(&self.path));
        match r {
            Err(e) if e.kind() != io::ErrorKind::NotFound => self.error = Some(e.to_string()),
            _ => {}
        }
    }

    fn compact_locked(&mut self) -> io::Result<()> {
        let entries = self.load();
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        for e in &entries {
            enc.write_all(e.to_json().as_bytes())?;
            enc.write_all(b"\n")?;
        }
        let body = enc.finish()?;
        let dir = self.path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut tmp = tempfile_in(dir)?;
        let r = (|| {
            tmp.1.write_all(&body)?;
            tmp.1.sync_all()?;
            fs::set_permissions(&tmp.0, fs::Permissions::from_mode(0o600))?;
            fs::rename(&tmp.0, &self.path)
        })();
        if r.is_err() {
            let _ = fs::remove_file(&tmp.0);
        }
        r?;
        self.appends = 0;
        self.damaged = false;
        Ok(())
    }

    fn has_damage(&mut self) -> bool {
        if !self.path.exists() {
            return false;
        }
        self.load();
        self.damaged
    }

    fn ensure_dir(&self) -> io::Result<()> {
        match self.path.parent() {
            Some(d) if !d.as_os_str().is_empty() => fs::DirBuilder::new().recursive(true).mode(0o700).create(d),
            _ => Ok(()),
        }
    }

    /// Serialise writers: several BlobTerm windows share the file.
    fn lock(&self) -> io::Result<FlockGuard> {
        let mut p = self.path.clone().into_os_string();
        p.push(".lock");
        let f = OpenOptions::new().read(true).write(true).create(true).mode(0o600).open(p)?;
        // SAFETY: plain flock on an fd we own.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(FlockGuard(f))
    }
}

/// Released when the file is closed.
struct FlockGuard(#[allow(dead_code)] File);

fn tempfile_in(dir: &Path) -> io::Result<(PathBuf, File)> {
    for _ in 0..16 {
        let p = dir.join(format!(".history.{}", crate::paste_guard::random_hex(6)));
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("could not create a temporary file"))
}

fn group_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    //! Ported from v1's tests/test_history.py.
    use super::*;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn roundtrip_and_permissions() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("state/history.jsonl.gz");
        let mut h = HistoryStore::new(&path);
        assert!(h.load().is_empty());
        assert!(h.add("ls -la", "/tmp"));
        assert!(h.add("echo 'multi'\necho line", "/home"));
        assert!(h.add("echo 'multi'\necho line", "/home"));
        assert_eq!(h.commands(), vec!["ls -la", "echo 'multi'\necho line"]);
        assert_eq!(h.load()[0].cwd, "/tmp");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let mut s = String::new();
        MultiGzDecoder::new(File::open(&path).unwrap()).read_to_string(&mut s).unwrap();
        assert_eq!(s.matches('\n').count(), 3);
    }

    #[test]
    fn skips_private_and_huge() {
        let t = tempfile::tempdir().unwrap();
        let mut h = HistoryStore::new(t.path().join("h.gz"));
        assert!(!h.add(" export TOKEN=secret", ""));
        assert!(!h.add("   ", ""));
        assert!(!h.add(&"x".repeat(MAX_ENTRY_CHARS + 1), ""));
        assert!(h.commands().is_empty());
    }

    #[test]
    fn ai_always_records_truncated() {
        let t = tempfile::tempdir().unwrap();
        let mut h = HistoryStore::new(t.path().join("ai.gz"));
        assert!(h.add_entry(" secret-looking", "/w", "build · x", &[], true));
        assert!(h.add_entry(&"y".repeat(MAX_ENTRY_CHARS + 10), "/w", "build · x", &[], true));
        let e = h.load();
        assert_eq!(e[0].cmd, " secret-looking");
        assert!(e[1].cmd.ends_with("[... 100,010 chars total, truncated]"));
        assert!(e[1].cmd.chars().count() <= MAX_ENTRY_CHARS);
    }

    #[test]
    fn limits_and_compaction() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("h.gz");
        let mut h = HistoryStore::with_limits(&path, 50, 20);
        for i in 0..500 {
            h.add(&format!("echo command-number-{i} {}", "padding ".repeat(20)), "");
        }
        let cmds = h.commands();
        assert_eq!(cmds.len(), 50);
        assert!(cmds[49].starts_with("echo command-number-499"));
        let size = fs::metadata(&path).unwrap().len();
        assert!(size < 4000, "{size}");
        h.compact();
        assert_eq!(h.commands().len(), 50);
    }

    #[test]
    fn survives_truncated_file() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("h.gz");
        let mut h = HistoryStore::new(&path);
        for i in 0..10 {
            h.add(&format!("cmd {i}"), "");
        }
        let data = fs::read(&path).unwrap();
        fs::write(&path, &data[..data.len() - 7]).unwrap();
        let want: Vec<String> = (0..9).map(|i| format!("cmd {i}")).collect();
        assert_eq!(h.commands()[..9], want[..]);
        assert!(h.add("after-crash", ""));
        h.compact();
        assert_eq!(h.commands().last().unwrap(), "after-crash");
    }

    #[test]
    fn two_writers_share_file() {
        let t = tempfile::tempdir().unwrap();
        let mut a = HistoryStore::with_limits(t.path().join("h.gz"), MAX_ENTRIES, 3);
        let mut b = HistoryStore::with_limits(t.path().join("h.gz"), MAX_ENTRIES, 3);
        for i in 0..10 {
            a.add(&format!("a{i}"), "");
            b.add(&format!("b{i}"), "");
        }
        assert_eq!(a.commands().len(), 20);
    }

    #[test]
    fn ai_entries_record_author() {
        let t = tempfile::tempdir().unwrap();
        let mut h = HistoryStore::with_limits(t.path().join("ai.gz"), MAX_ENTRIES, 2);
        h.add_entry("pytest -q", "/w", "build · claude-opus-5-5", &[("client", "opencode 2.6"), ("session", "ai-1")], true);
        h.add_entry("ls", "/w", "plan · gpt", &[("session", "ai-2")], true);
        h.add("make", "/w");
        let e = h.load();
        assert_eq!(e.iter().map(|x| x.by.as_str()).collect::<Vec<_>>(), ["build · claude-opus-5-5", "plan · gpt", "you"]);
        assert_eq!(e[0].extra, vec![("client".to_string(), "opencode 2.6".to_string()), ("session".into(), "ai-1".into())]);
    }
}

#[cfg(test)]
mod compat {
    /// `BT_COMPAT=<file written by v1> cargo test compat -- --ignored`
    #[test]
    #[ignore]
    fn reads_and_extends_v1_file() {
        let p = std::env::var("BT_COMPAT").unwrap();
        let mut h = super::HistoryStore::new(&p);
        let e = h.load();
        assert_eq!(e[0].cmd, "from-python");
        assert_eq!(e[1].by, "build · x");
        assert_eq!(e[1].extra, vec![("session".to_string(), "ai-1".to_string())]);
        assert!(h.add("from-rust", "/r"));
    }
}
