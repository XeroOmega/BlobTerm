//! Pairing token and request signatures (same scheme as v1).

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use sha2::Sha256;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("OS random generator");
    hex(&b)
}

pub fn is_hex(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// Constant-time comparison.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

pub fn sign(token: &str, message: &[u8]) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("any key length");
    m.update(message);
    hex(&m.finalize().into_bytes())
}

pub fn server_proof(token: &str, challenge: &str) -> String {
    sign(token, format!("blobterm-server:{challenge}").as_bytes())
}

/// Signature of a reply: bound to the request's own signature, so it can't be replayed
/// for another request.
pub fn response_signature(token: &str, request_signature: &str, body: &[u8]) -> String {
    let mut msg = format!("blobterm-response:{request_signature}:").into_bytes();
    msg.extend_from_slice(body);
    sign(token, &msg)
}

/// `scope` is `"send"` (Firefox) or `"ai/<op>"`: a body signed for one endpoint is useless on another.
pub fn request_signature(token: &str, timestamp: &str, body: &[u8], scope: &str) -> String {
    let mut msg = if scope == "send" { b"blobterm-send:".to_vec() } else { format!("blobterm-{scope}:").into_bytes() };
    msg.extend_from_slice(timestamp.as_bytes());
    msg.push(b':');
    msg.extend_from_slice(body);
    sign(token, &msg)
}

pub fn config_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(c) => PathBuf::from(c),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())).join(".config"),
    }
}

pub fn default_token_path() -> PathBuf {
    config_dir().join("blobterm/bridge-token")
}

pub fn read_token(path: &Path) -> Option<String> {
    let t = fs::read_to_string(path).ok()?;
    let t = t.trim();
    is_hex(t, 32, 128).then(|| t.to_string())
}

/// Read the pairing token, creating a new random one (`0600`) if needed.
pub fn load_or_create_token(path: &Path) -> io::Result<String> {
    if let Some(t) = read_token(path) {
        return Ok(t);
    }
    if let Some(d) = path.parent() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
    }
    let token = random_hex(32);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    f.write_all(format!("{token}\n").as_bytes())?;
    fs::rename(&tmp, path)?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors computed with v1 (Python) – the browser extensions use the same scheme.
    #[test]
    fn same_signatures_as_v1() {
        let t = "ab".repeat(32);
        assert_eq!(request_signature(&t, "1700000000", br#"{"code":"ls"}"#, "send"), "7bcb53b1d38b2fdd259614c616a37f87fac96e721a385d95511ae9524911daa0");
        assert_eq!(request_signature(&t, "1700000000", b"{}", "ai/run"), "dfb064436238798b2078d8e299b34116d1b024b8f35efd79bd3840ab6c6b65e7");
        assert_eq!(server_proof(&t, &"0f".repeat(16)), "8bdf0333508840f742bf76091b67479fb5c01834671dcc360a322a2b2e743dad");
    }
}
