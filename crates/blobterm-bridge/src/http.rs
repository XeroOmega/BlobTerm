//! Minimal, strict HTTP/1.1 (one request per connection).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// A socket reader with one deadline for the whole request: a client sending a byte
/// every few seconds can't hold a connection for long (review 8, L-3).
struct Deadline<'a> {
    s: &'a TcpStream,
    until: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.s.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let mut s = self.s;
        s.read(buf)
    }
}

pub const MAX_HEAD: usize = 16 * 1024;

#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
    pub fn query(&self, key: &str) -> Option<String> {
        let q = self.target.split_once('?')?.1;
        q.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k == key).then(|| v.to_string())
        })
    }
}

pub enum ReadError {
    /// Answer with this status and message, then close.
    Reply(u16, &'static str),
    /// Answer with this status and (owned) message, then close.
    Refused(u16, String),
    Io,
}

/// Read one request within `limit`; the body only if `Content-Length` is within
/// `max_body` and `check` (run on the head alone) has no objection.
pub fn read_request(
    stream: &TcpStream,
    max_body: usize,
    limit: Duration,
    check: impl FnOnce(&Request) -> Option<ReadError>,
) -> Result<Request, ReadError> {
    let src = Deadline { s: stream, until: Instant::now() + limit };
    let mut r = BufReader::new(src.take((MAX_HEAD + max_body + 1) as u64));
    let mut head_len = 0usize;
    let mut line = String::new();
    let mut read_line = |line: &mut String, head_len: &mut usize| -> Result<(), ReadError> {
        line.clear();
        let n = r.by_ref().take((MAX_HEAD - *head_len + 1) as u64).read_line(line).map_err(|_| ReadError::Io)?;
        *head_len += n;
        if n == 0 {
            return Err(ReadError::Io);
        }
        if *head_len > MAX_HEAD || !line.ends_with('\n') {
            return Err(ReadError::Reply(431, "request head too large"));
        }
        Ok(())
    };
    read_line(&mut line, &mut head_len)?;
    let mut parts = line.trim_end().split(' ');
    let (Some(method), Some(target), Some(ver)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ReadError::Reply(400, "bad request line"));
    };
    if !ver.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(ReadError::Reply(400, "bad request line"));
    }
    let (method, target) = (method.to_string(), target.to_string());
    let mut headers = Vec::new();
    loop {
        read_line(&mut line, &mut head_len)?;
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            break;
        }
        let Some((k, v)) = l.split_once(':') else { return Err(ReadError::Reply(400, "bad header")) };
        if headers.len() >= 64 {
            return Err(ReadError::Reply(431, "too many headers"));
        }
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let mut req = Request { method, target, headers, body: Vec::new() };
    if req.header("Transfer-Encoding").is_some() {
        return Err(ReadError::Reply(411, "chunked bodies are not supported"));
    }
    if let Some(e) = check(&req) {
        return Err(e);
    }
    if req.method == "POST" {
        let len: i64 = match req.header("Content-Length").map(|v| v.parse::<i64>()) {
            Some(Ok(n)) => n,
            _ => -1,
        };
        if len > max_body as i64 {
            return Err(ReadError::Reply(413, "bad or missing body"));
        }
        if len <= 0 {
            return Err(ReadError::Reply(400, "bad or missing body"));
        }
        let mut body = vec![0u8; len as usize];
        r.read_exact(&mut body).map_err(|_| ReadError::Io)?;
        req.body = body;
    }
    Ok(req)
}

/// Close after an early answer: unread request bytes would make the kernel reset the
/// connection and the client could lose the answer. Drain a little (bounded), then close.
pub fn close_gently(stream: &TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut d = Deadline { s: stream, until: Instant::now() + Duration::from_secs(2) };
    let _ = io::copy(&mut d.by_ref().take(1 << 20), &mut io::sink());
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

pub fn write_response(mut w: &TcpStream, status: u16, extra: &[(String, String)], body: Option<&[u8]>) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\nServer: BlobTermBridge/2\r\nCache-Control: no-store\r\nConnection: close\r\n", reason(status));
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.map_or(0, <[u8]>::len)));
    w.write_all(head.as_bytes())?;
    if let Some(b) = body {
        w.write_all(b)?;
    }
    w.flush()
}
