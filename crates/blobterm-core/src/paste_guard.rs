//! Safely deliver large / multi-line command blobs to the shell.
//!
//! Multi-line blobs, ones larger than [`SAFE_PTY_BYTES`] or containing control
//! characters never go through readline: they are written to a private temp
//! script and one short command is sent instead:
//!
//! * `source <script>` – default, so `cd` / `export` keep affecting your shell;
//! * `bash <script>` / `zsh <script>` – if the blob would kill or hijack the
//!   interactive shell (`exit`, `logout`, `exec`, errexit, `kill $$`).
//!
//! [`sanitize`] removes control and bidi-override characters from text that came
//! from outside (clipboard, browser): they could act as readline keystrokes or
//! make the box show something other than what runs ("Trojan Source").

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

pub const SAFE_PTY_BYTES: usize = 1024;

fn unsafe_char(c: char) -> bool {
    matches!(c, '\u{00}'..='\u{08}' | '\u{0b}'..='\u{1f}' | '\u{7f}'..='\u{9f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{061c}')
}

static DANGEROUS: LazyLock<Regex> = LazyLock::new(|| {
    // command position: line start or after ; & | ( { or then/do/else/elif
    let cmd_pos = r"(?:^|[;&|({]|\b(?:then|do|else|elif)\b)\s*";
    Regex::new(&format!(
        r"(?m){cmd_pos}(?:(?:exit|logout|exec)\b|set\s+(?:-[a-zA-Z]*e[a-zA-Z]*\b|-o\s+errexit\b|.*\s-o\s+errexit\b)|shopt\s+-s?o\s+errexit\b|kill\b[^\n;&|]*\$\$)"
    ))
    .expect("valid regex")
});

/// `(clean_text, removed_count)`; CR / CRLF become LF first.
pub fn sanitize(text: &str) -> (String, usize) {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut removed = 0;
    let clean = text
        .chars()
        .filter(|&c| {
            let bad = unsafe_char(c);
            removed += bad as usize;
            !bad
        })
        .collect();
    (clean, removed)
}

/// Make control / bidi characters visible, e.g. for a confirmation dialog.
pub fn visible_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if !unsafe_char(c) {
            out.push(c);
        } else if (c as u32) < 0x20 {
            out.push(char::from_u32(0x2400 + c as u32).unwrap_or('?')); // ␀ ␁ … control pictures
        } else {
            out.push_str(&format!("⟦U+{:04X}⟧", c as u32));
        }
    }
    out
}

