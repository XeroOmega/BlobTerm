//! The bubblewrap command line.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::net;

const SYSTEM_DIRS: [&str; 2] = ["/usr", "/etc"]; // not /opt: it holds desktop apps' data
const ROOT_LINKS: [&str; 6] = ["/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32"];

pub fn bwrap_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    std::env::split_paths(&path).map(|d| d.join("bwrap")).find(|p| p.is_file())
}

pub fn available() -> bool {
    bwrap_path().is_some()
}

#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub workdir: PathBuf,
    /// Canonical home: replaced by an empty tmpfs.
    pub home: PathBuf,
    pub network: bool,
    /// Allow sharing the host network namespace when pasta is missing (user confirmed).
    pub allow_host_network: bool,
    /// Private host dirs made visible read-only at the same path (init dir, staged scripts).
    pub ro_paths: Vec<PathBuf>,
    pub hostname: String,
    /// The helper binary and its plan (inside `ro_paths`).
    pub helper: PathBuf,
    pub plan: PathBuf,
    /// Generated resolv.conf / nftables ruleset (network on, with pasta).
    pub resolv_conf: Option<PathBuf>,
    pub firewall: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecError(pub String);

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpecError {}

/// Minimal environment for the sandboxed shell: nothing secret inherited.
pub fn minimal_env(base: &[(OsString, OsString)], workdir: &Path, home: &Path) -> Vec<(OsString, OsString)> {
    let get = |k: &str| base.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let user = get("USER").unwrap_or_else(|| "user".into());
    let mut env: Vec<(OsString, OsString)> = vec![
        ("PATH".into(), "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()),
        ("HOME".into(), home.into()),
        ("USER".into(), user.clone()),
        ("LOGNAME".into(), get("LOGNAME").unwrap_or(user)),
        ("LANG".into(), get("LANG").unwrap_or_else(|| "C.UTF-8".into())),
        ("SHELL".into(), "/bin/bash".into()),
        ("TMPDIR".into(), "/tmp".into()),
        ("BLOBTERM_AI".into(), "1".into()),
        ("BLOBTERM_WORKDIR".into(), workdir.into()),
    ];
    for k in ["LC_ALL", "LC_CTYPE", "TZ"] {
        if let Some(v) = get(k) {
            env.push((k.into(), v));
        }
    }
    env
}

fn os(s: impl Into<OsString>) -> OsString {
    s.into()
}

impl SandboxSpec {
    /// Full argv: `[pasta …] bwrap … -- helper plan -- argv…`.
    pub fn wrap(&self, argv: &[OsString]) -> Result<Vec<OsString>, SpecError> {
        let err = |m: &str| Err(SpecError(m.into()));
        let Some(bwrap) = bwrap_path() else {
            return err("bubblewrap (bwrap) is not installed – AI sessions need it");
        };
        let mut prefix: Vec<OsString> = Vec::new();
        // The helper needs mount rights inside to build the guards; it drops every
        // capability (and switches to your uid) before the shell starts.
        let mut a: Vec<OsString> = [
            "--die-with-parent", "--unshare-all", "--unshare-user", "--uid", "0", "--gid", "0", "--cap-add",
            "CAP_SYS_ADMIN", "--cap-add", "CAP_SETFCAP", "--hostname",
        ]
        .map(os)
        .into();
        a.push(os(&self.hostname));
        if self.network {
            match (net::pasta_path(), net::nft_path(), &self.firewall) {
                (Some(pasta), Some(nft), Some(fw)) => {
                    // pasta makes a fresh user+net namespace with NAT; the firewall limits it to the
                    // internet before bwrap starts. -t/-u none: no ports published on the host.
                    prefix = [os(pasta)].into();
                    prefix.extend(["--config-net", "--quiet", "--no-map-gw", "-T", "none", "-U", "none", "-t", "none", "-u", "none"].map(os));
                    let (_, v6) = net::host_addresses();
                    if v6.is_empty() {
                        prefix.push(os("-4")); // avoids pasta's "IPv6 is disabled" notice
                    }
                    if let Some(ns) = net::host_nameservers().first() {
                        prefix.extend([os("-D"), os(ns)]);
                    }
                    prefix.extend(["--", "/bin/sh", "-c"].map(os));
                    prefix.push(os(format!(
                        "\"$0\" -f \"$1\" || {{ echo 'BlobTerm: could not set up the network firewall' >&2; exit {}; }}; shift; exec \"$@\"",
                        crate::EXIT_FIREWALL_FAILED
                    )));
                    prefix.extend([os(nft), os(fw)]);
                }
                (Some(_), None, _) | (Some(_), _, None) => return err("network isolation needs nftables (nft) as well as pasta"),
                (None, ..) if !self.allow_host_network => return err("network isolation needs pasta (package 'passt')"),
                (None, ..) => {}
            }
            a.push(os("--share-net")); // pasta's namespace (or, if confirmed, the host's)
        }
        for d in SYSTEM_DIRS {
            if Path::new(d).is_dir() {
                a.extend(["--ro-bind", d, d].map(os));
            }
        }
        for l in ROOT_LINKS {
            let p = Path::new(l);
            if let Ok(target) = std::fs::read_link(p) {
                a.extend([os("--symlink"), os(target), os(l)]);
            } else if p.is_dir() {
                a.extend(["--ro-bind", l, l].map(os));
            }
        }
        a.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run"].map(os));
        if Path::new("/var/tmp").is_dir() {
            a.extend(["--tmpfs", "/var/tmp"].map(os));
        }
        if self.network {
            let target = std::fs::canonicalize("/etc/resolv.conf").unwrap_or_else(|_| "/etc/resolv.conf".into());
            match &self.resolv_conf {
                Some(r) if !prefix.is_empty() => a.extend([os("--ro-bind"), os(r), os(target)]),
                _ if Path::new("/run/systemd/resolve").is_dir() => {
                    a.extend(["--ro-bind", "/run/systemd/resolve", "/run/systemd/resolve"].map(os)) // host stub resolver
                }
                _ => {}
            }
        }
        a.extend([os("--tmpfs"), os(&self.home), os("--bind"), os(&self.workdir), os(&self.workdir)]);
        for p in &self.ro_paths {
            a.extend([os("--ro-bind"), os(p), os(p)]);
        }
        a.extend([os("--chdir"), os(&self.workdir), os("--"), os(&self.helper), os(&self.plan), os("--")]);
        a.extend(argv.iter().cloned());
        let mut out = prefix;
        out.push(os(bwrap));
        out.extend(a);
        Ok(out)
    }
}
