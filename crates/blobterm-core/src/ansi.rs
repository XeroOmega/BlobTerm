//! ANSI escape-sequence helpers.

pub const ESC: u8 = 0x1b;
pub const BEL: u8 = 0x07;

/// Index just past the escape sequence starting at `buf[j]` (an ESC),
/// or `None` if the sequence is incomplete.
pub fn sequence_end(buf: &[u8], j: usize) -> Option<usize> {
    let n = buf.len();
    if j + 1 >= n {
        return None;
    }
    let kind = buf[j + 1];
    match kind {
        b']' => {
            let mut k = j + 2;
            while k < n {
                match buf[k] {
                    BEL => return Some(k + 1),
                    ESC => {
                        if k + 1 >= n {
                            return None;
                        }
                        return Some(if buf[k + 1] == b'\\' { k + 2 } else { k });
                    }
                    _ => k += 1,
                }
            }
            None
        }
        b'[' => (j + 2..n).find(|&k| (0x40..=0x7e).contains(&buf[k])).map(|k| k + 1),
        b'(' | b')' | b'*' | b'+' | b'#' | b'%' => (j + 2 < n).then_some(j + 3),
        _ => Some(j + 2),
    }
}

// -- colours & styles ------------------------------------------------------------

/// A colour as programs request it. Palette entries stay symbolic so a changed
/// user palette applies to output that's already on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Color {
    Palette(u8), // 0–15
    Rgb(u8, u8, u8),
}

/// Default 16-colour palette (the "Midnight violet/amber" scheme).
pub const DEFAULT_PALETTE_16: [(u8, u8, u8); 16] = [
    (0x1e, 0x1e, 0x2e), (0xf8, 0x71, 0x71), (0x86, 0xef, 0xac), (0xfc, 0xd3, 0x4d),
    (0x7a, 0xa2, 0xf7), (0xc4, 0xa7, 0xe7), (0x67, 0xe8, 0xf9), (0xcd, 0xd6, 0xf4),
    (0x5c, 0x63, 0x70), (0xff, 0x6b, 0x7d), (0xb5, 0xe8, 0x90), (0xff, 0xd8, 0x8a),
    (0x82, 0xc4, 0xff), (0xdc, 0x9c, 0xf0), (0x7f, 0xdb, 0xe6), (0xff, 0xff, 0xff),
];

impl Color {
    /// xterm 256-colour index → colour (0–15 stay palette references).
    pub fn indexed(n: u8) -> Self {
        match n {
            0..=15 => Color::Palette(n),
            16..=231 => {
                const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let n = n - 16;
                Color::Rgb(STEPS[(n / 36) as usize], STEPS[((n / 6) % 6) as usize], STEPS[(n % 6) as usize])
            }
            _ => {
                let v = 8 + (n - 232) * 10;
                Color::Rgb(v, v, v)
            }
        }
    }

