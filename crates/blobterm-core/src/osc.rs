//! Streaming parser for PTY output (port of the Python `StreamParser`).
//!
//! Splits raw bytes into events using the OSC 133 marks BlobTerm's shell
//! integration emits:
//!
//! ```text
//! PRE ──A──► PROMPT ──B──► INPUT ──C──► OUTPUT ──D──► IDLE ──A──► PROMPT …
//! ```
//!
//! * prompt text and readline's echo are dropped (BlobTerm draws its own input cards);
//! * OUTPUT text becomes [`Event::Output`]; PRE/IDLE text is [`Event::Unframed`];
//! * on the alternate screen everything passes through as [`Event::AltData`];
//! * every mark must carry the per-session nonce (`bt=<nonce>`) – program
//!   output can't forge "finished", exit codes or the cwd;
//! * escape sequences split across reads are carried over (at most 4 KiB).

use crate::ansi::{ESC, sequence_end};
use crate::util::{ct_eq, percent_decode};

const MAX_CARRY: usize = 4096;
const MAX_INPUT_BUF: usize = 64 * 1024;
const ALT_MODES: [&[u8]; 3] = [b"?1049", b"?1047", b"?47"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Pre,
    Prompt,
    Input,
    Output,
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Unframed(Vec<u8>),
    Output(Vec<u8>),
    AltData(Vec<u8>),
    PromptStart,
    /// The prompt is ready for input (B mark).
    PromptEnd,
    OutputStart,
    /// Exit code and whether a command actually ran.
    Finished(i32, bool),
    Cwd(String),
    Alt(bool),
    Clear,
}

#[derive(Debug)]
pub struct StreamParser {
    nonce: Option<String>,
    pub state: State,
    pub alt_screen: bool,
    carry: Vec<u8>,
    input_buf: Vec<u8>,
}

impl StreamParser {
    /// `nonce = None` accepts unauthenticated marks (tests / foreign shells).
    pub fn new(nonce: Option<String>) -> Self {
        Self { nonce, state: State::Pre, alt_screen: false, carry: Vec::new(), input_buf: Vec::new() }
    }

    pub fn reset(&mut self, nonce: Option<String>) {
        *self = Self::new(nonce);
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        let mut events = Vec::new();
        let n = buf.len();
        let mut i = 0;
        let mut text_start = 0;
        while i < n {
            let Some(off) = buf[i..].iter().position(|&b| b == ESC) else { break };
            let j = i + off;
            let Some(end) = sequence_end(&buf, j) else {
                if n - j > MAX_CARRY {
                    i = j + 1;
                    continue;
                }
                self.flush(&buf, text_start, j, &mut events);
                self.carry = buf[j..].to_vec();
                return merge(events);
            };
            if self.handle_sequence(&buf, j, end, text_start, &mut events) {
                text_start = end;
            }
            i = end;
        }
        self.flush(&buf, text_start, n, &mut events);
        merge(events)
    }

    fn flush(&mut self, buf: &[u8], from: usize, to: usize, events: &mut Vec<Event>) {
        if to > from {
            self.route(&buf[from..to], events);
        }
    }

    /// Handle the sequence `buf[j..end]`; true if consumed (not passed on as text).
    fn handle_sequence(&mut self, buf: &[u8], j: usize, end: usize, text_start: usize, ev: &mut Vec<Event>) -> bool {
        let seq = &buf[j..end];
        if seq.starts_with(b"\x1b]") {
            let mut body = &seq[2..];
            while body.last() == Some(&0x07) {
                body = &body[..body.len() - 1];
            }
            if let Some(b) = body.strip_suffix(b"\x1b\\") {
                body = b;
            }
            if let Some(payload) = body.strip_prefix(b"133;") {
                self.flush(buf, text_start, j, ev);
                self.handle_osc133(&String::from_utf8_lossy(payload), ev);
                return true;
            }
            if let Some(uri) = body.strip_prefix(b"7;") {
                self.flush(buf, text_start, j, ev);
                if self.nonce.is_none() {
                    // authenticated sessions report the cwd in the D mark only
                    let path = parse_osc7(&String::from_utf8_lossy(uri));
                    if !path.is_empty() {
                        ev.push(Event::Cwd(path));
                    }
                }
                return true;
            }
            return false;
        }
        if seq.starts_with(b"\x1b[") && matches!(seq.last(), Some(b'h' | b'l')) {
            let params = &seq[2..seq.len() - 1];
            let alt = if let Some(rest) = params.strip_prefix(b"?") {
                rest.split(|&c| c == b';').any(|p| ALT_MODES.iter().any(|m| &m[1..] == p))
            } else {
                params.split(|&c| c == b';').any(|p| ALT_MODES.contains(&p))
            };
            if alt {
                self.flush(buf, text_start, j, ev);
                let on = seq.ends_with(b"h");
                if on != self.alt_screen {
                    self.alt_screen = on;
                    ev.push(Event::Alt(on));
                }
                return true;
            }
        }
        if !self.alt_screen && (seq == b"\x1b[2J" || seq == b"\x1b[3J") && self.state == State::Output {
            self.flush(buf, text_start, j, ev);
            ev.push(Event::Clear);
            return true;
        }
        false
    }

