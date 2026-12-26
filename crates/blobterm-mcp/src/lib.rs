//! MCP server that lets AI agents (OpenCode, …) use BlobTerm.
//!
//! OpenCode starts it over stdio (`blobterm --mcp`). It forwards tool calls to
//! the running BlobTerm through the authenticated localhost bridge. Every
//! OpenCode session gets its own AI session in BlobTerm: a sandboxed shell
//! confined to a work dir the user approves (default: the directory OpenCode
//! runs the server in, or `$BLOBTERM_WORKDIR`). The agent sees only its own blobs.

pub mod setup;

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use blobterm_bridge::client::{BridgeError, Client};
use serde_json::{Map, Value, json};

pub const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const INSTRUCTIONS: &str = "\
BlobTerm gives you a real shell, shown live to the user as \"blobs\" in their terminal.
- Use blobterm `run` for every shell command. Commands run in a bubblewrap sandbox:
  only your work directory (see `status`) is visible and writable inside the home directory;
  system directories are read-only; anything written elsewhere is discarded.
  Network access is OFF unless the user turns it on in BlobTerm – don't try to bypass it.
- Use `write_file` to create or replace files (paths relative to the work directory).
- git is read-only for you (status/diff/log work); .git and OpenCode config files are locked.
- Debuggers that trace processes (strace, gdb attach) are blocked in the sandbox.
- Long commands: `run` returns after timeout_seconds with running=true; then call `wait`.
- `read_blobs` / `read_blob` show your earlier commands and their full output. You can only see your own blobs.
- Pass `agent` (your agent name and model, e.g. \"build · claude-opus-5-5\") on your first call so the
  user's history shows who ran each command.
";

pub fn tools() -> Value {
    let agent = json!({"type": "string", "description": "Your agent name and model, shown to the user and kept in BlobTerm's AI history."});
    let timeout = json!({"type": "integer", "minimum": 1, "maximum": 1800, "default": 120,
                         "description": "Return after this long even if still running (it keeps running)."});
    json!([
        {"name": "run", "description": "Run a shell command (or a multi-line bash script) in your sandboxed BlobTerm session and return its exit code and output.",
         "inputSchema": {"type": "object", "properties": {"command": {"type": "string", "description": "Shell command or multi-line bash script."},
                         "timeout_seconds": timeout, "agent": agent}, "required": ["command"]}},
        {"name": "wait", "description": "Wait for a still-running blob to finish and return its output.",
         "inputSchema": {"type": "object", "properties": {"blob_id": {"type": "string"},
                         "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 1800, "default": 120}, "agent": agent}, "required": ["blob_id"]}},
        {"name": "write_file", "description": "Create or overwrite a text file inside your work directory.",
         "inputSchema": {"type": "object", "properties": {"path": {"type": "string", "description": "Path relative to the work directory."},
                         "content": {"type": "string"}, "agent": agent}, "required": ["path", "content"]}},
        {"name": "read_blobs", "description": "List your most recent blobs (commands with exit codes).",
         "inputSchema": {"type": "object", "properties": {"last": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10}, "agent": agent}}},
        {"name": "read_blob", "description": "Read the full output of one of your blobs (paged by character offset).",
         "inputSchema": {"type": "object", "properties": {"blob_id": {"type": "string"}, "offset": {"type": "integer", "minimum": 0, "default": 0}, "agent": agent}, "required": ["blob_id"]}},
        {"name": "status", "description": "Show your session: work directory, current directory, network on/off, running blob.",
         "inputSchema": {"type": "object", "properties": {"agent": agent}}},
        {"name": "interrupt", "description": "Send Ctrl+C to your running command.",
         "inputSchema": {"type": "object", "properties": {"agent": agent}}},
    ])
}

const TOOL_NAMES: [&str; 7] = ["run", "wait", "write_file", "read_blobs", "read_blob", "status", "interrupt"];

type Out = Arc<Mutex<Box<dyn Write + Send>>>;

#[derive(Default)]
struct Sessions {
    ids: HashMap<String, String>,
    labels: HashMap<String, String>,
    open_locks: HashMap<String, Arc<Mutex<()>>>,
}

pub struct Server {
    client: Client,
    out: Out,
    sessions: Arc<Mutex<Sessions>>,
    client_name: Arc<Mutex<String>>,
    instance: String,
    workdir: String,
    default_agent: String,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Truncate to `n` characters.
fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

impl Server {
    pub fn new(client: Client, out: Box<dyn Write + Send>) -> Server {
        let workdir = std::env::var("BLOBTERM_WORKDIR")
            .ok()
            .filter(|w| !w.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .map(|p| std::path::absolute(&p).unwrap_or(p).to_string_lossy().into_owned())
            .unwrap_or_default();
        Server {
            client,
            out: Arc::new(Mutex::new(out)),
            sessions: Arc::default(),
            client_name: Arc::new(Mutex::new("AI".into())),
            instance: blobterm_bridge::auth::random_hex(4),
            workdir,
            default_agent: std::env::var("BLOBTERM_AGENT").unwrap_or_default(),
        }
    }

    pub fn client_name(&self) -> String {
        lock(&self.client_name).clone()
    }

    fn send(out: &Out, msg: Value) {
        let line = format!("{msg}\n"); // one write per message: never interleaved
        let mut o = lock(out);
        let _ = o.write_all(line.as_bytes());
        let _ = o.flush();
    }

    fn reply_err(&self, id: &Value, code: i64, message: &str) {
        Self::send(&self.out, json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
    }

    /// Read JSON-RPC lines until EOF. Tool calls run on their own threads.
    pub fn serve(self: &Arc<Self>, input: impl BufRead) {
        for line in input.lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(line) else {
                self.reply_err(&Value::Null, -32700, "parse error");
                continue;
            };
            let items = match msg {
                Value::Array(a) => a,
                other => vec![other],
            };
            for item in items {
                if let Value::Object(m) = item {
                    self.dispatch(m);
                }
            }
        }
    }

    pub fn dispatch(self: &Arc<Self>, msg: Map<String, Value>) {
        let Some(method) = msg.get("method").and_then(Value::as_str) else { return }; // a response
        let id = msg.get("id").cloned().filter(|i| !i.is_null());
        let params = match msg.get("params") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(p)) => p.clone(),
            Some(_) => {
                if let Some(id) = &id {
                    self.reply_err(id, -32602, "params must be an object");
                }
                return;
            }
        };
        if method == "tools/call" {
            if let Some(id) = id {
                let me = self.clone();
                std::thread::spawn(move || me.call_thread(id, params));
            }
            return;
        }
        let result = match method {
            "initialize" => {
                let info = params.get("clientInfo").and_then(Value::as_object);
                let s = |k: &str| info.and_then(|i| i.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
                let name = Some(s("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "AI".into());
                *lock(&self.client_name) = chars(format!("{name} {}", s("version")).trim(), 80);
                let req = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
                let version = if PROTOCOL_VERSIONS.contains(&req) { req } else { PROTOCOL_VERSIONS[1] };
                Ok(json!({"protocolVersion": version, "capabilities": {"tools": {"listChanged": false}},
                          "serverInfo": {"name": "blobterm", "version": SERVER_VERSION}, "instructions": INSTRUCTIONS}))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            m if m.starts_with("notifications/") => return,
            m => Err(format!("method not found: {m}")),
        };
        if let Some(id) = id {
            match result {
                Ok(r) => Self::send(&self.out, json!({"jsonrpc": "2.0", "id": id, "result": r})),
                Err(e) => self.reply_err(&id, -32601, &e),
            }
        }
    }

    fn call_thread(&self, id: Value, params: Map<String, Value>) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = match params.get("arguments") {
            None | Some(Value::Null) => Some(Map::new()),
            Some(Value::Object(a)) => Some(a.clone()),
            _ => None,
        };
        let meta = match params.get("_meta") {
            None | Some(Value::Null) => Some(Map::new()),
            Some(Value::Object(m)) => Some(m.clone()),
            _ => None,
        };
        let (Some(args), Some(meta), true) = (args, meta, TOOL_NAMES.contains(&name)) else {
            self.reply_err(&id, -32602, &format!("unknown tool or bad arguments: {}", chars(name, 60)));
            return;
        };
        let oc = match meta.get("ai.opencode/sessionID") {
            Some(Value::String(s)) if !s.is_empty() => chars(s, 200),
            Some(v @ Value::Number(_)) => v.to_string(),
            _ => "default".into(),
        };
        let (text, is_error) = match self.call_tool(name, &args, &oc) {
            Ok(t) => (t, false),
            Err(e) => (format!("BlobTerm: {}", e.0), true),
        };
        Self::send(&self.out, json!({"jsonrpc": "2.0", "id": id,
                                     "result": {"content": [{"type": "text", "text": text}], "isError": is_error}}));
    }

    fn session(&self, oc: &str, agent: &str) -> Result<String, BridgeError> {
        let open_lock = {
            let mut s = lock(&self.sessions);
            if !agent.is_empty() {
                s.labels.insert(oc.into(), chars(agent, 60));
            }
            if let Some(id) = s.ids.get(oc) {
                return Ok(id.clone());
            }
            s.open_locks.entry(oc.into()).or_default().clone()
        };
        let _g = lock(&open_lock); // other OpenCode sessions aren't blocked while this one awaits approval
        if let Some(id) = lock(&self.sessions).ids.get(oc) {
            return Ok(id.clone());
        }
        self.client.verify_server()?;
        let label = lock(&self.sessions).labels.get(oc).cloned();
        let label = label.or_else(|| Some(self.default_agent.clone()).filter(|d| !d.is_empty())).unwrap_or_else(|| self.client_name());
        let mut p = Map::new();
        for (k, v) in [("agent", label), ("client", self.client_name()), ("instance", self.instance.clone()),
                       ("opencode_session", oc.to_string()), ("workdir", self.workdir.clone())] {
            p.insert(k.into(), v.into());
        }
        let res = self.client.call("open", &p, Duration::from_secs(960))?;
        if let Some(e) = res.get("error") {
            return Err(BridgeError(e.as_str().unwrap_or("BlobTerm did not open a session").into()));
        }
        let Some(sid) = res.get("session").and_then(Value::as_str) else {
            return Err(BridgeError("BlobTerm did not open a session".into()));
        };
        lock(&self.sessions).ids.insert(oc.into(), sid.into());
        Ok(sid.into())
    }

    pub fn call_tool(&self, name: &str, args: &Map<String, Value>, oc: &str) -> Result<String, BridgeError> {
        let agent = args.get("agent").and_then(Value::as_str).unwrap_or("").to_string();
        let t = match args.get("timeout_seconds") {
            None | Some(Value::Null) => 120,
            Some(v) => v.as_i64().ok_or_else(|| BridgeError("timeout_seconds must be an integer".into()))?,
        };
        let timeout = Duration::from_secs(t.clamp(1, 1800) as u64 + 90);
        let mut res = Map::new();
        for attempt in [1, 2] {
            let sid = self.session(oc, &agent)?;
            let mut p: Map<String, Value> = args.iter().filter(|(k, _)| *k != "agent").map(|(k, v)| (k.clone(), v.clone())).collect();
            p.insert("session".into(), sid.into());
            res = match self.client.call(name, &p, timeout) {
                Ok(r) => r,
                Err(e) => {
                    let mut m = Map::new();
                    m.insert("error".into(), e.0.into());
                    m
                }
            };
            let err = res.get("error").and_then(Value::as_str).unwrap_or("");
            if err.contains("ended by the user") {
                lock(&self.sessions).ids.remove(oc);
                return Err(BridgeError(
                    "the user ended your BlobTerm session. Don't retry unless the user asks you to; a new call will ask them to approve a new session.".into(),
                ));
            }
            if err.contains("unknown or ended session") && attempt == 1 {
                lock(&self.sessions).ids.remove(oc); // BlobTerm restarted: open a new one
                continue;
            }
            break;
        }
        if let Some(e) = res.get("error") {
            return Err(BridgeError(e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string())));
        }
        Ok(format_result(name, &res))
    }
}

pub fn format_result(tool: &str, res: &Map<String, Value>) -> String {
    let s = |k: &str| match res.get(k) {
        Some(Value::String(v)) => v.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    };
    if matches!(tool, "run" | "wait" | "write_file" | "read_blob") && res.contains_key("blob_id") {
        let state = if res.get("running").and_then(Value::as_bool).unwrap_or(false) {
            "still running".to_string()
        } else {
            format!("exit code {}", s("exit_code"))
        };
        let dur = res.get("duration_s").map(|v| v.to_string()).unwrap_or_else(|| "0".into());
        let mut lines = vec![format!("{state}  ({dur} s)   blob_id: {}   cwd: {}", s("blob_id"), s("cwd"))];
        if !s("note").is_empty() {
            lines.push(format!("note: {}", s("note")));
        }
        if tool == "read_blob" && res.get("next_offset").is_some_and(|v| !v.is_null()) {
            lines.push(format!(
                "(showing chars {}–{} of {}; call read_blob with offset={} for more)",
                s("offset"), s("next_offset"), s("total_chars"), s("next_offset")
            ));
        } else if res.get("output_truncated").and_then(Value::as_bool).unwrap_or(false) {
            lines.push("(output truncated – use read_blob to page through all of it)".into());
        }
        lines.push("--- output ---".into());
        let out = s("output");
        let out = out.trim_end_matches('\n');
        lines.push(if out.is_empty() { "(no output)".into() } else { out.into() });
        return lines.join("\n");
    }
    serde_json::to_string_pretty(&Value::Object(res.clone())).unwrap_or_default()
}

/// `blobterm --mcp`
pub fn main() -> i32 {
    let server = Arc::new(Server::new(Client::from_env(), Box::new(std::io::stdout())));
    server.serve(std::io::stdin().lock());
    0
}
