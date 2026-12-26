//! Finding what to protect in a work dir (host side).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

/// Root entries host programs run code from: always read-only for the AI.
/// Value: placeholder created when missing (`None` = directory, else file content).
/// `.claude` (hooks in its settings) and `.mcp.json` start agents' code too (review 8, L-1).
pub const PROTECTED_NAMES: [(&str, Option<&str>); 6] = [
    (".git", None),
    (".opencode", None),
    ("opencode.json", Some("{}\n")),
    ("opencode.jsonc", Some("{}\n")),
    (".claude", None),
    (".mcp.json", Some("{}\n")),
];

const AGENT_CONFIGS: [&str; 8] =
    [".claude", ".mcp.json", ".cursor", ".gemini", ".codex", ".continue", ".windsurf", ".aider.conf.yml"];

/// Also read-only if present at the root (no placeholder): hook managers, agent
/// instructions and editor/direnv config that host-side tools act on.
pub fn protected_if_present() -> Vec<&'static str> {
    let mut v = vec![
        ".husky", ".pre-commit-config.yaml", "lefthook.yml", ".lefthook.yml", "lefthook.yaml", "AGENTS.md", "CLAUDE.md",
        ".envrc", ".vscode", ".idea",
    ];
    v.extend(AGENT_CONFIGS);
    v
}

/// Names that make host tools run code from a folder; protected at any depth.
pub fn is_marker(name: &str) -> bool {
    matches!(
        name,
        ".git" | ".opencode" | "opencode.json" | "opencode.jsonc" | ".envrc" | ".husky" | ".pre-commit-config.yaml"
            | "lefthook.yml" | ".lefthook.yml" | "lefthook.yaml" | "AGENTS.md" | "CLAUDE.md"
    ) || AGENT_CONFIGS.contains(&name)
}

pub const MAX_SCAN_ENTRIES: usize = 200_000;
pub const MAX_SCAN_DEPTH: usize = 32;

/// Dependency / build folders that are neither scanned nor pinned (review 6, M-3):
/// pinning inside them breaks `rm -rf node_modules`, `npm ci` and venv rebuilds.
/// By name only: a file inside a folder (CACHEDIR.TAG, pyvenv.cfg) is something the
/// AI can create, and must not switch the scan off for that folder (review 8, H-1).
fn skip_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules" | "__pycache__" | ".tox" | ".nox" | ".mypy_cache" | ".pytest_cache" | "target" | ".venv" | "venv"
    )
}

#[derive(Debug, Default, Clone)]
pub struct ScanResult {
    /// Relative paths of marker names below the work dir (root included).
    pub found: BTreeSet<String>,
    /// Folders that couldn't be listed (relative): protected read-only as a whole.
    pub unreadable: BTreeSet<String>,
    /// False when the scan hit its caps.
    pub complete: bool,
}

/// Find markers. Nothing is opened except directories, symlinks aren't followed.
pub fn scan_markers(workdir: &Path) -> ScanResult {
    let mut res = ScanResult { complete: true, ..Default::default() };
    let mut seen = 0usize;
    let mut stack = vec![(workdir.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => {
                if dir != workdir {
                    if let Ok(rel) = dir.strip_prefix(workdir) {
                        res.unreadable.insert(rel.to_string_lossy().into_owned());
                    }
                }
                continue;
            }
        };
        for entry in rd {
            let Ok(entry) = entry else {
                if let Ok(rel) = dir.strip_prefix(workdir) {
                    if !rel.as_os_str().is_empty() {
                        res.unreadable.insert(rel.to_string_lossy().into_owned());
                    }
                }
                break;
            };
            seen += 1;
            if seen > MAX_SCAN_ENTRIES {
                res.complete = false;
                return res;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            if is_marker(&name) {
                if let Ok(rel) = path.strip_prefix(workdir) {
                    res.found.insert(rel.to_string_lossy().into_owned());
                }
                if name == ".git" {
                    continue; // don't walk repo internals
                }
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) && !skip_dir(&name) {
                if depth < MAX_SCAN_DEPTH {
                    stack.push((path, depth + 1));
                } else {
                    res.complete = false;
                }
            }
        }
    }
    res
}

static HOOKSPATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^\s*hookspath\s*=\s*(.+?)\s*$").unwrap());

/// `core.hooksPath` dirs inside the work dir (husky etc.), relative, from a regular
/// `.git/config` – also ones that don't exist yet (they get a placeholder).
pub fn hooks_path_dirs(workdir: &Path, home: &Path) -> Vec<String> {
    let cfg = workdir.join(".git/config");
    let Ok(f) = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&cfg) else {
        return Vec::new();
    };
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let mut text = String::new();
    if f.take(256 * 1024).read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for c in HOOKSPATH.captures_iter(&text) {
        let v = c[1].trim().trim_matches('"');
        let p = match v.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => workdir.join(v),
        };
        if let Some(rel) = crate::gitcfg::lexical_rel(workdir, &p) {
            out.push(rel);
        }
    }
    out
}