/// Drop `# comments` (a `#` at line start or after whitespace), like v1.
fn strip_comments(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let mut prev_ws = true;
            for (i, c) in line.char_indices() {
                if c == '#' && prev_ws {
                    return &line[..i];
                }
                prev_ws = c.is_whitespace();
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn is_dangerous(text: &str) -> bool {
    DANGEROUS.is_match(&strip_comments(text))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Runner {
    Direct,
    Source,
    Bash,
    Zsh,
}

#[derive(Debug, Clone)]
pub struct Prepared {
    pub pty_bytes: Vec<u8>,
    pub script: Option<PathBuf>,
    pub runner: Runner,
}

impl Prepared {
    pub fn is_staged(&self) -> bool {
        self.script.is_some()
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("OS random generator");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[derive(Debug)]
pub struct PasteGuard {
    zsh: bool,
    base: PathBuf,
    dir: Option<PathBuf>,
    active: Vec<PathBuf>,
}

impl PasteGuard {
    pub fn new(shell_path: &str) -> Self {
        Self::with_base(shell_path, std::env::temp_dir())
    }

    pub fn with_base(shell_path: &str, base: PathBuf) -> Self {
        let name = Path::new(shell_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Self { zsh: name.contains("zsh"), base, dir: None, active: Vec::new() }
    }

    /// Private (0700) directory for staged scripts – bind it into a sandbox read-only.
    pub fn staging_dir(&mut self) -> std::io::Result<PathBuf> {
        if let Some(d) = &self.dir {
            if d.is_dir() {
                return Ok(d.clone());
            }
        }
        let d = self.base.join(format!("blobterm_exec_{}", random_hex(6)));
        fs::DirBuilder::new().mode(0o700).create(&d)?;
        self.dir = Some(d.clone());
        Ok(d)
    }

    pub fn needs_staging(text: &str) -> bool {
        text.contains('\n') || text.contains('\r') || text.len() > SAFE_PTY_BYTES || text.chars().any(unsafe_char)
    }

    pub fn prepare(&mut self, raw: &str) -> std::io::Result<Prepared> {
        let cleaned = raw.replace("\r\n", "\n").replace('\r', "\n");
        let cleaned = cleaned.trim_matches('\n');
        if cleaned.trim().is_empty() {
            return Ok(Prepared { pty_bytes: b"\n".to_vec(), script: None, runner: Runner::Direct });
        }
        if !Self::needs_staging(cleaned) {
            let mut bytes = cleaned.as_bytes().to_vec();
            bytes.push(b'\n');
            return Ok(Prepared { pty_bytes: bytes, script: None, runner: Runner::Direct });
        }
        let dir = self.staging_dir()?;
        let path = dir.join(format!("blob_{}.sh", random_hex(8)));
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        f.write_all(cleaned.as_bytes())?;
        f.write_all(b"\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        self.active.push(path.clone());
        let runner = if is_dangerous(cleaned) {
            if self.zsh { Runner::Zsh } else { Runner::Bash }
        } else {
            Runner::Source
        };
        let word = match runner {
            Runner::Zsh => "zsh",
            Runner::Bash => "bash",
            _ => "source",
        };
        // Leading space keeps the helper line out of shell history.
        let line = format!(" {word} {}\n", shell_quote(&path.to_string_lossy()));
        Ok(Prepared { pty_bytes: line.into_bytes(), script: Some(path), runner })
    }

    pub fn cleanup_script(&mut self, path: &Path) {
        self.active.retain(|p| p != path);
        let _ = fs::remove_file(path);
    }

    pub fn cleanup_all(&mut self) {
        for p in std::mem::take(&mut self.active) {
            let _ = fs::remove_file(p);
        }
        if let Some(d) = self.dir.take() {
            let _ = fs::remove_dir(d);
        }
    }
}

impl Drop for PasteGuard {
    fn drop(&mut self) {
        self.cleanup_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging() {
        let mut g = PasteGuard::new("/bin/bash");
        assert_eq!(g.prepare("ls -la").unwrap().pty_bytes, b"ls -la\n");
        let multi = g.prepare("cd /tmp\necho hi\r\n").unwrap();
        assert!(multi.is_staged() && multi.runner == Runner::Source);
        let path = multi.script.clone().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "cd /tmp\necho hi\n");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(String::from_utf8(multi.pty_bytes).unwrap().starts_with(" source '"));
        assert_eq!(g.prepare("set -euo pipefail\necho x").unwrap().runner, Runner::Bash);
        assert_eq!(g.prepare("echo a\nexit 3").unwrap().runner, Runner::Bash);
        assert!(g.prepare(&"x".repeat(5000)).unwrap().is_staged());
        assert!(g.prepare("ls \u{4}").unwrap().is_staged()); // never typed raw into readline
        assert_eq!(PasteGuard::new("/usr/bin/zsh").prepare("a\nexit").unwrap().runner, Runner::Zsh);
        let dir = g.staging_dir().unwrap();
        g.cleanup_all();
        assert!(!path.exists() && !dir.exists());
    }

    #[test]
    fn danger_detection() {
        for bad in ["exit", "echo a; exit 1", "exec bash", "exec >log", "set -euo pipefail", "set -o errexit",
                    "set -x -o errexit", "shopt -so errexit", "kill $$", "if true; then\n  exit 3\nfi", "logout",
                    "kill -9 $$"] {
            assert!(is_dangerous(bad), "{bad}");
        }
        for ok in ["echo \"exit\"", "# exit when done\necho hi", "git commit -m 'exit code fix'", "./exit.sh",
                   "set -x", "kill %1", "python -c 'import sys; sys.exit(0)'"] {
            assert!(!is_dangerous(ok), "{ok}");
        }
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("ls\u{4}\u{18}\u{5} -la\u{202e}\r\n"), ("ls -la\n".to_string(), 4));
        assert_eq!(visible_controls("a\u{4}b\u{202e}c"), "a\u{2404}b⟦U+202E⟧c");
    }
}
