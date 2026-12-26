//! `blobterm --setup-opencode`: register the MCP server and the `blobterm` agent.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

pub const AGENT_MD: &str = r#"---
description: Works only through BlobTerm's sandboxed shell, shown live to you as blobs
mode: primary
permissions:
  # Deny everything (own shell, edits, file reads on the host, subagents,
  # other MCP servers, web …), then allow only BlobTerm and asking you.
  # It reads files with `cat` etc. inside the sandbox instead.
  - action: "*"
    resource: "*"
    effect: deny
  - action: blobterm_*
    resource: "*"
    effect: allow
  - action: question
    resource: "*"
    effect: allow
---

You work in the user's BlobTerm terminal. Run every shell command (including
reading files: cat, ls, grep, find) with the blobterm_run tool and create files
with blobterm_write_file; your own shell, file and edit tools are disabled.
Git is read-only for you (status/diff/log work; the user makes commits). Your
commands run in a sandbox that only exposes the project work directory; system
directories are read-only and the network is off unless the user enables it.
Do not try to get around the sandbox.

On your first BlobTerm call pass `agent` as "<your agent name> · <your model>"
so the user's history shows who ran each command.
"#;

/// How OpenCode should start the MCP server.
pub fn mcp_command() -> Vec<String> {
    let exe = std::env::var("APPIMAGE")
        .ok()
        .filter(|a| !a.is_empty())
        .or_else(|| std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "blobterm".into());
    vec![exe, "--mcp".into()]
}

/// Running inside WSL (Windows Subsystem for Linux)?
pub fn in_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some_and(|d| !d.is_empty())
        || Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        || fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|r| r.to_ascii_lowercase().contains("microsoft"))
}

/// For OpenCode running on **Windows**: its config dir (under the Windows user
/// profile, seen from WSL) and the command that starts this BlobTerm's MCP
/// server inside this WSL distro.
pub fn windows_target() -> Result<(PathBuf, Vec<String>), String> {
    if !in_wsl() {
        return Err("--setup-opencode-windows only works inside WSL (run it in your WSL terminal)".into());
    }
    let distro = std::env::var("WSL_DISTRO_NAME").ok().filter(|d| !d.is_empty()).ok_or("WSL_DISTRO_NAME isn't set")?;
    let cmd = ["cmd.exe", "/mnt/c/Windows/System32/cmd.exe"]
        .into_iter()
        .find_map(|c| {
            std::process::Command::new(c)
                .args(["/d", "/c", "echo %USERPROFILE%"])
                .current_dir(if Path::new("/mnt/c").is_dir() { "/mnt/c" } else { "/" }) // no UNC-path warning
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
        })
        .ok_or("can't run cmd.exe (is Windows interop enabled in /etc/wsl.conf?)")?;
    let profile = String::from_utf8_lossy(&cmd.stdout).trim().to_string();
    if profile.is_empty() || profile.contains('%') {
        return Err("can't find your Windows user profile (%USERPROFILE%)".into());
    }
    let out = std::process::Command::new("wslpath")
        .args(["-u", &profile])
        .output()
        .map_err(|e| format!("can't run wslpath: {e}"))?;
    let profile = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    if !out.status.success() || !profile.is_dir() {
        return Err(format!("your Windows profile {} isn't reachable from WSL", profile.display()));
    }
    let [exe, _] = <[String; 2]>::try_from(mcp_command()).map_err(|_| "unexpected MCP command")?;
    let mut command = vec!["wsl.exe".to_string(), "-d".into(), distro, "--exec".into()];
    if exe.ends_with(".AppImage") && !Path::new("/dev/fuse").exists() {
        // WSL often has no FUSE: let the AppImage unpack itself instead of mounting
        command.extend(["/usr/bin/env".into(), "APPIMAGE_EXTRACT_AND_RUN=1".into()]);
    }
    command.extend([exe, "--mcp".into()]);
    Ok((profile.join(".config").join("opencode"), command))
}

pub fn opencode_config_dir() -> PathBuf {
    blobterm_bridge::auth::config_dir().join("opencode")
}

