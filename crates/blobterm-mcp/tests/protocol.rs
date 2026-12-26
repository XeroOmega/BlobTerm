//! Ported from v1's tests/test_ai.py (protocol basics, bad input) + a full roundtrip.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use blobterm_bridge::{Bridge, BridgeEvent, client::Client};
use blobterm_mcp::Server;
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Write for Out {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Out {
    fn replies(&self) -> Vec<Value> {
        let text = String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned();
        let complete = &text[..text.rfind('\n').map_or(0, |i| i + 1)];
        complete.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
    fn reply(&self, id: i64, secs: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(r) = self.replies().into_iter().find(|r| r["id"] == id) {
                return r;
            }
            assert!(Instant::now() < deadline, "no reply {id}: {:?}", self.replies());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

const TOKEN: &str = "abababababababababababababababababababababababababababababababab";

#[test]
fn protocol_basics() {
    let out = Out::default();
    let m = Arc::new(Server::new(Client::new(9, Some(TOKEN.into())), Box::new(out.clone())));
    let input = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "opencode", "version": "2.6"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "server/discover"}),
    ]
    .map(|v| v.to_string())
    .join("\n");
    m.serve(input.as_bytes());
    let r = out.replies();
    assert_eq!(r.iter().map(|x| x["id"].as_i64().unwrap()).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(r[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(r[0]["result"]["instructions"].as_str().unwrap().contains("sandbox"));
    let names: Vec<_> = r[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    for n in ["run", "write_file", "read_blob", "status", "interrupt", "wait", "read_blobs"] {
        assert!(names.contains(&n));
    }
    assert_eq!(r[2]["error"]["code"], -32601);
    assert_eq!(m.client_name(), "opencode 2.6");
}

#[test]
fn survives_bad_input() {
    let out = Out::default();
    let m = Arc::new(Server::new(Client::new(9, Some(TOKEN.into())), Box::new(out.clone())));
    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":"x"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run","arguments":"str"}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run","arguments":{"command":"x","timeout_seconds":"abc"}}}"#,
        "not json",
        r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"evil","arguments":{}}}"#,
        r#"[{"jsonrpc":"2.0","id":6,"method":"ping"}, 7, null]"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"status","arguments":{},"_meta":"x"}}"#,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"status"}}"#,
    ]
    .join("\n");
    m.serve(input.as_bytes());
    assert_eq!(out.reply(1, 5)["error"]["code"], -32602);
    assert_eq!(out.reply(2, 5)["error"]["code"], -32602);
    let r3 = out.reply(3, 5);
    assert!(r3["result"]["isError"].as_bool().unwrap() && r3["result"]["content"][0]["text"].as_str().unwrap().contains("integer"));
    assert_eq!(out.reply(4, 5)["result"], json!({}));
    assert_eq!(out.reply(5, 5)["error"]["code"], -32602);
    assert_eq!(out.reply(6, 5)["result"], json!({}));
    assert_eq!(out.reply(8, 5)["error"]["code"], -32602);
    let r9 = out.reply(9, 10); // no BlobTerm on port 9: a clean error, not a crash
    assert!(r9["result"]["content"][0]["text"].as_str().unwrap().contains("not running"), "{r9}");
    assert!(out.replies().iter().any(|r| r["error"]["code"] == -32700));
}

#[test]
fn roundtrip_open_run_and_ended_session() {
    let (bridge, rx) = Bridge::start(0, TOKEN.into()).unwrap();
    let fake = std::thread::spawn(move || {
        let mut ops = Vec::new();
        while let Ok(BridgeEvent::Ai(req)) = rx.recv_timeout(Duration::from_secs(5)) {
            ops.push((req.op.clone(), req.data.get("agent").cloned(), req.data.get("session").cloned()));
            let answer = match req.op.as_str() {
                "open" => json!({"session": "ai-1"}),
                "run" if ops.iter().filter(|o| o.0 == "run").count() == 1 => {
                    json!({"blob_id": "b1", "exit_code": 0, "duration_s": 0.1, "cwd": "/w", "output": "hi\n"})
                }
                _ => json!({"error": "this session was ended by the user"}),
            };
            req.answer(answer);
        }
        ops
    });
    let out = Out::default();
    let m = Arc::new(Server::new(Client::new(bridge.port(), Some(TOKEN.into())), Box::new(out.clone())));
    let meta = json!({"ai.opencode/sessionID": "ses_1"});
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "run", "arguments": {"command": "echo hi", "agent": "build · test"}, "_meta": meta}}),
    ]
    .map(|v| v.to_string())
    .join("\n");
    m.serve(lines.as_bytes());
    let r = out.reply(1, 10);
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("exit code 0") && text.contains("blob_id: b1") && text.ends_with("hi"), "{text}");
    m.serve(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "run", "arguments": {"command": "x"}, "_meta": meta}}).to_string().as_bytes());
    let r = out.reply(2, 10);
    assert!(r["result"]["isError"].as_bool().unwrap());
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("Don't retry"));
    drop(bridge);
    let ops = fake.join().unwrap();
    assert_eq!(ops[0].0, "open");
    assert_eq!(ops[0].1, Some(json!("build · test")));
    assert_eq!(ops[1], ("run".into(), None, Some(json!("ai-1"))));
}