    fn handle_osc133(&mut self, payload: &str, ev: &mut Vec<Event>) {
        let mut parts = payload.split(';');
        let mark = parts.next().unwrap_or("");
        let mut bt = None;
        let mut cwd = None;
        let mut positional = Vec::new();
        for p in parts {
            match p.split_once('=') {
                Some(("bt", v)) => bt = Some(v),
                Some(("cwd", v)) => cwd = Some(v),
                Some(_) => {}
                None => positional.push(p),
            }
        }
        if let Some(nonce) = &self.nonce {
            if !ct_eq(bt.unwrap_or("").as_bytes(), nonce.as_bytes()) {
                return; // forged by program output: drop it
            }
        }
        if matches!(mark, "A" | "D") && self.alt_screen {
            // a real prompt means the full-screen program is gone (even if it crashed)
            self.alt_screen = false;
            ev.push(Event::Alt(false));
        }
        match mark {
            "A" => {
                self.state = State::Prompt;
                self.input_buf.clear();
                ev.push(Event::PromptStart);
            }
            "B" => {
                self.state = State::Input;
                self.input_buf.clear();
                ev.push(Event::PromptEnd);
            }
            "C" => {
                self.state = State::Output;
                self.input_buf.clear(); // it was only the echo of the command
                ev.push(Event::OutputStart);
            }
            "D" => {
                let rc = match positional.first() {
                    None => 0,
                    Some(s) => s.parse().unwrap_or(-1),
                };
                let cwd = percent_decode(cwd.unwrap_or(""));
                if cwd.starts_with('/') {
                    ev.push(Event::Cwd(cwd));
                }
                let mut ran = self.state == State::Output;
                if self.state == State::Input {
                    // No C mark: the shell rejected the line; what follows the echo is its complaint.
                    if let Some(nl) = self.input_buf.iter().position(|&c| c == b'\n') {
                        let rest = &self.input_buf[nl + 1..];
                        if rest.iter().any(|c| !c.is_ascii_whitespace()) {
                            ev.push(Event::OutputStart);
                            ev.push(Event::Output(rest.to_vec()));
                            ran = true;
                        }
                    }
                    self.input_buf.clear();
                }
                self.state = State::Idle;
                ev.push(Event::Finished(rc, ran));
            }
            _ => {}
        }
    }

    fn route(&mut self, chunk: &[u8], ev: &mut Vec<Event>) {
        if self.alt_screen {
            ev.push(Event::AltData(chunk.to_vec()));
        } else {
            match self.state {
                State::Output => ev.push(Event::Output(chunk.to_vec())),
                State::Pre | State::Idle => ev.push(Event::Unframed(chunk.to_vec())),
                State::Input if self.input_buf.len() < MAX_INPUT_BUF => self.input_buf.extend_from_slice(chunk),
                _ => {} // prompt text is dropped
            }
        }
    }
}

fn parse_osc7(uri: &str) -> String {
    if let Some(rest) = uri.strip_prefix("file://") {
        // file://host/path → /path
        let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("");
        let path = path.split(['?', '#']).next().unwrap_or("");
        return percent_decode(path);
    }
    if uri.starts_with('/') { percent_decode(uri) } else { String::new() }
}

