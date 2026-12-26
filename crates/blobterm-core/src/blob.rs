//! Data model for input / output blobs.

use std::time::{Instant, SystemTime};

use crate::ansi::strip_ansi;

/// Output kept per block. Beyond this only the first [`HEAD_BYTES`] and the most
/// recent bytes are kept, so `yes` or `cat huge.log` can't exhaust memory.
pub const MAX_RAW_BYTES: usize = 8 * 1024 * 1024;
pub const HEAD_BYTES: usize = 1024 * 1024;
const MARKER: &[u8] = b"\n\x1b[0m\x1b[33m[... output truncated by BlobTerm ...]\x1b[0m\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Input,
    Output,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub id: u64,
    pub kind: Kind,
    pub cwd: String,
    pub raw: Vec<u8>,
    pub started: SystemTime,
    started_mono: Instant,
    pub duration: Option<std::time::Duration>,
    pub exit_code: Option<i32>,
    pub finished: bool,
    pub omitted_bytes: usize,
    /// `None` = you; otherwise the AI's label.
    pub author: Option<String>,
}

impl Block {
    fn new(id: u64, kind: Kind, cwd: &str, raw: Vec<u8>, author: Option<String>) -> Self {
        Self {
            id,
            kind,
            cwd: cwd.to_string(),
            raw,
            started: SystemTime::now(),
            started_mono: Instant::now(),
            duration: None,
            exit_code: None,
            finished: false,
            omitted_bytes: 0,
            author,
        }
    }

    pub fn command(id: u64, command: &str, cwd: &str, author: Option<String>) -> Self {
        Self::new(id, Kind::Input, cwd, command.as_bytes().to_vec(), author)
    }

    pub fn output(id: u64, cwd: &str, author: Option<String>) -> Self {
        Self::new(id, Kind::Output, cwd, Vec::new(), author)
    }

    pub fn is_input(&self) -> bool {
        self.kind == Kind::Input
    }

    pub fn is_ai(&self) -> bool {
        self.author.is_some()
    }

    /// Bytes ever appended (the trimmed middle included, the marker not): grows
    /// monotonically, so a renderer knows how many bytes at the end of `raw` are new.
    pub fn logical_len(&self) -> usize {
        let marker = if self.omitted_bytes > 0 { MARKER.len() } else { 0 };
        self.raw.len() - marker + self.omitted_bytes
    }

    pub fn clean_text(&self) -> String {
        strip_ansi(&self.raw)
    }

    pub fn append(&mut self, chunk: &[u8]) {
        self.raw.extend_from_slice(chunk);
        // Trim in batches (25 % slack) so the cost stays amortised O(1).
        if self.raw.len() > MAX_RAW_BYTES + MAX_RAW_BYTES / 4 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let mut head_end = HEAD_BYTES;
        if self.omitted_bytes > 0 {
            head_end += MARKER.len(); // head + marker already in place
        }
        let keep_tail = MAX_RAW_BYTES - head_end;
        let cut = self.raw.len() - keep_tail;
        self.omitted_bytes += cut - head_end;
        let mut tail = &self.raw[cut..];
        if let Some(nl) = tail.iter().take(4096).position(|&c| c == b'\n') {
            self.omitted_bytes += nl + 1; // resume at a line start
            tail = &tail[nl + 1..];
        }
        let mut new = Vec::with_capacity(HEAD_BYTES + MARKER.len() + tail.len());
        new.extend_from_slice(&self.raw[..HEAD_BYTES]);
        new.extend_from_slice(MARKER);
        new.extend_from_slice(tail);
        self.raw = new;
    }

    pub fn finish(&mut self, exit_code: Option<i32>) {
        self.exit_code = exit_code;
        self.finished = true;
        self.duration = Some(self.started_mono.elapsed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_len_counts_every_appended_byte() {
        let mut b = Block::output(1, "/", None);
        let chunk = vec![b'x'; 1000 * 1024 - 1].into_iter().chain([b'\n']).collect::<Vec<u8>>();
        let mut total = 0;
        for _ in 0..30 {
            b.append(&chunk);
            total += chunk.len();
            assert_eq!(b.logical_len(), total);
            assert!(b.raw.ends_with(&chunk));
        }
        assert!(b.omitted_bytes > 0);
    }

    #[test]
    fn block_model() {
        let mut m = Block::command(1, "echo \x1b[31mhi", "/tmp", None);
        assert!(m.is_input() && m.clean_text() == "echo hi" && !m.finished && !m.is_ai());
        m.finish(Some(0));
        assert!(m.finished && m.exit_code == Some(0) && m.duration.is_some());
    }

    #[test]
    fn caps_memory() {
        let mut m = Block::output(1, "/", None);
        let mut line = vec![b'y'; 99];
        line.push(b'\n');
        for _ in 0..300_000 {
            m.append(&line); // ~30 MB
        }
        assert!(m.raw.len() as f64 <= MAX_RAW_BYTES as f64 * 1.25 + 4096.0);
        assert!(m.raw.starts_with(&line) && m.omitted_bytes > 15_000_000);
        let marker_zone = &m.raw[HEAD_BYTES..HEAD_BYTES + 100];
        assert!(marker_zone.windows(16).any(|w| w == b"output truncated"));
        assert_eq!(m.raw.windows(16).filter(|w| *w == b"output truncated").count(), 1);
    }
}
