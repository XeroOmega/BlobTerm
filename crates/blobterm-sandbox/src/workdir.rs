//! Which folders may become an AI work dir.

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Folders under `$HOME` that must never be, or contain, a work dir.
pub const SENSITIVE: [&str; 14] = [
    ".ssh", ".gnupg", ".config", ".local", ".mozilla", ".pki", ".password-store", ".aws", ".kube", ".docker",
    ".netrc", ".cache", "snap", ".var",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkdirRejected(pub String);

impl fmt::Display for WorkdirRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WorkdirRejected {}

fn env_dir(var: &str, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(fallback)
}

pub fn home() -> PathBuf {
    env_dir("HOME", || PathBuf::from("/"))
}

/// BlobTerm / OpenCode state and BlobTerm's own programs: never inside (or containing) a work dir.
pub fn protected_dirs() -> Vec<PathBuf> {
    let home = home();
    let config = env_dir("XDG_CONFIG_HOME", || home.join(".config"));
    let state = env_dir("XDG_STATE_HOME", || home.join(".local/state"));
    let mut dirs = vec![config.join("blobterm"), config.join("opencode"), state.join("blobterm")];
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        dirs.push(rt.into());
    }
    // Folders your shell runs programs from: a `git` or `ls` the AI drops there would
    // run outside the sandbox (review 8, M-1). Hidden ones (~/.local/bin, ~/.cargo/bin)
    // are refused anyway; these are the visible ones, plus PATH as BlobTerm sees it.
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path).filter(|p| p.starts_with(&home) && p != &home));
    }
    dirs.extend([home.join("bin"), home.join("go/bin")]);
    // The program OpenCode starts as the MCP server must not be editable by the AI.
    if let Some(a) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
        dirs.push(a.into());
    }
    if let Ok(exe) = std::env::current_exe() {
        dirs.push(exe.clone());
        // cargo build: protect the whole source tree (…/<repo>/target/<profile>/blobterm)
        for anc in exe.ancestors() {
            if anc.file_name().is_some_and(|n| n == "target") {
                if let Some(repo) = anc.parent() {
                    if repo.join("Cargo.toml").is_file() {
                        dirs.push(repo.to_path_buf());
                    }
                }
                break;
            }
        }
    }
    dirs.into_iter().map(|d| d.canonicalize().unwrap_or(d)).collect()
}

/// `a` and `b` are the same, or one contains the other.
pub fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn expand_user(p: &str, home: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(p),
    }
}

/// The canonical work dir, or why it's refused.
pub fn validate_workdir(path: &str, home: &Path, protected: &[PathBuf]) -> Result<PathBuf, WorkdirRejected> {
    let rej = |m: String| Err(WorkdirRejected(m));
    if path.trim().is_empty() {
        return rej("no work directory given".into());
    }
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let real = match expand_user(path, &home).canonicalize() {
        Ok(r) => r,
        Err(e) => return rej(format!("{path}: {e}")),
    };
    if !real.is_dir() {
        return rej(format!("{} is not a directory", real.display()));
    }
    if real == Path::new("/") || home.starts_with(&real) {
        return rej(format!("{} contains your whole home directory – pick a project folder", real.display()));
    }
    let Ok(rel) = real.strip_prefix(&home) else {
        // /tmp, /mnt, /srv … hold other programs' sockets and BlobTerm's own staging files.
        return rej(format!(
            "{} is outside your home directory – pick a project folder inside {}",
            real.display(),
            home.display()
        ));
    };
    let first = match rel.components().next() {
        Some(Component::Normal(f)) => f.to_string_lossy().into_owned(),
        _ => return rej(format!("{} is not inside your home directory", real.display())),
    };
    if SENSITIVE.contains(&first.as_str()) || first.starts_with('.') {
        return rej(format!("~/{first} holds private configuration – not allowed as a work dir"));
    }
    for p in protected {
        if overlaps(&real, p) {
            return rej(format!("{} overlaps BlobTerm/OpenCode private data ({})", real.display(), p.display()));
        }
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        for d in ["proj/sub", ".config/x", "snap/y", ".hidden/p", "private"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(home.join(".config/x"), home.join("link")).unwrap();
        let prot = vec![home.join("private")];
        let ok = |p: &str| validate_workdir(p, &home, &prot);
        assert_eq!(ok(home.join("proj").to_str().unwrap()).unwrap(), home.join("proj"));
        assert!(ok(home.join("proj/sub").to_str().unwrap()).is_ok());
        for bad in [home.to_str().unwrap(), "/", "/tmp", "/usr", ""] {
            assert!(ok(bad).is_err(), "{bad}");
        }
        for bad in [".config/x", "snap/y", ".hidden/p", "private", "link", "nope"] {
            assert!(ok(home.join(bad).to_str().unwrap()).is_err(), "{bad}");
        }
        assert!(overlaps(Path::new("/a/b"), Path::new("/a")) && !overlaps(Path::new("/a/bc"), Path::new("/a/b")));
    }

    #[test]
    fn program_folders_are_protected() {
        // review 8, M-1: ~/bin and visible PATH folders in home can't be work dirs
        let p = protected_dirs();
        let h = home();
        assert!(p.iter().any(|d| d.ends_with("bin") && d.starts_with(h.canonicalize().unwrap_or(h.clone()))) || !h.is_dir());
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::create_dir_all(home.join("tools/bin")).unwrap();
        let prot = vec![home.join("bin"), home.join("tools/bin")];
        assert!(validate_workdir(home.join("bin").to_str().unwrap(), &home, &prot).is_err());
        assert!(validate_workdir(home.join("tools").to_str().unwrap(), &home, &prot).is_err(), "contains a PATH folder");
    }
}
