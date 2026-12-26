//! A card body as styled lines, updated incrementally from a block's raw bytes
//! (port of v1's AnsiTextSink: `\r` rewrites the line, `\b` and `ESC[K` edit it).

use std::collections::VecDeque;

use blobterm_core::ansi::{AnsiDecoder, Op, Style};
use blobterm_core::blob::Block;

/// Lines kept per card; older ones are dropped (Copy / Save still have all output).
pub const MAX_LINES: usize = 2000;
/// Characters kept per line (minified files, progress bars without `\r`).
pub const MAX_LINE_CHARS: usize = 4000;

pub type Line = Vec<(String, Style)>;

#[derive(Debug)]
pub struct Rendered {
    decoder: AnsiDecoder,
    pub lines: VecDeque<Line>,
    /// Lines dropped from the top.
    pub hidden_lines: usize,
    cur_chars: usize,
    cut: bool,
    pending_cr: bool,
    consumed: usize,
    /// Bumped on every change.
    pub revision: u64,
}

impl Default for Rendered {
    fn default() -> Self {
        Rendered {
            decoder: AnsiDecoder::new(),
            lines: VecDeque::from([Vec::new()]),
            hidden_lines: 0,
            cur_chars: 0,
            cut: false,
            pending_cr: false,
            consumed: 0,
            revision: 0,
        }
    }
}

impl Rendered {
    /// Feed the bytes appended to `b` since the last call. Returns whether anything changed.
    pub fn sync(&mut self, b: &Block) -> bool {
        let total = b.logical_len();
        if total < self.consumed {
            *self = Rendered::default();
        }
        let new = total - self.consumed;
        if new == 0 {
            return false;
        }
        let start = b.raw.len().saturating_sub(new);
        self.feed(&b.raw[start..]);
        self.consumed = total;
        true
    }

    pub fn feed(&mut self, data: &[u8]) {
        for op in self.decoder.feed(data) {
            match op {
                Op::Text(t, style) => {
                    for (i, part) in t.split('\n').enumerate() {
                        if i > 0 {
                            self.newline();
                        }
                        if !part.is_empty() {
                            if self.pending_cr {
                                self.clear_line();
                            }
                            self.push(part, style);
                        }
                    }
                }
                Op::Cr => self.pending_cr = true,
                Op::Backspace => {
                    let line = self.lines.back_mut().expect("one line");
                    if let Some((s, _)) = line.last_mut() {
                        s.pop();
                        if s.is_empty() {
                            line.pop();
                        }
                        self.cur_chars = self.cur_chars.saturating_sub(1);
                    }
                }
                // erase to the end of the line: the cursor is at the end, or at column 0 after `\r`
                Op::EraseLine if self.pending_cr => self.clear_line(),
                Op::EraseLine => {}
            }
        }
        self.revision += 1;
    }

    fn clear_line(&mut self) {
        self.lines.back_mut().expect("one line").clear();
        self.cur_chars = 0;
        self.cut = false;
        self.pending_cr = false;
    }

    fn newline(&mut self) {
        self.pending_cr = false; // "\r\n" is just a line break
        self.lines.push_back(Vec::new());
        self.cur_chars = 0;
        self.cut = false;
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            self.hidden_lines += 1;
        }
    }

    fn push(&mut self, text: &str, style: Style) {
        if self.cut {
            return;
        }
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            if self.cur_chars >= MAX_LINE_CHARS {
                out.push_str(" …");
                self.cut = true;
                break;
            }
            if c == '\t' {
                let n = 8 - self.cur_chars % 8;
                out.extend(std::iter::repeat_n(' ', n));
                self.cur_chars += n;
            } else {
                out.push(c);
                self.cur_chars += 1;
            }
        }
        let line = self.lines.back_mut().expect("one line");
        match line.last_mut() {
            Some((s, st)) if *st == style => s.push_str(&out),
            _ => line.push((out, style)),
        }
    }

    /// Lines up to the last non-empty one (no trailing blank lines).
    pub fn visible(&self) -> impl Iterator<Item = &Line> {
        let end = self.lines.iter().rposition(|l| l.iter().any(|(s, _)| !s.is_empty())).map_or(0, |i| i + 1);
        self.lines.iter().take(end)
    }

    pub fn is_empty(&self) -> bool {
        self.visible().next().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(r: &Rendered) -> String {
        r.visible().map(|l| l.iter().map(|(s, _)| s.as_str()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn carriage_return_backspace_erase_and_tabs() {
        let mut r = Rendered::default();
        r.feed(b"progress 10%\rprogress 99%\r\ndone\x08E\n\n");
        assert_eq!(text(&r), "progress 99%\ndonE");
        r.feed(b"abc\x1b[Kx\rzz\x1b[K\n\r\x1b[K");
        assert_eq!(text(&r), "progress 99%\ndonE\n\nzz");
        let mut r = Rendered::default();
        r.feed(b"a\tb\n\x1b[31mred\x1b[0m plain");
        assert_eq!(text(&r), "a       b\nred plain");
        assert_eq!(r.lines[1].len(), 2);
        assert!(r.lines[1][0].1.fg.is_some());
    }

    #[test]
    fn limits_and_incremental_sync() {
        let mut b = Block::output(1, "/", None);
        let mut r = Rendered::default();
        for i in 0..3000 {
            b.append(format!("line {i}\n").as_bytes());
            if i % 100 == 0 {
                r.sync(&b);
            }
        }
        r.sync(&b);
        assert!(!r.sync(&b));
        assert_eq!(r.hidden_lines, 3001 - MAX_LINES);
        assert!(text(&r).ends_with("line 2999"));
        let mut r = Rendered::default();
        r.feed(&vec![b'x'; MAX_LINE_CHARS + 50]);
        assert!(text(&r).ends_with("x …"));
    }
}