    pub fn resolve(self, palette: &[(u8, u8, u8); 16]) -> (u8, u8, u8) {
        match self {
            Color::Palette(i) => palette[(i & 15) as usize],
            Color::Rgb(r, g, b) => (r, g, b),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub inverse: bool,
}

/// Apply an SGR parameter list (`ESC [ … m`).
pub fn apply_sgr(style: Style, params: &[u32]) -> Style {
    let params: &[u32] = if params.is_empty() { &[0] } else { params };
    let mut s = style;
    let mut i = 0;
    while i < params.len() {
        let p = params[i];
        match p {
            0 => s = Style::default(),
            1 => s.bold = true,
            2 => s.dim = true,
            3 => s.italic = true,
            4 => s.underline = true,
            7 => s.inverse = true,
            9 => s.strike = true,
            22 => (s.bold, s.dim) = (false, false),
            23 => s.italic = false,
            24 => s.underline = false,
            27 => s.inverse = false,
            29 => s.strike = false,
            30..=37 => s.fg = Some(Color::Palette((p - 30) as u8)),
            39 => s.fg = None,
            40..=47 => s.bg = Some(Color::Palette((p - 40) as u8)),
            49 => s.bg = None,
            90..=97 => s.fg = Some(Color::Palette((p - 90 + 8) as u8)),
            100..=107 => s.bg = Some(Color::Palette((p - 100 + 8) as u8)),
            38 | 48 if i + 1 < params.len() => {
                let mut color = None;
                if params[i + 1] == 5 && i + 2 < params.len() {
                    color = Some(Color::indexed(params[i + 2].min(255) as u8));
                    i += 2;
                } else if params[i + 1] == 2 && i + 4 < params.len() {
                    let c = |v: u32| v.min(255) as u8;
                    color = Some(Color::Rgb(c(params[i + 2]), c(params[i + 3]), c(params[i + 4])));
                    i += 4;
                }
                if let Some(c) = color {
                    if p == 38 { s.fg = Some(c) } else { s.bg = Some(c) }
                }
            }
            _ => {}
        }
        i += 1;
    }
    s
}

// -- incremental decoder -----------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Printable text (may contain `\n` and `\t`).
    Text(String, Style),
    /// Carriage return: rewrite the current line.
    Cr,
    Backspace,
    /// `ESC [ K`
    EraseLine,
}

/// Bytes → styled text operations, robust to sequences / UTF-8 split across reads.
#[derive(Debug, Default)]
pub struct AnsiDecoder {
    pub style: Style,
    carry: Vec<u8>,
    utf8: Vec<u8>,
}

impl AnsiDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<Op> {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        let mut ops = Vec::new();
        let n = buf.len();
        let mut i = 0;
        while i < n {
            let Some(off) = buf[i..].iter().position(|&b| b == ESC) else {
                self.emit_text(&buf[i..], &mut ops);
                break;
            };
            let j = i + off;
            if j > i {
                self.emit_text(&buf[i..j], &mut ops);
            }
            let end = match sequence_end(&buf, j) {
                Some(e) => e,
                None if n - j < 4096 => {
                    self.carry = buf[j..].to_vec();
                    break;
                }
                None => j + 1,
            };
            let seq = &buf[j..end];
            if seq.starts_with(b"\x1b[") && seq.ends_with(b"m") {
                let body = &seq[2..seq.len() - 1];
                let parsed: Option<Vec<u32>> = if body.is_empty() {
                    Some(Vec::new())
                } else {
                    body.split(|&c| c == b';' || c == b':')
                        .map(|p| if p.is_empty() { Some(0) } else { std::str::from_utf8(p).ok()?.parse().ok() })
                        .collect()
                };
                if let Some(params) = parsed {
                    self.style = apply_sgr(self.style, &params);
                }
            } else if seq.starts_with(b"\x1b[") && seq.ends_with(b"K") {
                ops.push(Op::EraseLine);
            }
            i = end;
        }
        merge_ops(ops)
    }

    fn emit_text(&mut self, raw: &[u8], ops: &mut Vec<Op>) {
        let mut bytes = std::mem::take(&mut self.utf8);
        bytes.extend_from_slice(raw);
        // keep an incomplete trailing UTF-8 sequence for the next read
        let valid_upto = match std::str::from_utf8(&bytes) {
            Ok(_) => bytes.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => bytes.len(),
        };
        self.utf8 = bytes[valid_upto..].to_vec();
        let text = String::from_utf8_lossy(&bytes[..valid_upto]);
        let mut start = 0;
        for (k, ch) in text.char_indices() {
            let ctrl = ch == '\r' || ch == '\x08' || ch == '\x7f' || (ch < ' ' && ch != '\n' && ch != '\t');
            if ctrl {
                if k > start {
                    ops.push(Op::Text(text[start..k].to_string(), self.style));
                }
                match ch {
                    '\r' => ops.push(Op::Cr),
                    '\x08' => ops.push(Op::Backspace),
                    _ => {}
                }
                start = k + ch.len_utf8();
            }
        }
        if start < text.len() {
            ops.push(Op::Text(text[start..].to_string(), self.style));
        }
    }
}

fn merge_ops(ops: Vec<Op>) -> Vec<Op> {
    let mut out: Vec<Op> = Vec::with_capacity(ops.len());
    for op in ops {
        if let (Some(Op::Text(a, sa)), Op::Text(b, sb)) = (out.last_mut(), &op) {
            if sa == sb {
                a.push_str(b);
                continue;
            }
        }
        out.push(op);
    }
    out
}

