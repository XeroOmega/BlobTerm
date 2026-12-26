//! The full-screen view (vim, less, htop, ssh …): a real terminal emulator
//! (alacritty_terminal) fed with the alternate-screen bytes.

use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color as AColor, NamedColor, Processor};
use blobterm_core::ansi::Color;

use crate::colors::Rgb;

#[derive(Clone)]
struct Listener(Arc<Mutex<Vec<u8>>>);

impl EventListener for Listener {
    fn send_event(&self, e: TermEvent) {
        // Answers to queries (cursor position, device attributes) go back to the program.
        if let TermEvent::PtyWrite(s) = e {
            if let Ok(mut r) = self.0.lock() {
                if r.len() < 64 * 1024 {
                    r.extend_from_slice(s.as_bytes());
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellStyle {
    pub fg: Rgb,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
}

pub type Row = Vec<(String, CellStyle)>;

pub struct RawTerm {
    term: Term<Listener>,
    parser: Processor,
    replies: Arc<Mutex<Vec<u8>>>,
    pub cols: u16,
    pub rows: u16,
    pub revision: u64,
}

impl RawTerm {
    pub fn new(rows: u16, cols: u16) -> RawTerm {
        let replies = Arc::new(Mutex::new(Vec::new()));
        let size = Size { cols: cols.max(2) as usize, rows: rows.max(2) as usize };
        let term = Term::new(Config::default(), &size, Listener(replies.clone()));
        RawTerm { term, parser: Processor::new(), replies, cols: size.cols as u16, rows: size.rows as u16, revision: 0 }
    }

    /// A fresh screen (a program entered the alternate screen).
    pub fn reset(&mut self) {
        *self = RawTerm::new(self.rows, self.cols);
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.parser.advance(&mut self.term, data);
        self.revision += 1;
    }

    /// Bytes the emulator wants to send back to the program.
    pub fn take_replies(&mut self) -> Vec<u8> {
        self.replies.lock().map(|mut r| std::mem::take(&mut *r)).unwrap_or_default()
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(2), cols.max(2));
        if (rows, cols) != (self.rows, self.cols) {
            self.rows = rows;
            self.cols = cols;
            self.term.resize(Size { cols: cols as usize, rows: rows as usize });
            self.revision += 1;
        }
    }

    pub fn app_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    fn resolve(&self, c: AColor, palette: &[Rgb; 16], default: Rgb) -> Rgb {
        let over = |i: usize| self.term.colors()[i].map(|x| (x.r, x.g, x.b));
        match c {
            AColor::Spec(x) => (x.r, x.g, x.b),
            AColor::Indexed(i) => over(i as usize).unwrap_or_else(|| Color::indexed(i).resolve(palette)),
            AColor::Named(n) => {
                let i = n as usize;
                if i < 16 {
                    over(i).unwrap_or(palette[i])
                } else if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) {
                    let base = i - NamedColor::DimBlack as usize;
                    let (r, g, b) = over(base).unwrap_or(palette[base]);
                    (r / 3 * 2, g / 3 * 2, b / 3 * 2)
                } else {
                    over(i).unwrap_or(default)
                }
            }
        }
    }

    /// The screen as styled runs, the cursor drawn as an inverted cell.
    pub fn rows(&self, palette: &[Rgb; 16], fg: Rgb, bg: Rgb) -> Vec<Row> {
        let grid = self.term.grid();
        let content = self.term.renderable_content();
        let show_cursor = content.mode.contains(TermMode::SHOW_CURSOR);
        let cur = content.cursor.point;
        let mut out = Vec::with_capacity(self.rows as usize);
        for r in 0..self.rows as usize {
            let line = &grid[Line(r as i32)];
            let mut row: Row = Vec::new();
            for c in 0..self.cols as usize {
                let cell = &line[Column(c)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                let mut f = self.resolve(cell.fg, palette, fg);
                let mut b = match cell.bg {
                    AColor::Named(NamedColor::Background) => None,
                    other => Some(self.resolve(other, palette, bg)),
                };
                if cell.flags.contains(Flags::DIM) {
                    f = (f.0 / 3 * 2, f.1 / 3 * 2, f.2 / 3 * 2);
                }
                let cursor_here = show_cursor && cur.line.0 == r as i32 && cur.column.0 == c;
                if cell.flags.contains(Flags::INVERSE) != cursor_here {
                    let nb = b.unwrap_or(bg);
                    b = Some(f);
                    f = nb;
                }
                let mut ch = String::new();
                ch.push(if cell.flags.contains(Flags::HIDDEN) || cell.c == '\0' { ' ' } else { cell.c });
                if let Some(z) = cell.zerowidth() {
                    ch.extend(z);
                }
                let st = CellStyle {
                    fg: f,
                    bg: b,
                    bold: cell.flags.contains(Flags::BOLD),
                    italic: cell.flags.contains(Flags::ITALIC),
                    underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
                    strike: cell.flags.contains(Flags::STRIKEOUT),
                };
                match row.last_mut() {
                    Some((s, prev)) if *prev == st => s.push_str(&ch),
                    _ => row.push((ch, st)),
                }
            }
            out.push(row);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blobterm_core::ansi::DEFAULT_PALETTE_16;

    #[test]
    fn draws_text_colours_cursor_and_answers_queries() {
        let mut t = RawTerm::new(5, 20);
        t.feed(b"\x1b[2J\x1b[Hhello \x1b[31mred\x1b[0m\r\n\x1b[1;7mINV\x1b[0m\x1b[6n");
        let rows = t.rows(&DEFAULT_PALETTE_16, (200, 200, 200), (0, 0, 0));
        let line0: String = rows[0].iter().map(|(s, _)| s.as_str()).collect();
        assert!(line0.starts_with("hello red"));
        assert!(rows[0].iter().any(|(s, st)| s == "red" && st.fg == DEFAULT_PALETTE_16[1]));
        assert!(rows[1].iter().any(|(s, st)| s == "INV" && st.bold && st.bg == Some((200, 200, 200))));
        // cursor after "INV" on row 1 (inverted cell)
        assert!(rows[1].iter().any(|(s, st)| s.starts_with(' ') && st.bg == Some((200, 200, 200))));
        assert_eq!(t.take_replies(), b"\x1b[2;4R");
        t.feed(b"\x1b[?1h");
        assert!(t.app_cursor());
        t.resize(10, 40);
        assert_eq!(t.rows(&DEFAULT_PALETTE_16, (1, 1, 1), (0, 0, 0)).len(), 10);
    }
}
