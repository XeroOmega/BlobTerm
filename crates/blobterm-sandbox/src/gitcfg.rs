//! What git on the host reads or runs from inside a work dir (review 8, M-2):
//! included config files, `core.hooksPath` folders (from any config level, for the
//! root repo and nested ones) and git folders that a `.git` file points to.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Default, Clone, PartialEq)]
pub struct GitPaths {
    /// Existing files/folders to guard read-only (relative to the work dir).
    pub guard: BTreeSet<String>,
    /// Hook folders git would run hooks from (relative); may not exist yet.
    pub hook_dirs: BTreeSet<String>,
}

/// Resolve `.` and `..` without touching the disk.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::RootDir => out.push("/"),
            Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

/// Normalise `p` without touching the disk and make it relative to `workdir`.
pub fn lexical_rel(workdir: &Path, p: &Path) -> Option<String> {
    let out = normalize(p);
    let rel = out.strip_prefix(workdir).ok()?.to_string_lossy().into_owned();
    crate::plan::valid_rel(&rel).then_some(rel)
}

fn expand(v: &str, base: &Path, home: &Path) -> PathBuf {
    match v.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if v == "~" => home.to_path_buf(),
        None => base.join(v), // absolute values replace `base`
    }
}

/// Run git with a clean environment and a time limit; stdout on success.
fn git(dir: &Path, home: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let exe = crate::system_tool("git")?;
    let mut cmd = Command::new(exe);
    cmd.arg("-C").arg(dir).args(args).env_clear().env("HOME", home).env("PATH", "/usr/bin:/bin").env("LC_ALL", "C");
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0");
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        cmd.env("XDG_CONFIG_HOME", x); // git reads $XDG_CONFIG_HOME/git/config
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = Vec::new();
    let mut so = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let _ = so.by_ref().take(4 << 20).read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let out = reader.join().ok()?;
                return st.success().then_some(out);
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// `(origin, key, value)` from `git config --list --show-origin -z`.
fn config_list(dir: &Path, home: &Path) -> Option<Vec<(String, String, String)>> {
    let raw = git(dir, home, &["config", "--list", "--show-origin", "-z"])?;
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut out = Vec::new();
    for pair in parts.chunks(2) {
        let [origin, kv] = pair else { continue };
        let kv = String::from_utf8_lossy(kv);
        let (k, v) = kv.split_once('\n').unwrap_or((&kv, ""));
        out.push((String::from_utf8_lossy(origin).into_owned(), k.to_ascii_lowercase(), v.to_string()));
    }
    Some(out)
}

/// `gitdir:` of a `.git` *file* (worktrees, submodules, separate git dirs).
fn gitdir_of_file(dot_git: &Path) -> Option<String> {
    let m = std::fs::symlink_metadata(dot_git).ok()?;
    if !m.is_file() || m.len() > 4096 {
        return None;
    }
    let text = std::fs::read_to_string(dot_git).ok()?;
    text.lines().find_map(|l| l.strip_prefix("gitdir:")).map(|s| s.trim().to_string())
}

/// `nested`: relative paths of nested repo folders (where `<n>/.git` exists).
pub fn git_paths(workdir: &Path, home: &Path, nested: &[String]) -> GitPaths {
    let mut gp = GitPaths::default();
    let top = git(workdir, home, &["rev-parse", "--show-toplevel"])
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o).trim()))
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| workdir.to_path_buf());
    // hooksPath values that apply to every repo (system/global/includes outside the repo)
    let mut everywhere: Vec<String> = Vec::new();
    match config_list(workdir, home) {
        Some(list) => {
            for (origin, key, value) in list {
                let Some(file) = origin.strip_prefix("file:") else { continue };
                let file = normalize(&expand(file, &top, home));
                let local = file.starts_with(top.join(".git"));
                if !local {
                    if let Some(rel) = lexical_rel(workdir, &file) {
                        gp.guard.insert(rel); // an included config file inside the work dir
                    }
                }
                if key == "core.hookspath" {
                    if let Some(rel) = lexical_rel(workdir, &expand(&value, &top, home)) {
                        gp.hook_dirs.insert(rel);
                    }
                    let relative = !value.starts_with('/') && !value.starts_with('~');
                    if relative && !local {
                        everywhere.push(value);
                    }
                }
            }
        }
        // no git on this machine: at least read the root repo's own config
        None => gp.hook_dirs.extend(crate::scan::hooks_path_dirs(workdir, home)),
    }
    let mut repos: Vec<String> = vec![String::new()];
    repos.extend(nested.iter().cloned());
    for n in repos.iter().take(crate::plan::MAX_GUARDS) {
        let dir = if n.is_empty() { workdir.to_path_buf() } else { workdir.join(n) };
        let join = |rel: &str| if n.is_empty() { rel.to_string() } else { format!("{n}/{rel}") };
        if !n.is_empty() {
            for v in &everywhere {
                if let Some(rel) = lexical_rel(workdir, &dir.join(v)) {
                    gp.hook_dirs.insert(rel);
                }
            }
            for rel in crate::scan::hooks_path_dirs(&dir, home) {
                gp.hook_dirs.insert(join(&rel));
            }
        }
        if let Some(gd) = gitdir_of_file(&dir.join(".git")) {
            if let Some(rel) = lexical_rel(workdir, &expand(&gd, &dir, home)) {
                gp.guard.insert(rel);
            }
        }
    }
    gp
}