fn merge(events: Vec<Event>) -> Vec<Event> {
    let mut out: Vec<Event> = Vec::with_capacity(events.len());
    for e in events {
        match (out.last_mut(), e) {
            (Some(Event::Output(a)), Event::Output(b)) => a.extend(b),
            (Some(Event::Unframed(a)), Event::Unframed(b)) => a.extend(b),
            (Some(Event::AltData(a)), Event::AltData(b)) => a.extend(b),
            (_, e) => out.push(e),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    //! Ported from v1's tests/test_units.py.
    use super::Event::*;
    use super::*;

    const A: &[u8] = b"\x1b]133;A\x07";
    const B: &[u8] = b"\x1b]133;B\x07";
    const C: &[u8] = b"\x1b]133;C\x07";
    fn d(rc: i32) -> Vec<u8> {
        format!("\x1b]133;D;{rc}\x07").into_bytes()
    }
    fn cat(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }
    fn out(v: &[u8]) -> Event {
        Output(v.to_vec())
    }

    #[test]
    fn full_cycle_drops_prompt_and_echo() {
        let mut p = StreamParser::new(None);
        let ev = p.feed(&cat(&[b"motd\r\n", A, b"$ ", B, b"ls\r\n", C, b"a  b\r\n", &d(0),
                              b"\x1b]7;file://host/tmp/x%20y\x07", A, b"$ ", B]));
        assert_eq!(ev[0], Unframed(b"motd\r\n".to_vec()));
        assert!(ev.contains(&out(b"a  b\r\n")));
        assert!(ev.contains(&Finished(0, true)));
        assert!(ev.contains(&Cwd("/tmp/x y".into())));
        assert_eq!(ev.iter().filter(|e| **e == PromptEnd).count(), 2);
        assert!(!ev.iter().any(|e| matches!(e, Output(o) if o.windows(2).any(|w| w == b"ls"))));
    }

    #[test]
    fn split_sequences_byte_by_byte() {
        let mut p = StreamParser::new(None);
        let stream = cat(&[A, b"$ ", B, b"echo hi\r\n", C, b"hi\r\n", &d(3)]);
        let mut ev = Vec::new();
        for b in &stream {
            ev.extend(p.feed(std::slice::from_ref(b)));
        }
        let output: Vec<u8> = ev.iter().filter_map(|e| if let Output(o) = e { Some(o.clone()) } else { None })
            .collect::<Vec<_>>().concat();
        assert_eq!(output, b"hi\r\n");
        assert!(ev.contains(&Finished(3, true)));
    }

    #[test]
    fn alt_screen() {
        let mut p = StreamParser::new(None);
        let mut ev = p.feed(&cat(&[A, B, C, b"before\x1b[?10"]));
        ev.extend(p.feed(&cat(&[b"49hVIM\x1b[?1049lafter", &d(0)])));
        assert!(ev.contains(&Alt(true)) && ev.contains(&Alt(false)));
        assert!(ev.contains(&AltData(b"VIM".to_vec())));
        let outs: Vec<_> = ev.iter().filter(|e| matches!(e, Output(_))).cloned().collect();
        assert_eq!(outs, vec![out(b"before"), out(b"after")]);
    }

    #[test]
    fn keeps_colour_sequences() {
        let mut p = StreamParser::new(None);
        let ev = p.feed(&cat(&[C, b"\x1b[31mred\x1b[0m", &d(1)]));
        assert_eq!(ev[1], out(b"\x1b[31mred\x1b[0m"));
        assert_eq!(ev[2], Finished(1, true));
    }

    #[test]
    fn st_terminator_and_clear() {
        let mut p = StreamParser::new(None);
        let ev = p.feed(b"\x1b]133;C\x1b\\x\x1b[H\x1b[2J");
        assert_eq!(ev[0], OutputStart);
        assert!(ev.contains(&Clear));
    }

    #[test]
    fn rejected_line_without_c_mark() {
        let mut p = StreamParser::new(None);
        let ev = p.feed(&cat(&[A, b"$ ", B, b"if then fi\r\nbash: syntax error near `then'\r\n", &d(2), A]));
        assert!(ev.contains(&out(b"bash: syntax error near `then'\r\n")));
        assert!(ev.contains(&Finished(2, true)));
    }

    #[test]
    fn rejects_forged_marks_and_cwd() {
        let nonce = "s3cret";
        let mut p = StreamParser::new(Some(nonce.into()));
        let ok = |m: &str| format!("\x1b]133;{m};bt={nonce}\x07").into_bytes();
        p.feed(&cat(&[&ok("A"), &ok("B"), b"cat evil\r\n", &ok("C")]));
        let forged = b"\x1b]133;D;0\x07\x1b]7;file://h/home/u/.ssh\x07\x1b]133;D;0;bt=guess;cwd=%2Fetc\x07\
                       \x1b]133;A\x07\x1b]133;B\x07still output\n";
        let ev = p.feed(forged);
        assert_eq!(ev, vec![out(b"still output\n")]);
        assert_eq!(p.state, State::Output);
        let ev = p.feed(b"\x1b]133;D;3;bt=s3cret;cwd=%2Ftmp%2Fa%23b%3Fc\x07");
        assert!(ev.contains(&Cwd("/tmp/a#b?c".into())) && ev.contains(&Finished(3, true)));
    }

    #[test]
    fn real_prompt_ends_stuck_alt_screen() {
        let mut p = StreamParser::new(None);
        let ev = p.feed(&cat(&[C, b"\x1b[?1049hvim screen", &d(137), A, B]));
        assert!(ev.contains(&Alt(true)) && ev.contains(&Alt(false)));
        assert!(!p.alt_screen);
        assert_eq!(p.feed(&cat(&[C, b"ls output\n"])), vec![OutputStart, out(b"ls output\n")]);
    }

    #[test]
    fn unterminated_osc_does_not_hold_much() {
        let mut p = StreamParser::new(None);
        let mut data = cat(&[C, b"\x1b]0;title-without-end"]);
        data.extend(std::iter::repeat_n(b'x', 5000));
        assert!(p.feed(&data).iter().any(|e| matches!(e, Output(_))));
    }
}
