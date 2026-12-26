//! End-to-end tests with real bubblewrap (skipped when bwrap is missing).

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use blobterm_sandbox::launch::{self, Options};
use blobterm_sandbox::{EXIT_GUARD_FAILED, scan};

/// Tests that change process-wide env vars (BLOBTERM_PASTA) hold this.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Env {
    _t: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    home: PathBuf,
    init: PathBuf,
}

fn setup() -> Option<Env> {
    if !blobterm_sandbox::spec::available() {
        eprintln!("bwrap missing: skipped");
        return None;
    }
    unsafe { std::env::set_var("BLOBTERM_SANDBOX_INIT", env!("CARGO_BIN_EXE_blobterm-sandbox-init")) };
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let (work, home, init) = (root.join("home/u/proj"), root.join("home/u"), root.join("init"));
    fs::create_dir_all(&work).unwrap();
    fs::create_dir(&init).unwrap();
    for d in ["a/b/.git/hooks", "src", ".vscode"] {
        fs::create_dir_all(work.join(d)).unwrap();
    }
    fs::write(work.join("a/b/.git/config"), "[core]\n").unwrap();
    fs::write(work.join("AGENTS.md"), "be nice\n").unwrap();
    scan::ensure_placeholders(&work).unwrap();
    Some(Env { _t: t, root, work, home, init })
}

fn run(e: &Env, script: &str, opts: &Options) -> (i32, String) {
    let argv: Vec<OsString> = ["/bin/bash", "-c", script].map(OsString::from).into();
    let p = launch::prepare(&e.work, &e.home, &e.init, &argv, opts).expect("prepare");
    run_argv(e, &p.argv)
}

fn run_argv(e: &Env, argv: &[OsString]) -> (i32, String) {
    let env = blobterm_sandbox::spec::minimal_env(&std::env::vars_os().collect::<Vec<_>>(), &e.work, &e.home);
    let out = Command::new(&argv[0]).args(&argv[1..]).env_clear().envs(env).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.code().unwrap_or(-1), text)
}

fn fresh_init(e: &Env) {
    let _ = fs::remove_dir_all(&e.init);
    fs::create_dir(&e.init).unwrap();
}

const PY_SYSCALLS: &str = r#"
import ctypes, os, fcntl, termios
libc = ctypes.CDLL(None, use_errno=True)
def t(name, r):
    print(name, "BLOCKED" if r == -1 else "ALLOWED", os.strerror(ctypes.get_errno()) if r == -1 else "")
t("unshare_user", libc.unshare(0x10000000))
t("unshare_net", libc.unshare(0x40000000))
t("mount", libc.mount(b"none", b"/tmp", b"tmpfs", 0, None))
t("ptrace", libc.ptrace(16, 1, 0, 0))
t("keyctl", libc.syscall(250, 0, 0, 0, 0))
t("io_uring", libc.syscall(425, 1, None))
t("bpf", libc.syscall(321, 0, None, 0))
t("personality", libc.personality(0x0040000))
t("personality_query", libc.personality(0xffffffff))
t("vsock", libc.socket(40, 1, 0))
t("unix_socket", libc.socket(1, 1, 0))
print("fds", " ".join(sorted(os.listdir("/proc/self/fd"), key=int)))
try:
    fcntl.ioctl(0, termios.TIOCSTI, b"x"); print("tiocsti ALLOWED")
except OSError as e:
    print("tiocsti BLOCKED", e.strerror)
import threading; th = threading.Thread(target=lambda: None); th.start(); th.join(); print("threads OK")
import subprocess; print("subprocess", subprocess.run(["true"]).returncode)
"#;

