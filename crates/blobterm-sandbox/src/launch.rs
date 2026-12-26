//! Prepare one sandboxed shell start (host side).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::plan::Plan;
use crate::spec::SandboxSpec;
use crate::{net, scan};

/// Where the helper binary is: next to the running program, or (cargo tests) in
/// the target dir. Debug builds also honour `$BLOBTERM_SANDBOX_INIT`; release
/// builds never take the helper — the code that sets up every guard — from the
/// environment.
pub fn helper_path() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        if let Some(p) = std::env::var_os("BLOBTERM_SANDBOX_INIT").filter(|v| !v.is_empty()) {
            return Some(p.into());
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join("blobterm-sandbox-init"), dir.join("../blobterm-sandbox-init")].into_iter().find(|p| p.is_file())
}

/// A likely reason when the sandbox dies before its first prompt, if one is known.
pub fn start_failure_hint() -> Option<String> {
    let read = |p: &str| fs::read_to_string(p).ok().map(|s| s.trim().to_string());
    if read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").as_deref() == Some("1") {
        return Some(
            "AppArmor restricts user namespaces on this system (Ubuntu 24.04+), which bubblewrap needs. \
             See \"Ubuntu 24.04 and AppArmor\" in BlobTerm's README for the one-file fix"
                .into(),
        );
    }
    if read("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0")
        || read("/proc/sys/user/max_user_namespaces").as_deref() == Some("0")
    {
        return Some("unprivileged user namespaces are disabled on this system (sysctl), which bubblewrap needs".into());
    }
    None
}

#[derive(Debug, Clone)]
pub struct Options {
    pub network: bool,
    pub allow_host_network: bool,
    /// Further private host dirs to show read-only (e.g. the paste-guard staging dir).
    pub extra_ro: Vec<PathBuf>,
    pub hostname: String,
    /// Paths (relative) guarded in an earlier start of the same session: guarded
    /// again whatever this scan finds, so the AI can't shed a guard by making the
    /// next scan skip or stop early (review 8, H-1/H-2).
    pub keep: BTreeSet<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            network: false,
            allow_host_network: false,
            extra_ro: Vec::new(),
            hostname: "blobterm-ai".into(),
            keep: BTreeSet::new(),
        }
    }
}

#[derive(Debug)]
pub struct Prepared {
    pub argv: Vec<OsString>,
    pub plan: Plan,
    pub scan: scan::ScanResult,
    /// Hook-folder placeholders created for this start (remove when the work dir is released).
    pub placeholders: Vec<PathBuf>,
}

fn write_private(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(data)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Scan `workdir`, write the plan + helper into the (private, 0700) `init_dir`
/// and return the full argv that runs `shell_argv` in the sandbox.
/// Placeholders must exist already (see [`scan::ensure_placeholders`]).
pub fn prepare(
    workdir: &Path,
    home: &Path,
    init_dir: &Path,
    shell_argv: &[OsString],
    opts: &Options,
) -> Result<Prepared, String> {
    let helper = helper_path().ok_or("the sandbox helper (blobterm-sandbox-init) is missing")?;
    let scan = scan::scan_markers(workdir);
    let mut extra: BTreeSet<String> = scan.found.clone();
    extra.extend(scan.unreadable.iter().cloned());
    extra.extend(opts.keep.iter().cloned());
    // what host-side git reads or runs from here (review 8, M-2)
    let nested: Vec<String> =
        scan.found.iter().filter_map(|r| r.strip_suffix("/.git")).map(str::to_string).collect();
    let gp = crate::gitcfg::git_paths(workdir, home, &nested);
    let placeholders = crate::gitcfg::ensure_hook_placeholders(workdir, &gp.hook_dirs);
    extra.extend(gp.guard);
    extra.extend(gp.hook_dirs);
    match write_launch(workdir, home, init_dir, shell_argv, opts, &helper, &extra) {
        Ok((argv, plan)) => Ok(Prepared { argv, plan, scan, placeholders }),
        Err(e) => {
            scan::remove_placeholders(&placeholders);
            Err(e)
        }
    }
}

fn write_launch(
    workdir: &Path,
    home: &Path,
    init_dir: &Path,
    shell_argv: &[OsString],
    opts: &Options,
    helper: &Path,
    extra: &BTreeSet<String>,
) -> Result<(Vec<OsString>, Plan), String> {
    let plan = Plan::build(workdir, home, extra).map_err(|e| e.0)?;
    let plan_path = init_dir.join("plan.json");
    let helper_copy = init_dir.join("sandbox-init");
    write_private(&plan_path, plan.to_json().as_bytes(), 0o400).map_err(|e| format!("plan: {e}"))?;
    let bytes = fs::read(helper).map_err(|e| format!("{}: {e}", helper.display()))?;
    write_private(&helper_copy, &bytes, 0o500).map_err(|e| format!("helper: {e}"))?;
    let (mut resolv, mut firewall) = (None, None);
    if opts.network && net::isolated_network_available() {
        let servers = net::host_nameservers();
        let r = init_dir.join("resolv.conf");
        let body: String = servers.iter().map(|s| format!("nameserver {s}\n")).collect();
        write_private(&r, body.as_bytes(), 0o444).map_err(|e| e.to_string())?;
        let f = init_dir.join("firewall.nft");
        write_private(&f, net::current_firewall(&servers).as_bytes(), 0o400).map_err(|e| e.to_string())?;
        resolv = Some(r);
        firewall = Some(f);
    }
    let mut ro_paths = vec![init_dir.to_path_buf()];
    ro_paths.extend(opts.extra_ro.iter().cloned());
    let spec = SandboxSpec {
        workdir: workdir.to_path_buf(),
        home: home.to_path_buf(),
        network: opts.network,
        allow_host_network: opts.allow_host_network,
        ro_paths,
        hostname: opts.hostname.clone(),
        helper: helper_copy,
        plan: plan_path,
        resolv_conf: resolv,
        firewall,
    };
    let argv = spec.wrap(shell_argv).map_err(|e| e.0)?;
    Ok((argv, plan))
}
