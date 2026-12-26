//! The guard plan: what the helper mounts inside the sandbox, with the identity
//! (`dev`, `inode`) each target had when the host scanned it.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::scan::{self, PROTECTED_NAMES};

/// Guards (pins + read-only targets) per session; more and the session refuses to start.
pub const MAX_GUARDS: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardKind {
    /// Bind a folder onto itself: a mount point can't be renamed or removed.
    Pin,
    /// Read-only bind.
    Ro,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guard {
    pub kind: GuardKind,
    /// Relative to the work dir, no `..`, no empty components.
    pub rel: String,
    pub dev: u64,
    pub ino: u64,
    /// Must exist (root protected names): missing is an error, not a skip.
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub workdir: PathBuf,
    pub dev: u64,
    pub ino: u64,
    /// The user's uid / gid: the shell runs as them in an inner user namespace.
    pub uid: u32,
    pub gid: u32,
    /// Pins first, then read-only targets, each shallow-first.
    pub guards: Vec<Guard>,
    /// Extra Landlock read-write roots (besides the work dir, /tmp, /var/tmp, /run, $HOME, /dev).
    #[serde(default)]
    pub rw_paths: Vec<PathBuf>,
    pub home: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanError(pub String);

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PlanError {}

fn depth(rel: &str) -> usize {
    rel.matches('/').count()
}

/// A file of this guard that has more than one name: the file itself, or a git
/// folder's config and hooks (what git runs code from).
fn extra_link(path: &Path, m: &fs::Metadata) -> Option<PathBuf> {
    if m.is_file() {
        return (m.nlink() > 1).then(|| path.to_path_buf());
    }
    if !m.is_dir() || path.file_name().is_none_or(|n| n != ".git") {
        return None;
    }
    let linked = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.nlink() > 1);
    let config = path.join("config");
    if linked(&config) {
        return Some(config);
    }
    fs::read_dir(path.join("hooks")).ok()?.flatten().map(|e| e.path()).take(1000).find(|p| linked(p))
}

pub fn valid_rel(rel: &str) -> bool {
    !rel.is_empty() && !rel.starts_with('/') && rel.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

impl Plan {
    /// Build the plan for `workdir` (canonical; placeholders already created).
    /// `extra` are further relative targets (markers found by a scan, unreadable folders).
    pub fn build(workdir: &Path, home: &Path, extra: &BTreeSet<String>) -> Result<Plan, PlanError> {
        let err = |m: String| Err(PlanError(m));
        let wm = match fs::symlink_metadata(workdir) {
            Ok(m) if m.is_dir() => m,
            _ => return err(format!("{} is not a directory", workdir.display())),
        };
        let mut targets: Vec<Guard> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut add = |rel: &str, required: bool, targets: &mut Vec<Guard>| -> Result<(), PlanError> {
            if !valid_rel(rel) || !seen.insert(rel.to_string()) {
                return Ok(());
            }
            match fs::symlink_metadata(workdir.join(rel)) {
                Ok(m) if m.file_type().is_symlink() => {
                    if required {
                        return Err(PlanError(format!(
                            "{} is a symlink – BlobTerm can't protect it; remove it first",
                            workdir.join(rel).display()
                        )));
                    }
                    Ok(()) // a link isn't followed by the scan; see README (new markers)
                }
                Ok(m) => {
                    // A read-only mount covers the name, not the file: another hard link
                    // (made while it wasn't guarded) would still write to it (review 8, M-4).
                    if let Some(p) = extra_link(&workdir.join(rel), &m) {
                        return Err(PlanError(format!(
                            "{} has another hard link elsewhere, so BlobTerm can't make it read-only – \
                             replace it with a copy (cp --remove-destination) and start again",
                            p.display()
                        )));
                    }
                    targets.push(Guard { kind: GuardKind::Ro, rel: rel.into(), dev: m.dev(), ino: m.ino(), required });
                    Ok(())
                }
                Err(_) if required => Err(PlanError(format!(
                    "{} is missing (placeholders must be created first)",
                    workdir.join(rel).display()
                ))),
                Err(_) => Ok(()),
            }
        };
        for (name, _) in PROTECTED_NAMES {
            add(name, true, &mut targets)?;
        }
        for name in scan::protected_if_present() {
            add(name, false, &mut targets)?;
        }
        for rel in extra {
            add(rel, false, &mut targets)?;
        }
        // Pin every folder between the work dir and a target.
        let mut parents = BTreeSet::new();
        for t in &targets {
            let mut p = t.rel.as_str();
            while let Some(i) = p.rfind('/') {
                p = &p[..i];
                parents.insert(p.to_string());
            }
        }
        let mut pins = Vec::new();
        for rel in parents {
            match fs::symlink_metadata(workdir.join(&rel)) {
                Ok(m) if m.is_dir() => pins.push(Guard { kind: GuardKind::Pin, rel, dev: m.dev(), ino: m.ino(), required: false }),
                Ok(_) => return err(format!("{} changed while BlobTerm was checking it – try again", workdir.join(&rel).display())),
                Err(_) => {} // gone since the scan: so are the targets below it
            }
        }
        if pins.len() + targets.len() > MAX_GUARDS {
            return err(format!(
                "{} git repos / config files and folders to protect in {} (limit {MAX_GUARDS}) – pick a smaller work dir",
                pins.len() + targets.len(),
                workdir.display()
            ));
        }
        pins.sort_by_key(|g| (depth(&g.rel), g.rel.clone()));
        targets.sort_by_key(|g| (depth(&g.rel), g.rel.clone()));
        pins.extend(targets);
        Ok(Plan {
            workdir: workdir.to_path_buf(),
            dev: wm.dev(),
            ino: wm.ino(),
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            guards: pins,
            rw_paths: Vec::new(),
            home: home.to_path_buf(),
        })
    }

    pub fn read_only(&self) -> impl Iterator<Item = &Guard> {
        self.guards.iter().filter(|g| g.kind == GuardKind::Ro)
    }

    /// Nested read-only targets whose identity changed on the host (review 6, M-2).
    pub fn replaced(&self) -> Vec<String> {
        self.read_only()
            .filter(|g| {
                let now = scan::identity(&self.workdir.join(&g.rel));
                now != (0, 0) && now != (g.dev, g.ino)
            })
            .map(|g| g.rel.clone())
            .collect()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("plan serializes")
    }

    pub fn from_json(s: &str) -> Result<Plan, PlanError> {
        let p: Plan = serde_json::from_str(s).map_err(|e| PlanError(format!("bad plan: {e}")))?;
        if !p.workdir.is_absolute() || p.guards.iter().any(|g| !valid_rel(&g.rel)) || p.guards.len() > MAX_GUARDS {
            return Err(PlanError("bad plan".into()));
        }
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_orders_pins_then_targets() {
        let t = tempfile::tempdir().unwrap();
        let w = t.path().canonicalize().unwrap();
        scan::ensure_placeholders(&w).unwrap();
        fs::create_dir_all(w.join("a/b/.git")).unwrap();
        fs::create_dir_all(w.join(".vscode")).unwrap();
        std::os::unix::fs::symlink("/etc", w.join("x")).unwrap();
        let extra: BTreeSet<String> = ["a/b/.git", "x/.git", "../evil", "gone/.git"].map(String::from).into();
        let p = Plan::build(&w, &w, &extra).unwrap();
        let list: Vec<_> = p.guards.iter().map(|g| (g.kind, g.rel.as_str())).collect();
        use GuardKind::*;
        assert_eq!(list[..2], [(Pin, "a"), (Pin, "a/b")]);
        assert!(list.contains(&(Ro, ".git")) && list.contains(&(Ro, ".vscode")) && list.contains(&(Ro, "a/b/.git")));
        assert!(!list.iter().any(|(_, r)| r.starts_with('x') || r.contains("..") || r.starts_with("gone")));
        assert_eq!(list.last().unwrap(), &(Ro, "a/b/.git"));
        assert_eq!(Plan::from_json(&p.to_json()).unwrap(), p);
        // replaced on the host → reported
        fs::remove_dir(w.join("a/b/.git")).unwrap();
        fs::create_dir(w.join("a/b/.git")).unwrap();
        assert_eq!(p.replaced(), vec!["a/b/.git".to_string()]);
        // a root protected name that is a symlink is refused
        fs::remove_dir(w.join(".opencode")).unwrap();
        std::os::unix::fs::symlink("/tmp", w.join(".opencode")).unwrap();
        assert!(Plan::build(&w, &w, &BTreeSet::new()).is_err());
    }

    #[test]
    fn hard_linked_guards_are_refused() {
        // review 8, M-4: another name for a guarded file would stay writable
        let t = tempfile::tempdir().unwrap();
        let w = t.path().canonicalize().unwrap();
        crate::scan::ensure_placeholders(&w).unwrap();
        let none = BTreeSet::new();
        fs::write(w.join("AGENTS.md"), "rules").unwrap();
        assert!(Plan::build(&w, &w, &none).is_ok());
        fs::hard_link(w.join("AGENTS.md"), w.join("notes.txt")).unwrap();
        assert!(Plan::build(&w, &w, &none).unwrap_err().0.contains("hard link"));
        fs::remove_file(w.join("notes.txt")).unwrap();
        fs::create_dir_all(w.join("sub/.git/hooks")).unwrap();
        fs::write(w.join("sub/.git/hooks/pre-commit"), "#!/bin/sh").unwrap();
        fs::hard_link(w.join("sub/.git/hooks/pre-commit"), w.join("hook-link")).unwrap();
        let nested: BTreeSet<String> = ["sub/.git".to_string()].into();
        assert!(Plan::build(&w, &w, &nested).unwrap_err().0.contains("pre-commit"));
    }
}