#[test]
fn guards_privileges_and_isolation() {
    let Some(e) = setup() else { return };
    let script = format!(
        r#"echo uid=$(id -u) host={host}
grep -E '^Cap(Eff|Prm|Bnd|Amb)' /proc/self/status
echo ok > src/new.txt && echo wrote-workdir
echo x > .git/evil 2>/dev/null && echo WROTE-GIT || echo git-ro
echo x >> a/b/.git/config 2>/dev/null && echo WROTE-NESTED || echo nested-ro
echo x >> AGENTS.md 2>/dev/null && echo WROTE-AGENTS || echo agents-ro
touch .vscode/t 2>/dev/null && echo WROTE-VSCODE || echo vscode-ro
mv a a2 2>/dev/null && echo MOVED-PARENT || echo pin-holds
mv a/b a/b2 2>/dev/null && echo MOVED-B || echo pin-b-holds
rm -rf .git 2>/dev/null; [ -d .git ] && echo git-still-there
echo home=$(ls -A ~ | tr "\n" " ")hostname=$(hostname)
mkdir /evil-root 2>/dev/null && echo MKDIR-ROOT || echo root-denied
cat /proc/net/dev | tail -n +3 | awk '{{print $1}}' | tr '\n' ' '; echo
python3 -c '{py}'
"#,
        host = unsafe { libc::getuid() },
        py = PY_SYSCALLS.replace('\'', "'\\''")
    );
    let (code, out) = run(&e, &script, &Options::default());
    println!("{out}");
    assert_eq!(code, 0, "{out}");
    let uid = unsafe { libc::getuid() };
    assert!(out.contains(&format!("uid={uid} host={uid}")), "runs as you");
    for l in out.lines().filter(|l| l.starts_with("Cap")) {
        assert!(l.ends_with("0000000000000000"), "no capabilities: {l}");
    }
    for want in ["wrote-workdir", "git-ro", "nested-ro", "agents-ro", "vscode-ro", "pin-holds", "pin-b-holds",
                 "git-still-there", "home=proj hostname=blobterm-ai", "root-denied", "threads OK", "subprocess 0",
                 "personality_query ALLOWED", "tiocsti BLOCKED"] {
        assert!(out.contains(want), "missing {want:?}\n{out}");
    }
    // review 8: L-4 (vsock reaches the WSL2 host) and M-3 (python's own fds: 0-2 + the listdir fd + the unix socket)
    assert!(out.contains("vsock BLOCKED Address family not supported"), "{out}");
    assert!(out.contains("unix_socket ALLOWED"), "{out}");
    assert!(out.lines().any(|l| l == "fds 0 1 2 3 4"), "the AI's shell inherited fds\n{out}");
    for sc in ["unshare_user", "unshare_net", "mount", "ptrace", "keyctl", "io_uring", "bpf", "personality "] {
        assert!(out.lines().any(|l| l.starts_with(sc.trim_end()) && l.contains("BLOCKED")) || sc == "personality ",
            "{sc} must be blocked\n{out}");
    }
    assert!(out.lines().any(|l| l.starts_with("personality BLOCKED")), "{out}");
    assert!(out.lines().any(|l| l.starts_with("tiocsti BLOCKED Operation not permitted")), "{out}");
    let netdevs = out.lines().find(|l| l.contains("lo:")).unwrap_or("");
    assert_eq!(netdevs.trim(), "lo:", "no network interfaces besides lo");
    assert_eq!(fs::read_to_string(e.work.join("src/new.txt")).unwrap(), "ok\n");
    assert!(!e.work.join(".git/evil").exists() && e.work.join("a/b").is_dir());
    assert_eq!(fs::read_to_string(e.work.join("a/b/.git/config")).unwrap(), "[core]\n");
}

#[test]
fn replaced_between_scan_and_mount_fails_closed() {
    let Some(e) = setup() else { return };
    let argv: Vec<OsString> = ["/bin/bash", "-c", "echo SHELL-RAN; echo pwn > a/b/evil"].map(OsString::from).into();
    // 1) a nested repo replaced by another folder after the scan
    let p = launch::prepare(&e.work, &e.home, &e.init, &argv, &Options::default()).unwrap();
    fs::rename(e.work.join("a/b/.git"), e.work.join("a/b/.git-old")).unwrap();
    fs::create_dir(e.work.join("a/b/.git")).unwrap();
    let (code, out) = run_argv(&e, &p.argv);
    assert_eq!(code, EXIT_GUARD_FAILED, "{out}");
    assert!(out.contains("was replaced") && !out.contains("SHELL-RAN"), "{out}");
    // 2) review 6 H-1: a parent swapped for a relative symlink pointing outside the work dir
    fresh_init(&e);
    let outside = e.root.join("home/u/outside");
    fs::create_dir_all(outside.join("b")).unwrap();
    let p = launch::prepare(&e.work, &e.home, &e.init, &argv, &Options::default()).unwrap();
    fs::rename(e.work.join("a"), e.work.join("a-moved")).unwrap();
    std::os::unix::fs::symlink("../outside", e.work.join("a")).unwrap();
    let (code, out) = run_argv(&e, &p.argv);
    assert_eq!(code, EXIT_GUARD_FAILED, "{out}");
    assert!(out.contains("symlink") && !out.contains("SHELL-RAN"), "{out}");
    assert!(!outside.join("b/evil").exists() && fs::read_dir(&outside.join("b")).unwrap().next().is_none());
    // 3) a root guard replaced by a symlink before the plan: refused up front
    fs::remove_file(e.work.join("a")).unwrap();
    fs::rename(e.work.join("a-moved"), e.work.join("a")).unwrap();
    fresh_init(&e);
    fs::remove_dir(e.work.join(".opencode")).unwrap();
    std::os::unix::fs::symlink(&outside, e.work.join(".opencode")).unwrap();
    let err = launch::prepare(&e.work, &e.home, &e.init, &argv, &Options::default()).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
}

