//! The blob feed model: parser events → input / output blocks (port of BlobManager).

use std::collections::VecDeque;

use crate::ansi::strip_ansi;
use crate::blob::Block;
use crate::osc::Event;

/// Blocks kept per feed (oldest dropped first).
pub const MAX_BLOCKS: usize = 4000;
const MAX_PENDING: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct Feed {
    pub blocks: VecDeque<Block>,
    /// `None` = your feed; otherwise the AI label shown on cards.
    pub author: Option<String>,
    pub cwd: String,
    /// Bumped on every change (for redraws).
    pub revision: u64,
    next_id: u64,
    input: Option<u64>,
    output: Option<u64>,
    output_framed: bool,
    pending: Vec<u8>,
}

impl Feed {
    pub fn new(author: Option<String>, cwd: &str) -> Self {
        Self { author, cwd: cwd.into(), next_id: 1, ..Default::default() }
    }

    pub fn running(&self) -> bool {
        self.input.is_some()
    }

    pub fn get(&self, id: u64) -> Option<&Block> {
        // ids are increasing: binary search
        self.blocks.binary_search_by_key(&id, |b| b.id).ok().map(|i| &self.blocks[i])
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut Block> {
        self.blocks.binary_search_by_key(&id, |b| b.id).ok().map(|i| &mut self.blocks[i])
    }

    pub fn active_output(&self) -> Option<&Block> {
        self.output.and_then(|id| self.get(id))
    }

    pub fn current_command(&self) -> Option<String> {
        self.input.and_then(|id| self.get(id)).map(|b| b.clean_text())
    }

    fn push(&mut self, b: Block) -> u64 {
        let id = b.id;
        self.blocks.push_back(b);
        while self.blocks.len() > MAX_BLOCKS {
            self.blocks.pop_front();
        }
        self.revision += 1;
        id
    }

    fn new_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn set_cwd(&mut self, cwd: &str) {
        self.cwd = cwd.into();
    }

    pub fn record_input(&mut self, command: &str) -> u64 {
        self.close_output(None);
        let id = self.new_id();
        let b = Block::command(id, command, &self.cwd, self.author.clone());
        self.input = Some(id);
        self.push(b)
    }

    /// Apply one parser event (AltData / prompt events are the caller's business).
    pub fn on_event(&mut self, ev: &Event) {
        match ev {
            Event::OutputStart => {
                self.close_output(None);
                self.output_framed = true;
                self.pending.clear();
            }
            Event::Output(d) => self.append(d, true),
            Event::Unframed(d) => {
                if self.output.is_some() && self.output_framed {
                    self.close_output(None);
                }
                self.append(d, false);
            }
            Event::Finished(rc, _ran) => self.finish(*rc),
            Event::Cwd(c) => self.cwd = c.clone(),
            Event::Clear => {
                self.blocks.retain(|b| Some(b.id) == self.input);
                self.output = None;
                self.pending.clear();
                self.revision += 1;
            }
            _ => {}
        }
    }

    pub fn finish(&mut self, rc: i32) {
        if self.output.is_some() && self.output_framed {
            self.close_output(Some(rc));
        }
        if let Some(id) = self.input.take() {
            if let Some(b) = self.get_mut(id) {
                b.finish(Some(rc));
            }
            self.revision += 1;
        }
        self.output_framed = false;
        self.pending.clear();
    }

    /// Shell died / restarted: close everything still open, with an optional note.
    pub fn abandon(&mut self, reason: &str) {
        self.close_output(None);
        if let Some(id) = self.input.take() {
            if let Some(b) = self.get_mut(id) {
                b.finish(None);
            }
        }
        if !reason.is_empty() {
            self.append(format!("\x1b[33m{reason}\x1b[0m\n").as_bytes(), false);
            self.close_output(None);
        }
        self.revision += 1;
    }

    /// A note in the feed (BlobTerm's own messages), e.g. errors in red.
    pub fn note(&mut self, text: &str, sgr: &str) {
        self.close_output(None);
        self.append(format!("\x1b[{sgr}m{text}\x1b[0m\n").as_bytes(), false);
        self.close_output(None);
    }

    fn append(&mut self, chunk: &[u8], framed: bool) {
        if chunk.is_empty() {
            return;
        }
        match self.output {
            Some(id) => {
                if let Some(b) = self.get_mut(id) {
                    b.append(chunk);
                }
            }
            None => {
                self.pending.extend_from_slice(chunk);
                if strip_ansi(chunk).trim().is_empty() && self.pending.len() < MAX_PENDING {
                    return; // only escapes / whitespace so far: no card yet
                }
                let id = self.new_id();
                let mut b = Block::output(id, &self.cwd, self.author.clone());
                let data = std::mem::take(&mut self.pending);
                b.append(&skip_leading_newlines(&data));
                self.output = Some(id);
                self.output_framed = framed;
                self.push(b);
            }
        }
        self.revision += 1;
    }

    fn close_output(&mut self, rc: Option<i32>) {
        if let Some(id) = self.output.take() {
            if let Some(b) = self.get_mut(id) {
                b.finish(rc);
            }
            self.revision += 1;
        }
        self.pending.clear();
    }
}

/// Drop newlines before the first visible text, keeping escape sequences (colours).
fn skip_leading_newlines(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'\r' | b'\n' => i += 1,
            crate::ansi::ESC => match crate::ansi::sequence_end(data, i) {
                Some(e) => {
                    out.extend_from_slice(&data[i..e]);
                    i = e;
                }
                None => break,
            },
            _ => break,
        }
    }
    out.extend_from_slice(&data[i..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob::Kind;

    #[test]
    fn routes_events_into_blocks() {
        let mut f = Feed::new(None, "/home");
        f.on_event(&Event::Unframed(b"motd\n".to_vec()));
        let i = f.record_input("ls");
        assert!(f.running());
        f.on_event(&Event::OutputStart);
        f.on_event(&Event::Output(b"\x1b[0m\r\n".to_vec())); // invisible: no card yet
        assert_eq!(f.blocks.len(), 2);
        f.on_event(&Event::Output(b"a b\n".to_vec()));
        f.on_event(&Event::Finished(2, true));
        f.on_event(&Event::Cwd("/tmp".into()));
        let kinds: Vec<_> = f.blocks.iter().map(|b| b.kind).collect();
        assert_eq!(kinds, [Kind::Output, Kind::Input, Kind::Output]);
        assert_eq!(f.get(i).unwrap().exit_code, Some(2));
        let out = f.blocks.back().unwrap();
        assert_eq!(out.clean_text(), "a b\n");
        assert_eq!(out.exit_code, Some(2));
        assert!(!f.running() && f.cwd == "/tmp");
        f.record_input("sleep 9");
        f.on_event(&Event::OutputStart);
        f.on_event(&Event::Output(b"zzz".to_vec()));
        f.abandon("[restarted]");
        assert!(!f.running() && f.blocks.iter().all(|b| b.finished));
        assert!(f.blocks.back().unwrap().clean_text().contains("restarted"));
        let ai = Feed::new(Some("build · x".into()), "/w");
        assert!(ai.author.is_some());
    }
}
