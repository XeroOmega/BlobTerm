//! Bridge client (used by the MCP server).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::auth;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeError(pub String);

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BridgeError {}

fn not_running() -> BridgeError {
    BridgeError("BlobTerm is not running – ask the user to start BlobTerm".into())
}

#[derive(Debug, Clone)]
pub struct Client {
    host: String,
    port: u16,
    token: Option<String>,
    token_path: PathBuf,
}

impl Client {
    /// `$BLOBTERM_BRIDGE_URL` (`http://127.0.0.1:<port>`) or the default port.
    pub fn from_env() -> Client {
        let url = std::env::var("BLOBTERM_BRIDGE_URL").unwrap_or_default();
        let (host, port) = url
            .strip_prefix("http://")
            .and_then(|r| r.trim_end_matches('/').rsplit_once(':'))
            .and_then(|(h, p)| Some((h.to_string(), p.parse().ok()?)))
            .unwrap_or_else(|| ("127.0.0.1".into(), crate::DEFAULT_PORT));
        Client { host, port, token: None, token_path: auth::default_token_path() }
    }

    pub fn new(port: u16, token: Option<String>) -> Client {
        Client { host: "127.0.0.1".into(), port, token, token_path: auth::default_token_path() }
    }

    fn token(&self) -> Result<String, BridgeError> {
        self.token
            .clone()
            .or_else(|| auth::read_token(&self.token_path))
            .ok_or_else(|| BridgeError("BlobTerm isn't set up yet: start BlobTerm once so it creates its pairing token".into()))
    }

    fn addr(&self) -> Result<SocketAddr, BridgeError> {
        (self.host.as_str(), self.port).to_socket_addrs().ok().and_then(|mut a| a.next()).ok_or_else(not_running)
    }

    /// `(status, X-BlobTerm-Response header, body)`.
    fn request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, String)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<(u16, Option<String>, Vec<u8>), BridgeError> {
        let addr = self.addr()?;
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|_| not_running())?;
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
        let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n", self.host, self.port);
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        s.write_all(head.as_bytes()).and_then(|_| s.write_all(body)).map_err(|_| not_running())?;
        const MAX_REPLY: usize = 64 * 1024 * 1024;
        let mut r = BufReader::new(s.take(MAX_REPLY as u64 + 64 * 1024));
        let mut line = String::new();
        r.read_line(&mut line).map_err(|_| BridgeError("BlobTerm did not answer in time".into()))?;
        let status: u16 = line.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| BridgeError("BlobTerm sent an unreadable reply".into()))?;
        let mut len = None;
        let mut resp_sig = None;
        loop {
            line.clear();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse::<usize>().ok();
                } else if k.eq_ignore_ascii_case(crate::RESPONSE_HEADER) {
                    resp_sig = Some(v.trim().to_string());
                }
            }
        }
        let mut body = Vec::new();
        match len {
            // a stranger on the port must not make us allocate whatever it claims (review 8, L-2)
            Some(n) if n > MAX_REPLY => return Err(BridgeError("BlobTerm sent an unreadable reply".into())),
            Some(n) => {
                body.resize(n, 0);
                r.read_exact(&mut body).map_err(|_| BridgeError("BlobTerm sent an unreadable reply".into()))?;
            }
            None => {
                let _ = r.read_to_end(&mut body);
            }
        }
        Ok((status, resp_sig, body))
    }

    /// Make sure the program on the port is the user's BlobTerm (knows the token).
    pub fn verify_server(&self) -> Result<(), BridgeError> {
        let token = self.token()?;
        let challenge = auth::random_hex(16);
        let (_, _, body) = self.request(
            "GET",
            &format!("/health?challenge={challenge}"),
            &[("X-BlobTerm-Client", "mcp".into())],
            b"",
            Duration::from_secs(5),
        )?;
        let v: Value = serde_json::from_slice(&body).map_err(|_| not_running())?;
        let proof = v.get("proof").and_then(Value::as_str).unwrap_or("");
        if !auth::ct_eq(proof.as_bytes(), auth::server_proof(&token, &challenge).as_bytes()) {
            return Err(BridgeError("the program on the BlobTerm port is not the user's BlobTerm (pairing check failed)".into()));
        }
        Ok(())
    }

    /// Signed `POST /ai/<op>`; the JSON object reply (also for 4xx/5xx with an `error`).
    pub fn call(&self, op: &str, params: &Map<String, Value>, timeout: Duration) -> Result<Map<String, Value>, BridgeError> {
        let token = self.token()?;
        let mut p = params.clone();
        p.insert("_nonce".into(), auth::random_hex(8).into()); // identical calls stay distinct (replay cache)
        let body = Value::Object(p).to_string().into_bytes();
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0).to_string();
        let sig = auth::request_signature(&token, &ts, &body, &format!("ai/{op}"));
        let headers = [
            ("Content-Type", "application/json".to_string()),
            ("X-BlobTerm-Client", "mcp".into()),
            ("X-BlobTerm-Time", ts),
            ("X-BlobTerm-Signature", sig.clone()),
        ];
        let (status, resp_sig, body) = self.request("POST", &format!("/ai/{op}"), &headers, &body, timeout)?;
        // Only the user's BlobTerm (it knows the token) can sign the reply to this very
        // request; a program that took over the port can't feed the AI fake results.
        let signed = resp_sig.is_some_and(|got| {
            auth::ct_eq(got.as_bytes(), auth::response_signature(&token, &sig, &body).as_bytes())
        });
        if !signed {
            return Err(match status {
                401 => BridgeError("BlobTerm refused the request (401: pairing check failed – is the token current?)".into()),
                _ => BridgeError("the program on the BlobTerm port is not the user's BlobTerm (its reply isn't signed)".into()),
            });
        }
        let v: Value = serde_json::from_slice(&body).map_err(|_| BridgeError("BlobTerm sent an unreadable reply".into()))?;
        match v {
            Value::Object(m) if status == 200 => Ok(m),
            Value::Object(m) => Err(BridgeError(format!(
                "BlobTerm refused ({status}): {}",
                m.get("error").and_then(Value::as_str).unwrap_or("")
            ))),
            _ => Err(BridgeError("BlobTerm sent an unexpected reply".into())),
        }
    }
}