/// Create harmless placeholders for missing protected names; returns what was created.
pub fn ensure_placeholders(workdir: &Path) -> io::Result<Vec<PathBuf>> {
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    let mut created = Vec::new();
    for (name, kind) in PROTECTED_NAMES {
        let p = workdir.join(name);
        if fs::symlink_metadata(&p).is_ok() {
            continue;
        }
        match kind {
            None => fs::DirBuilder::new().mode(0o755).create(&p)?,
            Some(body) => {
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o644)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&p)?;
                f.write_all(body.as_bytes())?;
            }
        }
        created.push(p);
    }
    Ok(created)
}

/// Remove placeholders that are still untouched (empty dir / unchanged `{}`).
pub fn remove_placeholders(paths: &[PathBuf]) {
    for p in paths {
        let Ok(m) = fs::symlink_metadata(p) else { continue };
        if m.is_dir() {
            let _ = fs::remove_dir(p); // only succeeds if still empty
        } else if m.is_file() && m.len() <= 4 && fs::read_to_string(p).is_ok_and(|s| s.trim() == "{}") {
            let _ = fs::remove_file(p);
        }
    }
}

/// `(dev, inode)` of a path without following symlinks; `(0, 0)` if missing.
pub fn identity(path: &Path) -> (u64, u64) {
    fs::symlink_metadata(path).map(|m| (m.dev(), m.ino())).unwrap_or((0, 0))
}

/// Identity of every protected root entry – a change means it was replaced on the host.
pub fn protected_identity(workdir: &Path) -> BTreeMap<String, (u64, u64)> {
    PROTECTED_NAMES
        .iter()
        .map(|(n, _)| *n)
        .chain(protected_if_present())
        .map(|n| (n.to_string(), identity(&workdir.join(n))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn scan_finds_nested_skips_deps_and_reports_unreadable() {
        let t = tempfile::tempdir().unwrap();
        let w = t.path();
        for d in ["a/.git/hooks", "b/c/.vscode", "node_modules/pkg/.git", "target/debug", "venv/lib", "locked/x"] {
            fs::create_dir_all(w.join(d)).unwrap();
        }
        fs::write(w.join("b/c/AGENTS.md"), "x").unwrap();
        fs::write(w.join("node_modules/pkg/CLAUDE.md"), "x").unwrap();
        fs::write(w.join("target/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        fs::write(w.join("target/debug/AGENTS.md"), "x").unwrap();
        fs::write(w.join("venv/pyvenv.cfg"), "home = /usr").unwrap();
        fs::write(w.join("venv/lib/CLAUDE.md"), "x").unwrap();
        fs::write(w.join("a/.git/hooks/CLAUDE.md"), "inside .git: not walked").unwrap();
        // review 8, H-1: files the AI can create don't switch the scan off for a folder
        fs::create_dir_all(w.join("vendor/lib/.git")).unwrap();
        fs::write(w.join("vendor/lib/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        fs::write(w.join("vendor/lib/pyvenv.cfg"), "home = /usr").unwrap();
        std::os::unix::fs::symlink("/etc", w.join("etc-link")).unwrap();
        fs::set_permissions(w.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let r = scan_markers(w);
        fs::set_permissions(w.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        let found: Vec<_> = r.found.iter().map(String::as_str).collect();
        assert_eq!(found, ["a/.git", "b/c/AGENTS.md", "vendor/lib/.git"]);
        assert!(r.complete);
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(r.unreadable.iter().collect::<Vec<_>>(), ["locked"]);
        }
    }

    #[test]
    fn placeholders_and_hookspath() {
        let t = tempfile::tempdir().unwrap();
        let w = t.path().canonicalize().unwrap();
        let made = ensure_placeholders(&w).unwrap();
        assert_eq!(made.len(), 6);
        assert!(ensure_placeholders(&w).unwrap().is_empty());
        fs::create_dir_all(w.join(".husky/_")).unwrap();
        fs::write(w.join(".git/config"), "[core]\n\thooksPath = .husky/_\n\thookspath=\"/etc\"\n").unwrap();
        assert_eq!(hooks_path_dirs(&w, &w), vec![".husky/_".to_string()]);
        fs::write(w.join("opencode.json"), "{\"changed\": 1}").unwrap();
        fs::write(w.join(".git/x"), "").unwrap();
        remove_placeholders(&made);
        assert!(w.join(".git").exists() && w.join("opencode.json").exists());
        assert!(!w.join(".opencode").exists() && !w.join("opencode.jsonc").exists());
        let id = protected_identity(&w);
        assert_ne!(id[".git"], (0, 0));
        assert_eq!(id[".opencode"], (0, 0));
    }
}