// -- stripping -------------------------------------------------------------------------

/// Remove escape sequences; `\r` keeps only the last rewrite of a line (progress bars),
/// `\b` deletes, other control characters are dropped.
pub fn strip_ansi(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let chars: Vec<char> = text.chars().collect();
    let mut plain = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\x1b' || i + 1 >= chars.len() {
            plain.push(chars[i]);
            i += 1;
            continue;
        }
        let k = chars[i + 1];
        match k {
            ']' => {
                let mut j = i + 2;
                while j < chars.len() && chars[j] != '\x07' && chars[j] != '\x1b' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == '\x07' {
                    j += 1;
                } else if j + 1 < chars.len() && chars[j] == '\x1b' && chars[j + 1] == '\\' {
                    j += 2;
                }
                i = j;
            }
            '[' => {
                let mut j = i + 2;
                while j < chars.len() && ('0'..='?').contains(&chars[j]) {
                    j += 1;
                }
                while j < chars.len() && (' '..='/').contains(&chars[j]) {
                    j += 1;
                }
                if j < chars.len() && ('@'..='~').contains(&chars[j]) {
                    i = j + 1;
                } else {
                    plain.push('\x1b'); // not a sequence: dropped below as a control char
                    i += 1;
                }
            }
            '(' | ')' | '*' | '+' | '#' | '%' if i + 2 < chars.len() => i += 3,
            '@'..='_' => i += 2,
            _ => {
                plain.push('\x1b');
                i += 1;
            }
        }
    }
    let plain = plain.replace("\r\n", "\n");
    let mut lines = Vec::new();
    for line in plain.split('\n') {
        let mut line: String = if line.contains('\r') {
            line.trim_end_matches('\r').rsplit('\r').next().unwrap_or("").to_string()
        } else {
            line.to_string()
        };
        if line.contains('\x08') {
            let mut kept: Vec<char> = Vec::new();
            for ch in line.chars() {
                if ch == '\x08' { kept.pop(); } else { kept.push(ch); }
            }
            line = kept.into_iter().collect();
        }
        lines.push(line);
    }
    lines
        .join("\n")
        .chars()
        .filter(|&c| !matches!(c, '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_progress_and_backspace() {
        assert_eq!(strip_ansi(b"\x1b[1;32mok\x1b[0m"), "ok");
        assert_eq!(strip_ansi(b"10%\r50%\r100%\ndone"), "100%\ndone");
        assert_eq!(strip_ansi(b"abc\x08\x08X"), "aX");
        assert_eq!(strip_ansi(b"\x1b]0;title\x07text"), "text");
        assert_eq!(strip_ansi(b"a\x1b(Bb\x1b=c\x1bZ"), "ab=c"); // same as v1
    }

    #[test]
    fn decoder_styles_and_split_utf8() {
        let mut d = AnsiDecoder::new();
        let mut ops = d.feed(b"\x1b[38;5;196mR\xc3");
        ops.extend(d.feed(b"\xa9\x1b[0m"));
        let texts: Vec<_> = ops.iter().filter_map(|o| if let Op::Text(t, s) = o { Some((t.clone(), *s)) } else { None }).collect();
        assert_eq!(texts.iter().map(|t| t.0.as_str()).collect::<String>(), "R\u{e9}");
        assert_eq!(texts[0].1.fg, Some(Color::Rgb(255, 0, 0)));
    }

    #[test]
    fn decoder_ops() {
        let mut d = AnsiDecoder::new();
        let ops = d.feed(b"\x1b[31mred\x1b[0m 50%\r\x1b[K60%\x08");
        assert_eq!(ops[0], Op::Text("red".into(), Style { fg: Some(Color::Palette(1)), ..Default::default() }));
        assert!(ops.contains(&Op::Cr) && ops.contains(&Op::EraseLine) && ops.contains(&Op::Backspace));
        let mut d = AnsiDecoder::new();
        let ops = d.feed(b"\x1b[38;2;1;2;300mx\x1b[1;4;9;7m");
        assert_eq!(ops[0], Op::Text("x".into(), Style { fg: Some(Color::Rgb(1, 2, 255)), ..Default::default() }));
        assert!(d.style.bold && d.style.underline && d.style.strike && d.style.inverse);
    }
}