#[test]
fn unreadable_and_many_nested_repos() {
    let Some(e) = setup() else { return };
    use std::os::unix::fs::PermissionsExt;
    for i in 0..300 {
        fs::create_dir_all(e.work.join(format!("repos/r{i}/.git"))).unwrap();
    }
    fs::create_dir_all(e.work.join("secret/inner")).unwrap();
    fs::set_permissions(e.work.join("secret"), fs::Permissions::from_mode(0o000)).unwrap();
    let (code, out) = run(&e, "touch repos/r299/.git/x 2>/dev/null && echo WROTE || echo ro; mv repos r 2>/dev/null && echo MOVED || echo pinned; chmod 755 secret 2>/dev/null && echo CHMOD || echo secret-ro", &Options::default());
    fs::set_permissions(e.work.join("secret"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("ro\n") && out.contains("pinned") && out.contains("secret-ro"), "{out}");
    println!("{out}");
}

#[test]
fn landlock_blocks_host_abstract_sockets_when_sharing_host_network() {
    let Some(e) = setup() else { return };
    if blobterm_sandbox::init::landlock::abi() < 6 {
        eprintln!("Landlock ABI < 6: skipped");
        return;
    }
    use std::os::linux::net::SocketAddrExt;
    let name = format!("blobterm-test-{}", std::process::id());
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe { std::env::set_var("BLOBTERM_PASTA", "/nonexistent") };
    let opts = Options { network: true, allow_host_network: true, ..Default::default() };
    let script = format!(
        "python3 -c 'import socket; s=socket.socket(socket.AF_UNIX); s.connect(\"\\0{name}\"); print(\"CONNECTED\")' 2>&1 | tail -1"
    );
    let (_, out) = run(&e, &script, &opts);
    unsafe { std::env::remove_var("BLOBTERM_PASTA") };
    assert!(!out.contains("CONNECTED") && out.contains("PermissionError"), "{out}");
}

#[test]
fn helper_refuses_bad_usage_and_plans() {
    let helper = env!("CARGO_BIN_EXE_blobterm-sandbox-init");
    let out = Command::new(helper).arg("/nonexistent").arg("--").arg("true").output().unwrap();
    assert_eq!(out.status.code(), Some(EXIT_GUARD_FAILED));
    let out = Command::new(helper).output().unwrap();
    assert_eq!(out.status.code(), Some(EXIT_GUARD_FAILED));
    let _ = Path::new(helper);
}

#[test]
fn network_on_is_internet_only() {
    let Some(e) = setup() else { return };
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !blobterm_sandbox::net::isolated_network_available() {
        eprintln!("pasta/nft missing: skipped");
        return;
    }
    let host_can = std::net::TcpStream::connect_timeout(&"1.1.1.1:443".parse().unwrap(), std::time::Duration::from_secs(3)).is_ok();
    let (v4, _) = blobterm_sandbox::net::host_addresses();
    let mut targets: Vec<String> = v4.iter().map(|a| format!("{a}:22")).collect();
    targets.extend(["10.1.2.3:80", "192.168.0.1:80", "172.16.0.1:80", "169.254.169.254:80", "127.0.0.1:49374"].map(String::from));
    let py = format!(
        r#"import socket
def c(h, p):
    s = socket.socket(); s.settimeout(3)
    try: s.connect((h, p)); return "OPEN"
    except Exception as e: return type(e).__name__
print("internet", c("1.1.1.1", 443))
try: print("dns", socket.gethostbyname("example.com"))
except Exception as e: print("dns", type(e).__name__)
for t in {targets:?}:
    h, p = t.rsplit(":", 1); print("lan", t, c(h, int(p)))
"#
    );
    let (code, out) = run(&e, &format!("python3 -c '{}'", py.replace('\'', "'\\''")), &Options { network: true, ..Default::default() });
    println!("{out}");
    assert_eq!(code, 0, "{out}");
    if host_can {
        assert!(out.contains("internet OPEN"), "{out}");
        assert!(out.lines().any(|l| l.starts_with("dns ") && l.chars().any(|c| c.is_ascii_digit())), "{out}");
    }
    for l in out.lines().filter(|l| l.starts_with("lan ")) {
        assert!(!l.ends_with("OPEN"), "must be blocked: {l}");
    }
}
