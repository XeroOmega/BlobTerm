"""bubblewrap sandbox for AI shell sessions.

An AI session's shell runs inside ``bwrap`` with:

* the **work directory** bind-mounted read-write at its real path – the only
  writable place that persists;
* an empty, throw-away ``$HOME`` and ``/tmp`` (so ``~/.ssh``, ``~/.config``,
  browser profiles, other projects … are simply not there);
* the system (``/usr``, ``/etc``, ``/bin`` …) read-only;
* new PID / IPC / UTS / user / cgroup namespaces, and **no network** unless
  the user enabled it for that session.  With network on, ``pasta`` (passt)
  gives the sandbox its own network namespace with internet access but no
  path to the host's loopback services, abstract sockets (X11, D-Bus) or
  gateway.  Without pasta the host network namespace has to be shared, and
  the UI warns about that;
* ``.git`` and OpenCode's project config (``.opencode/``, ``opencode.json``,
  ``opencode.jsonc``) at the work-dir root **read-only** – placeholders are
  created when they don't exist – because git and OpenCode run code from them
  *outside* the sandbox (hooks, ``core.fsmonitor``, MCP servers, plugins).
  Mounts hold for the sandbox's whole life, so background jobs can't undo
  them either;
* with network on, an nftables firewall inside the private network namespace
  rejects LAN / link-local / CGNAT ranges and this computer's own addresses
  (internet only), except DNS to the resolver;
* no X11 / Wayland / D-Bus / ssh-agent sockets and a minimal environment
  (no API keys or tokens inherited from BlobTerm's own environment).

This is real enforcement by the kernel, not a rule the AI is asked to follow.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
from dataclasses import dataclass, field
from typing import Optional

# Directories under $HOME that must never become (or contain) a work dir.
_SENSITIVE = (".ssh", ".gnupg", ".config", ".local", ".mozilla", ".pki", ".password-store",
              ".aws", ".kube", ".docker", ".netrc", ".cache", "snap", ".var")

_SYSTEM_DIRS = ("/usr", "/etc")  # not /opt: it holds desktop apps' data
_ROOT_LINKS = ("/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32")


def bwrap_path() -> Optional[str]:
    return shutil.which("bwrap")


def pasta_path() -> Optional[str]:
    explicit = os.environ.get("BLOBTERM_PASTA")
    if explicit:
        return explicit if os.access(explicit, os.X_OK) else None
    return shutil.which("pasta")


_BWRAP_HELP: Optional[str] = None


def bwrap_supports(flag: str) -> bool:
    global _BWRAP_HELP
    if _BWRAP_HELP is None:
        try:
            _BWRAP_HELP = subprocess.run([bwrap_path() or "bwrap", "--help"], capture_output=True,
                                         text=True, timeout=5).stdout
        except (OSError, subprocess.SubprocessError):
            _BWRAP_HELP = ""
    return flag in _BWRAP_HELP


def protected_identity(workdir: str) -> dict[str, tuple[int, int]]:
    """(dev, inode) of every protected root entry – a change means it was replaced on the host."""
    ident = {}
    for name in (*PROTECTED_NAMES, *PROTECTED_IF_PRESENT):
        try:
            st = os.lstat(os.path.join(workdir, name))
            ident[name] = (st.st_dev, st.st_ino)
        except OSError:
            ident[name] = (0, 0)
    return ident


def isolated_network_available() -> bool:
    return pasta_path() is not None


def host_nameservers() -> list[str]:
    """Real upstream resolvers (the systemd-resolved stub 127.0.0.53 isn't reachable from a netns)."""
    found: list[str] = []
    for path in ("/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"):
        try:
            with open(path, encoding="utf-8") as f:
                for line in f:
                    parts = line.split()
                    if len(parts) >= 2 and parts[0] == "nameserver" and not parts[1].startswith(("127.", "::1")):
                        if parts[1] not in found:
                            found.append(parts[1])
        except OSError:
            continue
        if found:
            break
    return found[:3]


def protected_dirs() -> list[str]:
    """BlobTerm/OpenCode state and BlobTerm's own code: never inside (or containing) a work dir."""
    home = os.path.expanduser("~")
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.join(home, ".config")
    state = os.environ.get("XDG_STATE_HOME") or os.path.join(home, ".local", "state")
    dirs = [os.path.join(config, "blobterm"), os.path.join(config, "opencode"), os.path.join(state, "blobterm")]
    if os.environ.get("XDG_RUNTIME_DIR"):
        dirs.append(os.environ["XDG_RUNTIME_DIR"])
    # The code OpenCode starts as the MCP server must not be editable by the AI.
    package = os.path.dirname(os.path.abspath(__file__))
    dirs.append(package)
    if os.path.basename(os.path.dirname(package)) == "src":  # source checkout: the whole repo
        dirs.append(os.path.dirname(os.path.dirname(package)))
    dirs.append(sys.prefix)
    if os.environ.get("APPIMAGE"):
        dirs.append(os.environ["APPIMAGE"])
    return [os.path.realpath(d) for d in dirs if d]


#: Work-dir root entries that host programs execute code from: always read-only for the AI.
#: Value: placeholder kind created when missing ("dir" or JSON-file content).
PROTECTED_NAMES = {".git": "dir", ".opencode": "dir", "opencode.json": "{}\n", "opencode.jsonc": "{}\n"}


#: Also read-only *if they exist* (no placeholder): hook managers and agent instructions that
#: host-side tools (git commit hooks, OpenCode's other agents, direnv, VS Code) act on.
_AGENT_CONFIGS = (".claude", ".mcp.json", ".cursor", ".gemini", ".codex", ".continue", ".windsurf", ".aider.conf.yml")
PROTECTED_IF_PRESENT = (".husky", ".pre-commit-config.yaml", "lefthook.yml", ".lefthook.yml", "lefthook.yaml",
                        "AGENTS.md", "CLAUDE.md", ".envrc", ".vscode", ".idea", *_AGENT_CONFIGS)
#: Names that make host tools run code from a folder; any depth.
MARKER_NAMES = frozenset({".git", ".opencode", "opencode.json", "opencode.jsonc", ".envrc", ".husky",
                          ".pre-commit-config.yaml", "lefthook.yml", ".lefthook.yml", "lefthook.yaml",
                          "AGENTS.md", "CLAUDE.md", *_AGENT_CONFIGS})
MAX_SCAN_ENTRIES = 200_000
MAX_SCAN_DEPTH = 32
#: More read-only mounts than this and the session refuses to start (never silently fewer).
MAX_EXTRA_GUARDS = 4096


def scan_markers(workdir: str, unreadable: Optional[set] = None) -> tuple[set[str], bool]:
    """Relative paths of :data:`MARKER_NAMES` anywhere below *workdir* (root included).

    Nothing is opened and symlinks aren't followed, so FIFOs / loops can't block.
    Returns ``(found, complete)``; *complete* is False when the scan hit its caps or
    a folder couldn't be listed (those are added to *unreadable* as relative paths).
    """
    found: set[str] = set()
    seen = 0
    stack = [(workdir, 0)]
    complete = True
    while stack:
        path, depth = stack.pop()
        try:
            with os.scandir(path) as it:
                for entry in it:
                    seen += 1
                    if seen > MAX_SCAN_ENTRIES:
                        return found, False
                    if entry.name in MARKER_NAMES:
                        found.add(os.path.relpath(entry.path, workdir))
                        if entry.name == ".git":
                            continue  # don't walk repo internals
                    if entry.is_dir(follow_symlinks=False):
                        if depth < MAX_SCAN_DEPTH:
                            stack.append((entry.path, depth + 1))
                        else:
                            complete = False
        except OSError:
            if path != workdir:
                complete = False
                if unreadable is not None:
                    unreadable.add(os.path.relpath(path, workdir))
            continue
    return found, complete


def hooks_path_dirs(workdir: str) -> list[str]:
    """``core.hooksPath`` dirs inside the work dir (husky etc.) from a regular ``.git/config``."""
    cfg = os.path.join(workdir, ".git", "config")
    try:
        fd = os.open(cfg, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    except OSError:
        return []
    try:
        import stat as _stat

        if not _stat.S_ISREG(os.fstat(fd).st_mode):
            return []
        text = os.read(fd, 256 * 1024).decode("utf-8", "replace")
    finally:
        os.close(fd)
    out = []
    for m in re.finditer(r"(?im)^\s*hookspath\s*=\s*(.+?)\s*$", text):
        value = m.group(1).strip().strip('"')
        full = os.path.realpath(os.path.join(workdir, os.path.expanduser(value)))
        if full.startswith(workdir + "/") and os.path.isdir(full):
            out.append(full)
    return out


def ensure_placeholders(workdir: str) -> list[str]:
    """Create harmless placeholders for missing protected names; returns what was created."""
    created = []
    for name, kind in PROTECTED_NAMES.items():
        path = os.path.join(workdir, name)
        if os.path.lexists(path):
            continue
        if kind == "dir":
            os.mkdir(path, 0o755)
        else:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o644)
            with os.fdopen(fd, "w") as f:
                f.write(kind)
        created.append(path)
    return created


def remove_placeholders(paths: list[str]) -> None:
    """Remove placeholders that are still untouched (empty dir / unchanged ``{}``)."""
    for path in paths:
        try:
            if os.path.islink(path):
                continue
            if os.path.isdir(path):
                os.rmdir(path)  # only succeeds if still empty
            elif os.path.isfile(path) and os.path.getsize(path) <= 4:
                with open(path, encoding="utf-8", errors="replace") as f:
                    if f.read().strip() == "{}":
                        os.unlink(path)
        except OSError:
            pass


_PRIVATE_V4 = ("0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "169.254.0.0/16", "172.16.0.0/12",
               "192.0.0.0/24", "192.168.0.0/16", "198.18.0.0/15", "224.0.0.0/4", "240.0.0.0/4")
_PRIVATE_V6 = ("fc00::/7", "fe80::/10", "ff00::/8", "::ffff:0:0/96")
_ADDR_RE = re.compile(r"\binet6?\s+([0-9a-fA-F:.]+)/")


def host_addresses() -> tuple[list[str], list[str]]:
    """This computer's own interface addresses (v4, v6), loopback excluded."""
    try:
        out = subprocess.run(["ip", "-o", "addr", "show"], capture_output=True, text=True, timeout=5).stdout
    except (OSError, subprocess.SubprocessError):
        return [], []
    v4, v6 = [], []
    for addr in _ADDR_RE.findall(out):
        if addr.startswith("127.") or addr == "::1":
            continue
        (v6 if ":" in addr else v4).append(addr)
    return v4, v6


def onlink_prefixes() -> tuple[list[str], list[str]]:
    """Directly connected networks of this computer (LANs, also ones using public ranges)."""
    v4, v6 = [], []
    for fam, out in (("4", v4), ("6", v6)):
        try:
            text = subprocess.run(["ip", f"-{fam}", "-o", "route", "show", "scope", "link"],
                                  capture_output=True, text=True, timeout=5).stdout
        except (OSError, subprocess.SubprocessError):
            continue
        for line in text.splitlines():
            first = line.split()[0] if line.split() else ""
            if "/" in first and first not in out:
                out.append(first)
    # global IPv6 prefixes are announced as normal (not link-scope) routes
    try:
        text = subprocess.run(["ip", "-6", "-o", "route", "show", "proto", "kernel"],
                              capture_output=True, text=True, timeout=5).stdout
        for line in text.splitlines():
            first = line.split()[0] if line.split() else ""
            if "/" in first and not first.startswith("fe80") and first not in v6:
                v6.append(first)
    except (OSError, subprocess.SubprocessError):
        pass
    return v4, v6


def firewall_rules(nameservers: list[str]) -> str:
    """nftables ruleset for the AI's private network namespace: internet only."""
    v4, v6 = host_addresses()
    p4, p6 = onlink_prefixes()
    v4, v6 = v4 + p4, v6 + p6
    dns4 = [n for n in nameservers if ":" not in n]
    dns6 = [n for n in nameservers if ":" in n]
    lines = ["table inet blobterm {", " chain out {", "  type filter hook output priority 0; policy accept;",
             '  oifname "lo" accept;']
    for ns in dns4:
        lines.append(f"  ip daddr {ns} meta l4proto {{ tcp, udp }} th dport 53 accept;")
    for ns in dns6:
        lines.append(f"  ip6 daddr {ns} meta l4proto {{ tcp, udp }} th dport 53 accept;")
    # One rule per range: nft refuses overlapping intervals inside one set.
    for net in dict.fromkeys([*_PRIVATE_V4, *v4]):
        lines.append(f"  ip daddr {net} reject;")
    for net in dict.fromkeys([*_PRIVATE_V6, *v6]):
        lines.append(f"  ip6 daddr {net} reject;")
    lines += [" }", "}", ""]
    return "\n".join(lines)


def overlaps(a: str, b: str) -> bool:
    return a == b or a.startswith(b.rstrip("/") + "/") or b.startswith(a.rstrip("/") + "/")


def available() -> bool:
    return bwrap_path() is not None


class WorkdirRejected(ValueError):
    pass


def validate_workdir(path: str, home: Optional[str] = None) -> str:
    """Return the canonical work dir or raise :class:`WorkdirRejected`."""
    home = os.path.realpath(home or os.path.expanduser("~"))
    if not path:
        raise WorkdirRejected("no work directory given")
    real = os.path.realpath(os.path.expanduser(path))
    if not os.path.isdir(real):
        raise WorkdirRejected(f"{real} is not a directory")
    if real == "/" or real == home or home.startswith(real.rstrip("/") + "/"):
        raise WorkdirRejected(f"{real} contains your whole home directory – pick a project folder")
    if not real.startswith(home + "/"):
        # /tmp, /mnt, /srv … hold other programs' sockets and BlobTerm's own staging files.
        raise WorkdirRejected(f"{real} is outside your home directory – pick a project folder inside {home}")
    first = real[len(home) + 1:].split("/", 1)[0]
    if first in _SENSITIVE or first.startswith("."):
        raise WorkdirRejected(f"~/{first} holds private configuration – not allowed as a work dir")
    for protected in protected_dirs():
        if overlaps(real, protected):
            raise WorkdirRejected(f"{real} overlaps BlobTerm/OpenCode private data ({protected})")
    return real


@dataclass
class SandboxSpec:
    workdir: str
    network: bool = False
    #: Extra host paths made visible read-only at the same path (rc files, staged scripts).
    ro_paths: list[str] = field(default_factory=list)
    hostname: str = "blobterm-ai"
    #: Generated resolv.conf (host file path) for the isolated network.
    resolv_conf: Optional[str] = None
    #: nftables ruleset file applied inside pasta's namespace before the sandbox starts.
    firewall: Optional[str] = None
    #: Extra work-dir paths mounted read-only (existing nested repos / configs).
    ro_inside: list[str] = field(default_factory=list)
    #: Allow sharing the host network namespace when pasta is missing (user confirmed).
    allow_host_network: bool = False

    def minimal_env(self, base: dict[str, str]) -> dict[str, str]:
        home = base.get("HOME") or os.path.expanduser("~")
        env = {
            "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "HOME": home,
            "USER": base.get("USER", "user"),
            "LOGNAME": base.get("LOGNAME", base.get("USER", "user")),
            "LANG": base.get("LANG", "C.UTF-8"),
            "SHELL": "/bin/bash",
            "TMPDIR": "/tmp",
            "BLOBTERM_AI": "1",
            "BLOBTERM_WORKDIR": self.workdir,
        }
        for key in ("LC_ALL", "LC_CTYPE", "TZ"):
            if key in base:
                env[key] = base[key]
        return env

    def wrap(self, argv: list[str], env: dict[str, str]) -> list[str]:
        """Prefix *argv* with the bwrap invocation."""
        bwrap = bwrap_path()
        if not bwrap:
            raise RuntimeError("bubblewrap (bwrap) is not installed – AI sessions need it")
        home = env.get("HOME") or os.path.expanduser("~")
        prefix: list[str] = []
        args = [bwrap, "--die-with-parent", "--unshare-all", "--unshare-user", "--hostname", self.hostname]
        if bwrap_supports("--disable-userns"):
            args.insert(4, "--disable-userns")
        if self.network:
            pasta = pasta_path()
            if pasta:
                nft = shutil.which("nft") or ("/usr/sbin/nft" if os.path.exists("/usr/sbin/nft") else None)
                if not nft or not self.firewall:
                    raise RuntimeError("network isolation needs nftables (nft) as well as pasta")
                # pasta creates a fresh user+net namespace with NAT; the firewall then limits
                # it to the internet (no LAN, no host addresses) before bwrap starts.
                # -t/-u none: don't publish the AI's listening ports on the host either.
                prefix = [pasta, "--config-net", "--quiet", "--no-map-gw",
                          "-T", "none", "-U", "none", "-t", "none", "-u", "none"]
                v4, v6 = host_addresses()
                if not v6:
                    prefix.append("-4")  # avoids pasta's "IPv6 is disabled" notice in the feed
                for ns in host_nameservers()[:1]:
                    prefix += ["-D", ns]
                prefix += ["--", "/bin/sh", "-c",
                           '"$0" -f "$1" || { echo "BlobTerm: could not set up the network firewall" >&2; exit 97; }; '
                           'shift; exec "$@"', nft, self.firewall]
            elif not self.allow_host_network:
                raise RuntimeError("network isolation needs pasta (package 'passt')")
            args.append("--share-net")  # share pasta's namespace (or, if confirmed, the host's)
        for d in _SYSTEM_DIRS:
            if os.path.isdir(d):
                args += ["--ro-bind", d, d]
        for link in _ROOT_LINKS:
            if os.path.islink(link):
                args += ["--symlink", os.readlink(link), link]
            elif os.path.isdir(link):
                args += ["--ro-bind", link, link]
        args += ["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run"]
        if os.path.isdir("/var/tmp"):
            args += ["--tmpfs", "/var/tmp"]
        if self.network:
            resolv_target = os.path.realpath("/etc/resolv.conf")
            if pasta_path() and self.resolv_conf:
                args += ["--ro-bind", self.resolv_conf, resolv_target]
            elif os.path.isdir("/run/systemd/resolve"):
                args += ["--ro-bind", "/run/systemd/resolve", "/run/systemd/resolve"]  # host stub resolver
        args += ["--tmpfs", home]
        args += ["--bind", self.workdir, self.workdir]
        args += self._guards()
        for p in self.ro_paths:
            args += ["--ro-bind", p, p]
        args += ["--chdir", self.workdir]
        # Die with BlobTerm even if it crashes (pasta isn't tied to it otherwise).
        setpriv = shutil.which("setpriv")
        guard = [setpriv, "--pdeathsig", "KILL", "--"] if setpriv else []
        return guard + prefix + args + ["--"] + argv

    def _guards(self) -> list[str]:
        """Read-only binds over the protected work-dir entries (see :data:`PROTECTED_NAMES`)."""
        out: list[str] = []
        for name in PROTECTED_NAMES:
            path = os.path.join(self.workdir, name)
            if os.path.islink(path):
                raise RuntimeError(f"{path} is a symlink – BlobTerm can't protect it; remove it first")
            if not os.path.exists(path):
                raise RuntimeError(f"{path} is missing (placeholders must be created first)")
            out += ["--ro-bind", path, path]
        extra = [os.path.join(self.workdir, n) for n in PROTECTED_IF_PRESENT]
        extra += hooks_path_dirs(self.workdir)
        extra += list(self.ro_inside)
        targets = []
        for path in dict.fromkeys(extra):
            if path.startswith(self.workdir + "/") and not os.path.islink(path) and os.path.lexists(path):
                targets.append(path)
        if len(targets) > MAX_EXTRA_GUARDS:
            raise RuntimeError(f"{len(targets)} git repos / config files to protect in {self.workdir} "
                               f"(limit {MAX_EXTRA_GUARDS}) – pick a smaller work dir")
        # Pin every folder between the work dir and a protected entry (bind it onto itself):
        # a mount point can't be renamed, so `mv parent elsewhere` can't carry the lock away.
        parents: set[str] = set()
        for path in targets:
            d = os.path.dirname(path)
            while d.startswith(self.workdir + "/"):
                parents.add(d)
                d = os.path.dirname(d)
        for d in sorted(parents, key=lambda p: p.count("/")):
            if not os.path.islink(d) and os.path.isdir(d):
                out += ["--bind", d, d]
        for path in sorted(targets, key=lambda p: p.count("/")):
            out += ["--ro-bind", path, path]
        return out