/// Create empty placeholder folders for missing hook dirs (one level at a time, never
/// through a symlink). Returns what was created, deepest first, for removal.
pub fn ensure_hook_placeholders(workdir: &Path, dirs: &BTreeSet<String>) -> Vec<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let mut created = Vec::new();
    'dirs: for rel in dirs {
        if !crate::plan::valid_rel(rel) {
            continue;
        }
        let mut p = workdir.to_path_buf();
        for c in rel.split('/') {
            p.push(c);
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => continue 'dirs, // a file or symlink is in the way: leave it alone
                Err(_) => {
                    if std::fs::DirBuilder::new().mode(0o755).create(&p).is_err() {
                        continue 'dirs;
                    }
                    created.push(p.clone());
                }
            }
        }
    }
    created.reverse();
    created
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn global_hookspath_includes_and_gitdir_files() {
        if crate::system_tool("git").is_none() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let (home, w) = (root.join("home"), root.join("home/proj"));
        fs::create_dir_all(w.join("sub")).unwrap();
        fs::create_dir_all(w.join(".gitstore/x")).unwrap();
        fs::write(home.join(".gitconfig"), "[core]\n\thooksPath = .githooks\n").unwrap();
        let g = |args: &[&str]| assert!(git(&w, &home, args).is_some(), "{args:?}");
        g(&["init", "-q", "."]);
        g(&["config", "include.path", "../sub/inc.cfg"]);
        fs::write(w.join("sub/inc.cfg"), "[core]\n\tfsmonitor = true\n").unwrap();
        fs::create_dir_all(w.join("nested/.git")).unwrap();
        fs::write(w.join("nested/.git/config"), "[core]\n\thooksPath = tools/hooks\n").unwrap();
        fs::create_dir_all(w.join("wt")).unwrap();
        fs::write(w.join("wt/.git"), "gitdir: ../.gitstore/x\n").unwrap();
        let gp = git_paths(&w, &home, &["nested".into(), "wt".into()]);
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(gp.guard, s(&[".gitstore/x", "sub/inc.cfg"]));
        assert_eq!(gp.hook_dirs, s(&[".githooks", "nested/.githooks", "nested/tools/hooks", "wt/.githooks"]));
        let made = ensure_hook_placeholders(&w, &gp.hook_dirs);
        assert!(w.join("nested/tools/hooks").is_dir() && w.join(".githooks").is_dir());
        crate::scan::remove_placeholders(&made);
        assert!(!w.join(".githooks").exists() && !w.join("nested/tools").exists());
    }
}
