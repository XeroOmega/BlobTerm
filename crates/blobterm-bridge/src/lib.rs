//! Localhost bridge for the "Send to BlobTerm" browser extensions and AI agents.
//!
//! Endpoints (`127.0.0.1:47321` only):
//!
//! * `OPTIONS *` – CORS preflight (only for extension origins)
//! * `GET /health[?challenge=<hex>]` – `{"status":"ok","app":"BlobTerm"[,"proof":…]}`
//! * `POST /send` – `{"code": "...", "action": "load" | "run" | "save_file"}` (browser)
//! * `POST /ai/<op>` – AI agent operations (via the MCP server)
//!
//! Every POST is signed with the pairing token (`~/.config/blobterm/bridge-token`):
//! `X-BlobTerm-Signature = HMAC(token, "blobterm-send:" | "blobterm-ai/<op>:" + time + ":" + body)`,
//! `X-BlobTerm-Time` within ±120 s, replays refused. `/health?challenge` proves this
//! is the user's BlobTerm. `Host` must be `127.0.0.1:<port>`/`localhost:<port>`
//! (DNS rebinding), `Origin` absent or a browser-extension origin, and every
//! request needs `X-BlobTerm-Client` (so web-page `<img>`/form requests fail).

pub mod auth;
pub mod client;
mod http;

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub use auth::{load_or_create_token, request_signature, server_proof};

pub const DEFAULT_PORT: u16 = 47321;
pub const ACTIONS: [&str; 3] = ["load", "run", "save_file"];
pub const AI_OPS: [&str; 8] = ["open", "run", "wait", "write_file", "read_blob", "read_blobs", "status", "interrupt"];
pub const CLIENT_HEADER: &str = "X-BlobTerm-Client";
pub const TIME_HEADER: &str = "X-BlobTerm-Time";
pub const SIGNATURE_HEADER: &str = "X-BlobTerm-Signature";
/// On replies to authenticated `/ai/*` requests: proves the reply comes from the
/// user's BlobTerm and belongs to that request (review 8, L-2).
pub const RESPONSE_HEADER: &str = "X-BlobTerm-Response";
pub const MAX_BODY: usize = 8 * 1024 * 1024;
pub const MAX_CLOCK_SKEW: i64 = 120;
/// Long-polling AI requests waiting at once.
pub const MAX_AI_WAITING: usize = 64;
const MAX_CONNECTIONS: usize = 128;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(15);
/// The whole request (head and body) must arrive within this.
const REQUEST_DEADLINE: Duration = Duration::from_secs(20);

/// What the bridge hands to the app (on the app's own thread, via the receiver).
#[derive(Debug)]
pub enum BridgeEvent {
    /// Browser extension: code and action.
    Payload { code: String, action: String },
    /// AI operation; answer through `reply` (fails if the request already expired).
    Ai(AiRequest),
}

#[derive(Debug)]
pub struct AiRequest {
    pub op: String,
    pub data: serde_json::Map<String, Value>,
    pub reply: SyncSender<Value>,
}

impl AiRequest {
    /// Send the answer; `false` if the HTTP side gave up already.
    pub fn answer(&self, v: Value) -> bool {
        self.reply.try_send(v).is_ok()
    }
}

pub fn origin_allowed(origin: Option<&str>) -> bool {
    match origin {
        None | Some("") => true,
        Some(o) => o.starts_with("moz-extension://") || o.starts_with("chrome-extension://"),
    }
}

struct Shared {
    token: String,
    port: u16,
    seen: Mutex<HashMap<String, i64>>,
    ai_waiting: AtomicUsize,
    connections: AtomicUsize,
    events: SyncSender<BridgeEvent>,
    stop: AtomicBool,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Shared {
    /// `None` if authentic, else a short reason.
    fn check_signature(&self, ts: &str, sig: &str, body: &[u8], scope: &str) -> Option<&'static str> {
        if ts.is_empty() || sig.is_empty() {
            return Some("not paired: open the extension options and paste the BlobTerm pairing code");
        }
        let Ok(t) = ts.parse::<i64>() else { return Some("bad timestamp") };
        let now = now();
        if (now - t).abs() > MAX_CLOCK_SKEW {
            return Some("request expired (check the system clock)");
        }
        let expected = request_signature(&self.token, ts, body, scope);
        if !auth::ct_eq(expected.as_bytes(), sig.to_ascii_lowercase().as_bytes()) {
            return Some("bad signature: the pairing code in the extension doesn't match");
        }
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, exp| *exp >= now);
        if seen.contains_key(&expected) {
            return Some("replayed request");
        }
        seen.insert(expected, now + 2 * MAX_CLOCK_SKEW);
        None
    }
}

