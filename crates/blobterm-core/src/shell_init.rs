//! Shell integration (OSC 133 semantic prompts), as in v1.
//!
//! The user's shell starts with a small wrapper rc that sources their normal
//! config and then installs hooks emitting
//!
//! * `ESC ] 133 ; A ; bt=<nonce> BEL` – prompt starts
//! * `ESC ] 133 ; B ; bt=<nonce> BEL` – prompt ends (waiting for input)
//! * `ESC ] 133 ; C ; bt=<nonce> BEL` – command output starts
//! * `ESC ] 133 ; D ; <rc> ; bt=<nonce> ; cwd=<url-encoded> BEL` – finished
//!
//! `<nonce>` is a per-session secret kept only in non-exported shell variables,
//! so programs can't forge the marks. Only bash and zsh are supported; other
//! shells fall back to bash.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::paste_guard::random_hex;

pub const BASH_INIT: &str = include_str!("shell/bashrc");
pub const ZSHENV: &str = include_str!("shell/zshenv");
pub const ZSHRC: &str = include_str!("shell/zshrc");

/// Set by the AppImage runtime; must not leak into the user's shell.
const APPIMAGE_ENV_DROP: [&str; 5] = ["APPDIR", "APPIMAGE", "ARGV0", "OWD", "BLOBTERM_CWD"];

pub type Env = BTreeMap<OsString, OsString>;

pub fn current_env() -> Env {
    std::env::vars_os().collect()
}

/// Undo environment changes made by the AppImage runtime / our launcher.
pub fn clean_bundle_env(env: &mut Env) {
    let bundled = env.contains_key(OsStr::new("APPIMAGE")) || env.contains_key(OsStr::new("APPDIR"));
    for var in ["LD_LIBRARY_PATH", "LD_PRELOAD"] {
        match env.remove(OsStr::new(&format!("{var}_ORIG"))) {
            Some(orig) => {
                env.insert(var.into(), orig);
            }
            None if bundled => {
                env.remove(OsStr::new(var));
            }
            None => {}
        }
    }
    if bundled {
        for var in APPIMAGE_ENV_DROP {
            env.remove(OsStr::new(var));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
}

/// Find an executable on `PATH` (or check an explicit path).
pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_exec = |p: &Path| fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false);
    if name.contains('/') {
        return is_exec(Path::new(name)).then(|| PathBuf::from(name));
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| is_exec(p))
}

/// `(path, kind)`; anything other than bash/zsh falls back to bash.
pub fn resolve_shell(shell: Option<&str>) -> (PathBuf, ShellKind) {
    let fallback = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/bash".into());
    let shell = shell.map(str::to_string).unwrap_or(fallback);
    let name = Path::new(&shell).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let kind = match name.as_str() {
        "bash" => Some(ShellKind::Bash),
        "zsh" => Some(ShellKind::Zsh),
        _ => None,
    };
    if let (Some(kind), Some(path)) = (kind, which(&shell)) {
        return (path, kind);
    }
    (which("bash").unwrap_or_else(|| "/bin/bash".into()), ShellKind::Bash)
}

/// Everything needed to spawn an integrated shell. The init dir is removed on drop.
#[derive(Debug)]
pub struct ShellLaunch {
    pub argv: Vec<OsString>,
    pub env: Env,
    pub init_dir: PathBuf,
    pub kind: ShellKind,
    pub nonce: String,
    pub files: Vec<PathBuf>,
}

impl ShellLaunch {
    pub fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.init_dir);
    }

    /// Write an extra private file into the init dir (resolv.conf, firewall…).
    pub fn add_file(&mut self, name: &str, body: &str) -> io::Result<PathBuf> {
        let p = self.init_dir.join(name);
        write_private(&p, body)?;
        self.files.push(p.clone());
        Ok(p)
    }
}

impl Drop for ShellLaunch {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn write_private(path: &Path, body: &str) -> io::Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(body.as_bytes())
}