fn timestamp() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Returns human-readable lines describing what was done.
pub fn setup_opencode(config_dir: &Path, command: &[String]) -> std::io::Result<Vec<String>> {
    fs::create_dir_all(config_dir)?;
    let mut done = Vec::new();
    let path = ["opencode.json", "opencode.jsonc"]
        .iter()
        .map(|n| config_dir.join(n))
        .find(|p| p.exists())
        .unwrap_or_else(|| config_dir.join("opencode.json"));
    let server = json!({"type": "local", "command": command, "protocol": "legacy", "codemode": false,
                        "timeout": {"execution": 2_100_000}});
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let parsed: Result<Value, _> =
        if text.trim().is_empty() { Ok(json!({"$schema": "https://opencode.ai/config.json"})) } else { serde_json::from_str(&text) };
    match parsed {
        Err(_) => {
            let snippet = serde_json::to_string_pretty(&json!({"mcp": {"servers": {"blobterm": server}}})).unwrap_or_default();
            done.push(format!("! {} has comments, so it was not changed. Add this to it:\n{snippet}", path.display()));
        }
        Ok(config) => {
            let mut config = match config {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            let mode = if text.is_empty() {
                0o600
            } else {
                let mode = fs::metadata(&path)?.permissions().mode() & 0o777;
                let mut backup = PathBuf::from(format!("{}.blobterm-backup", path.display()));
                if backup.exists() {
                    backup = PathBuf::from(format!("{}.blobterm-backup-{}", path.display(), timestamp())); // keep the first backup
                }
                let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&backup)?;
                f.write_all(text.as_bytes())?;
                done.push(format!("backed up {} → {}", path.display(), backup.display()));
                mode
            };
            let mcp = config.entry("mcp").or_insert_with(|| json!({}));
            if !mcp.is_object() {
                *mcp = json!({});
            }
            let servers = mcp.as_object_mut().unwrap().entry("servers").or_insert_with(|| json!({}));
            if !servers.is_object() {
                *servers = json!({});
            }
            servers.as_object_mut().unwrap().insert("blobterm".into(), server);
            let tmp = PathBuf::from(format!("{}.tmp", path.display()));
            let _ = fs::remove_file(&tmp);
            let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?; // keep a private config private
            f.write_all(serde_json::to_string_pretty(&Value::Object(config)).unwrap_or_default().as_bytes())?;
            f.write_all(b"\n")?;
            drop(f);
            fs::rename(&tmp, &path)?;
            done.push(format!("registered MCP server 'blobterm' in {}: {}", path.display(), command.join(" ")));
        }
    }
    let agents = config_dir.join("agents");
    fs::create_dir_all(&agents)?;
    let agent_path = agents.join("blobterm.md");
    fs::write(&agent_path, AGENT_MD)?;
    done.push(format!("wrote agent 'blobterm' → {} (OpenCode's own shell/edit tools disabled)", agent_path.display()));
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup() {
        let t = tempfile::tempdir().unwrap();
        let cfg = t.path().join("opencode");
        fs::create_dir(&cfg).unwrap();
        let p = cfg.join("opencode.json");
        fs::write(&p, r#"{"model": "x", "mcp": {"servers": {"other": {"type": "local"}}}}"#).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
        let cmd = vec!["/opt/BlobTerm.AppImage".to_string(), "--mcp".into()];
        let lines = setup_opencode(&cfg, &cmd).unwrap();
        let data: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(data["model"], "x");
        assert!(data["mcp"]["servers"]["other"].is_object());
        assert_eq!(data["mcp"]["servers"]["blobterm"]["command"], json!(cmd));
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640, "mode kept");
        assert!(cfg.join("opencode.json.blobterm-backup").exists());
        let agent = fs::read_to_string(cfg.join("agents/blobterm.md")).unwrap();
        let perms = agent.split("permissions:").nth(1).unwrap().split("---").next().unwrap();
        assert!(perms.find("action: \"*\"").unwrap() < perms.find("blobterm_*").unwrap());
        assert_eq!(perms.matches("effect: allow").count(), 2);
        assert!(!perms.contains("action: read"));
        assert!(lines.iter().any(|l| l.contains("registered")));
        // second run: first backup kept, a timestamped one added; `mcp` not a dict is handled
        fs::write(&p, r#"{"mcp": 5}"#).unwrap();
        setup_opencode(&cfg, &cmd).unwrap();
        assert!(fs::read_to_string(cfg.join("opencode.json.blobterm-backup")).unwrap().contains("\"model\""));
        assert_eq!(fs::read_dir(&cfg).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("backup-")).count(), 1);
        let data: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert!(data["mcp"]["servers"]["blobterm"].is_object());
        // comments: not changed
        fs::write(&p, "{ // comment\n}").unwrap();
        let lines = setup_opencode(&cfg, &cmd).unwrap();
        assert!(lines[0].starts_with("! ") && fs::read_to_string(&p).unwrap().contains("comment"));
    }
}