/// The running bridge; dropping it stops listening.
pub struct Bridge {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    addr: SocketAddr,
}

impl Bridge {
    /// Listen on `127.0.0.1:port` (0 = any free port). Events arrive on the receiver.
    pub fn start(port: u16, token: String) -> std::io::Result<(Bridge, Receiver<BridgeEvent>)> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let addr = listener.local_addr()?;
        let (tx, rx) = sync_channel(256);
        let shared = Arc::new(Shared {
            token,
            port: addr.port(),
            seen: Mutex::new(HashMap::new()),
            ai_waiting: AtomicUsize::new(0),
            connections: AtomicUsize::new(0),
            events: tx,
            stop: AtomicBool::new(false),
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new().name("bridge".into()).spawn(move || {
            for conn in listener.incoming() {
                if s.stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = conn else { continue };
                if s.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    s.connections.fetch_sub(1, Ordering::SeqCst);
                    continue; // dropped: too many at once
                }
                let s2 = s.clone();
                let spawned = std::thread::Builder::new().name("bridge-conn".into()).spawn(move || {
                    handle(&s2, stream);
                    s2.connections.fetch_sub(1, Ordering::SeqCst);
                });
                if spawned.is_err() {
                    s.connections.fetch_sub(1, Ordering::SeqCst);
                }
            }
        })?;
        Ok((Bridge { shared, thread: Some(thread), addr }, rx))
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn token(&self) -> &str {
        &self.shared.token
    }

    pub fn stop(&mut self) {
        if let Some(t) = self.thread.take() {
            self.shared.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1)); // wake accept()
            let _ = t.join();
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

fn cors(req: &http::Request) -> Vec<(String, String)> {
    match req.header("Origin") {
        Some(o) if !o.is_empty() && origin_allowed(Some(o)) => vec![
            ("Access-Control-Allow-Origin".into(), o.into()),
            ("Vary".into(), "Origin".into()),
            ("Access-Control-Allow-Methods".into(), "GET, POST, OPTIONS".into()),
            ("Access-Control-Allow-Headers".into(), format!("Content-Type, {CLIENT_HEADER}, {TIME_HEADER}, {SIGNATURE_HEADER}")),
            ("Access-Control-Max-Age".into(), "600".into()),
        ],
        _ => Vec::new(),
    }
}

fn handle(s: &Shared, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
    let pre = |req: &http::Request| head_problem(s, req).map(|(c, m)| http::ReadError::Refused(c, m));
    let req = match http::read_request(&stream, MAX_BODY, REQUEST_DEADLINE, pre) {
        Ok(r) => r,
        Err(http::ReadError::Reply(code, msg)) => {
            let _ = http::write_response(&stream, code, &[], Some(json!({ "error": msg }).to_string().as_bytes()));
            http::close_gently(&stream);
            return;
        }
        Err(http::ReadError::Refused(code, msg)) => {
            let _ = http::write_response(&stream, code, &[], Some(json!({ "error": msg }).to_string().as_bytes()));
            http::close_gently(&stream);
            return;
        }
        Err(http::ReadError::Io) => return,
    };
    let authed = std::cell::Cell::new(false);
    let (status, body) = route(s, &req, &authed);
    let body = body.map(|v| v.to_string().into_bytes());
    let mut headers = cors(&req);
    if authed.get() && req.path().starts_with("/ai/") {
        let sig = auth::response_signature(&s.token, req.header(SIGNATURE_HEADER).unwrap_or(""), body.as_deref().unwrap_or(b""));
        headers.push((RESPONSE_HEADER.into(), sig));
    }
    let _ = http::write_response(&stream, status, &headers, body.as_deref());
}

fn err(status: u16, msg: impl Into<String>) -> (u16, Option<Value>) {
    (status, Some(json!({ "error": msg.into() })))
}

/// What can be refused from the request head alone, before any body byte is read
/// (review 8, L-3): wrong Host/Origin, no client header, unknown path, unsigned POST.
fn head_problem(s: &Shared, req: &http::Request) -> Option<(u16, String)> {
    let host = req.header("Host").unwrap_or("").trim().to_ascii_lowercase();
    if host != format!("127.0.0.1:{}", s.port) && host != format!("localhost:{}", s.port) {
        return Some((403, "bad host".into()));
    }
    if !origin_allowed(req.header("Origin")) {
        return Some((403, "origin not allowed".into()));
    }
    if req.method == "OPTIONS" {
        return None;
    }
    if req.header(CLIENT_HEADER).is_none_or(str::is_empty) {
        return Some((403, format!("missing {CLIENT_HEADER} header")));
    }
    if req.method == "POST" {
        let path = req.path();
        if path != "/send" && !path.strip_prefix("/ai/").is_some_and(|op| AI_OPS.contains(&op)) {
            return Some((404, "not found".into()));
        }
        if req.header(TIME_HEADER).is_none_or(str::is_empty) || req.header(SIGNATURE_HEADER).is_none_or(str::is_empty) {
            return Some((401, "missing signature".into()));
        }
    }
    None
}

fn route(s: &Shared, req: &http::Request, authed: &std::cell::Cell<bool>) -> (u16, Option<Value>) {
    if let Some((code, msg)) = head_problem(s, req) {
        return err(code, msg);
    }
    if req.method == "OPTIONS" {
        return (204, None);
    }
    match req.method.as_str() {
        "GET" => {
            if req.path() != "/health" {
                return err(404, "not found");
            }
            let mut reply = json!({"status": "ok", "app": "BlobTerm"});
            if let Some(ch) = req.query("challenge").filter(|c| !c.is_empty()) {
                if !auth::is_hex(&ch, 16, 128) {
                    return err(400, "challenge must be 16-128 hex characters");
                }
                reply["proof"] = server_proof(&s.token, &ch).into();
            }
            (200, Some(reply))
        }
        "POST" => post(s, req, authed),
        _ => err(405, "method not allowed"),
    }
}

fn post(s: &Shared, req: &http::Request, authed: &std::cell::Cell<bool>) -> (u16, Option<Value>) {
    let path = req.path();
    let ai_op = path.strip_prefix("/ai/");
    if path != "/send" && !ai_op.is_some_and(|op| AI_OPS.contains(&op)) {
        return err(404, "not found");
    }
    let scope = match ai_op {
        Some(op) => format!("ai/{op}"),
        None => "send".into(),
    };
    if let Some(problem) =
        s.check_signature(req.header(TIME_HEADER).unwrap_or(""), req.header(SIGNATURE_HEADER).unwrap_or(""), &req.body, &scope)
    {
        return err(401, problem);
    }
    authed.set(true);
    let Ok(data) = serde_json::from_slice::<Value>(&req.body) else { return err(400, "body must be JSON") };
    if let Some(op) = ai_op {
        let Value::Object(map) = data else { return err(400, "body must be a JSON object") };
        return ai(s, op, map);
    }
    let code = data.get("code").and_then(Value::as_str).unwrap_or("");
    let action = match data.get("action") {
        None => "load",
        Some(a) => a.as_str().unwrap_or(""),
    };
    if !data.is_object() || code.trim().is_empty() {
        return err(400, "'code' must be a non-empty string");
    }
    if !ACTIONS.contains(&action) {
        return err(400, format!("'action' must be one of {}", ACTIONS.join(", ")));
    }
    if s.events.try_send(BridgeEvent::Payload { code: code.into(), action: action.into() }).is_err() {
        return err(503, "BlobTerm is busy");
    }
    (200, Some(json!({"status": "ok", "action": action, "chars": code.chars().count()})))
}

fn ai(s: &Shared, op: &str, data: serde_json::Map<String, Value>) -> (u16, Option<Value>) {
    let limit = match op {
        "open" => 900.0, // the user may take a while to approve the work dir
        "run" | "wait" | "write_file" => match data.get("timeout_seconds") {
            None | Some(Value::Null) => 150.0,
            Some(v) => match v.as_i64() {
                Some(t) => t.clamp(1, 1800) as f64 + 30.0,
                None => return err(400, "timeout_seconds must be an integer"),
            },
        },
        _ => 30.0,
    };
    if s.ai_waiting.fetch_add(1, Ordering::SeqCst) >= MAX_AI_WAITING {
        s.ai_waiting.fetch_sub(1, Ordering::SeqCst);
        return err(503, "too many AI requests waiting");
    }
    let (tx, rx) = sync_channel(1);
    let sent = s.events.try_send(BridgeEvent::Ai(AiRequest { op: op.into(), data, reply: tx }));
    let deadline = Instant::now() + Duration::from_secs_f64(limit);
    let res = match sent {
        Err(_) => err(503, "BlobTerm is busy"),
        Ok(()) => loop {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(v) => break (200, Some(v)),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break err(503, "BlobTerm dropped the request"),
                Err(_) if s.stop.load(Ordering::SeqCst) => break err(503, "BlobTerm is closing"),
                Err(_) if Instant::now() >= deadline => break err(504, "BlobTerm did not answer in time"),
                Err(_) => {}
            }
        },
    };
    s.ai_waiting.fetch_sub(1, Ordering::SeqCst);
    res
}