fn make_init_dir(base: &Path) -> io::Result<PathBuf> {
    for _ in 0..16 {
        let d = base.join(format!("blobterm_init_{}", random_hex(6)));
        match fs::DirBuilder::new().mode(0o700).create(&d) {
            Ok(()) => return Ok(d),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("could not create the shell init directory"))
}

/// Create a private init directory and describe how to launch the shell.
/// `env` is the base environment (already minimal for sandboxed shells).
pub fn write_shell_init(shell: Option<&str>, mut env: Env) -> io::Result<ShellLaunch> {
    let (path, kind) = resolve_shell(shell);
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    env.insert("BLOBTERM".into(), "1".into());
    env.remove(OsStr::new("PROMPT_COMMAND"));
    clean_bundle_env(&mut env);
    let nonce = random_hex(12);
    let init_dir = make_init_dir(&std::env::temp_dir())?;
    let mut launch =
        ShellLaunch { argv: Vec::new(), env, init_dir: init_dir.clone(), kind, nonce: nonce.clone(), files: Vec::new() };
    match kind {
        ShellKind::Bash => {
            let rc = launch.add_file("bashrc", &BASH_INIT.replace("@NONCE@", &nonce))?;
            launch.argv = vec![path.into(), "--rcfile".into(), rc.into(), "-i".into()];
        }
        ShellKind::Zsh => {
            launch.add_file(".zshenv", &ZSHENV.replace("@NONCE@", &nonce))?;
            launch.add_file(".zshrc", &ZSHRC.replace("@NONCE@", &nonce))?;
            if let Some(z) = launch.env.get(OsStr::new("ZDOTDIR")).cloned() {
                launch.env.insert("BLOBTERM_ORIG_ZDOTDIR".into(), z);
            }
            launch.env.insert("ZDOTDIR".into(), init_dir.clone().into());
            launch.env.insert("BLOBTERM_INIT_DIR".into(), init_dir.into());
            launch.argv = vec![path.into(), "-i".into()];
        }
    }
    Ok(launch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn env_for_test() -> Env {
        let mut e = Env::new();
        e.insert("HOME".into(), "/nonexistent".into());
        e.insert("PATH".into(), std::env::var_os("PATH").unwrap());
        e
    }

    #[test]
    fn bash_init_emits_marks() {
        let launch = write_shell_init(Some("/bin/bash"), env_for_test()).unwrap();
        let script = format!(
            ". {} 2>/dev/null; false; __blobterm_rc=$?; __blobterm_precmd; printf '%s' \"$PS1\"",
            launch.files[0].display()
        );
        let out = Command::new("bash").args(["--norc", "-c", &script]).current_dir("/tmp").output().unwrap().stdout;
        let out = String::from_utf8_lossy(&out);
        let n = &launch.nonce;
        assert_eq!(n.len(), 24);
        assert!(out.contains(&format!("\x1b]133;D;1;bt={n};cwd=/tmp\x07")), "{out:?}");
        assert!(out.contains(&format!("133;A;bt={n}")) && out.contains(&format!("133;B;bt={n}")));
        assert!(!fs::read_to_string(&launch.files[0]).unwrap().contains("@NONCE@"));
        let dir = launch.init_dir.clone();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        drop(launch);
        assert!(!dir.exists());
    }

    #[test]
    fn zsh_sets_zdotdir_and_bundle_env_is_cleaned() {
        let mut env = env_for_test();
        env.insert("APPIMAGE".into(), "/x/BlobTerm.AppImage".into());
        env.insert("LD_LIBRARY_PATH".into(), "/tmp/.mount/usr/lib".into());
        env.insert("ZDOTDIR".into(), "/home/u/.zsh".into());
        env.insert("PROMPT_COMMAND".into(), "evil".into());
        let Some(_) = which("zsh") else { return };
        let l = write_shell_init(Some("zsh"), env).unwrap();
        assert_eq!(l.kind, ShellKind::Zsh);
        assert_eq!(l.env.get(OsStr::new("ZDOTDIR")), Some(&l.init_dir.clone().into_os_string()));
        assert_eq!(l.env.get(OsStr::new("BLOBTERM_ORIG_ZDOTDIR")).unwrap(), "/home/u/.zsh");
        for gone in ["APPIMAGE", "LD_LIBRARY_PATH", "PROMPT_COMMAND"] {
            assert!(!l.env.contains_key(OsStr::new(gone)), "{gone}");
        }
        assert_eq!(resolve_shell(Some("/usr/bin/fish")).1, ShellKind::Bash);
    }
}
