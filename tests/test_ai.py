"""AI sessions: MCP server → authenticated bridge → sandboxed shell, end to end."""

import io
import json
import os
import threading

import pytest

from conftest import wait_until

from blobterm import sandbox
from blobterm.sandbox import WorkdirRejected, validate_workdir

TOKEN = "ab" * 32
needs_bwrap = pytest.mark.skipif(not sandbox.available(), reason="bubblewrap not installed")


# -- unit ---------------------------------------------------------------------
def test_validate_workdir(tmp_path):
    home = tmp_path / "home"
    (home / ".ssh").mkdir(parents=True)
    (home / "proj").mkdir()
    assert validate_workdir(str(home / "proj"), home=str(home)) == str(home / "proj")
    (home / ".hidden").mkdir()
    for bad in (str(home), str(tmp_path), "/", str(home / ".ssh"), str(home / ".hidden"), "/etc", "/usr/bin",
                "/tmp", str(home / "missing"), ""):
        with pytest.raises(WorkdirRejected):
            validate_workdir(bad, home=str(home))
    link = home / "sneaky"
    link.symlink_to(home / ".ssh")
    with pytest.raises(WorkdirRejected):
        validate_workdir(str(link), home=str(home))  # symlinks are resolved first


def test_mcp_protocol_basics():
    from blobterm.mcp_server import BlobTermMCP

    out = io.StringIO()
    m = BlobTermMCP(out=out)
    m.dispatch({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "opencode", "version": "2.6"}}})
    m.dispatch({"jsonrpc": "2.0", "method": "notifications/initialized"})
    m.dispatch({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    m.dispatch({"jsonrpc": "2.0", "id": 3, "method": "server/discover"})
    replies = [json.loads(line) for line in out.getvalue().splitlines()]
    assert [r["id"] for r in replies] == [1, 2, 3]
    assert replies[0]["result"]["protocolVersion"] == "2025-06-18"
    assert "sandbox" in replies[0]["result"]["instructions"]
    assert {t["name"] for t in replies[1]["result"]["tools"]} >= {"run", "write_file", "read_blob", "status"}
    assert replies[2]["error"]["code"] == -32601  # lets OpenCode fall back to the legacy handshake
    assert m.client_name == "opencode 2.6"


def test_setup_opencode(tmp_path):
    from blobterm.mcp_server import setup_opencode

    cfg = tmp_path / "opencode"
    cfg.mkdir()
    (cfg / "opencode.json").write_text(json.dumps({"model": "x", "mcp": {"servers": {"other": {"type": "local"}}}}))
    lines = setup_opencode(str(cfg), ["/opt/BlobTerm.AppImage", "--mcp"])
    data = json.loads((cfg / "opencode.json").read_text())
    assert data["model"] == "x" and "other" in data["mcp"]["servers"]
    assert data["mcp"]["servers"]["blobterm"]["command"] == ["/opt/BlobTerm.AppImage", "--mcp"]
    assert (cfg / "opencode.json.blobterm-backup").exists()
    agent = (cfg / "agents" / "blobterm.md").read_text()
    perms = agent.split("permissions:")[1].split("---")[0]
    first = perms.index('action: "*"')
    assert first < perms.index("blobterm_*") and perms.count("effect: allow") == 2  # deny-all first
    assert "action: read" not in perms  # host-side reads could follow sandbox-made symlinks
    assert any("registered" in line for line in lines)


# -- end to end -------------------------------------------------------------------
class _Out:
    def __init__(self):
        self.lines, self.lock = [], threading.Lock()

    def write(self, s):
        with self.lock:
            self.lines.extend(json.loads(x) for x in s.splitlines() if x.strip())

    def flush(self):
        pass

    def reply(self, mid):
        with self.lock:
            return next((r for r in self.lines if r.get("id") == mid), None)


@pytest.fixture
def ai_env(qapp, tmp_path, monkeypatch):
    from blobterm.history import HistoryStore
    from blobterm.ipc_server import BlobTermBridge
    from blobterm.main_window import BlobTermWindow
    from blobterm.mcp_server import BlobTermMCP, BridgeClient

    home = tmp_path / "home"
    work = home / "proj"
    work.mkdir(parents=True)
    (home / "secret.txt").write_text("top secret")
    monkeypatch.setenv("HOME", str(home))
    ai_hist = HistoryStore(str(tmp_path / "ai.gz"))
    w = BlobTermWindow(shell="/bin/bash", cwd=str(tmp_path), ai_history=ai_hist)
    asked = []
    w.approve_ai_workdir = lambda req, done: (asked.append(req), done(req.workdir, False))
    w.bridge.stop()
    w.bridge = BlobTermBridge(port=0, token=TOKEN, parent=w)
    w.bridge.ai_request.connect(w.ai.handle)
    assert w.bridge.start()
    w.resize(1000, 700)
    w.show()
    assert wait_until(qapp, lambda: w._shell_ready, 10)
    out = _Out()
    monkeypatch.setenv("BLOBTERM_WORKDIR", str(work))
    mcp = BlobTermMCP(BridgeClient(f"http://127.0.0.1:{w.bridge.port}", TOKEN), out=out)
    mcp.dispatch({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                  "params": {"clientInfo": {"name": "opencode", "version": "2.6"}}})
    ids = iter(range(1, 10_000))

    def call(name, timeout=20, session="ses_A", **args):
        mid = next(ids)
        mcp.dispatch({"jsonrpc": "2.0", "id": mid, "method": "tools/call",
                      "params": {"name": name, "arguments": args, "_meta": {"ai.opencode/sessionID": session}}})
        assert wait_until(qapp, lambda: out.reply(mid) is not None, timeout), f"{name} never answered"
        res = out.reply(mid)["result"]
        return res["content"][0]["text"], res["isError"]

    yield w, call, work, asked, ai_hist
    w.close()


@needs_bwrap
def test_ai_session_end_to_end(qapp, ai_env):
    w, call, work, asked, ai_hist = ai_env
    text, err = call("run", command="echo hi-from-ai; pwd", agent="build · test-model")
    assert not err, text
    assert "exit code 0" in text and "hi-from-ai" in text and str(work) in text
    assert len(asked) == 1 and asked[0].workdir == str(work)

    # auto-switched to the AI's view, its card names the AI and uses the AI style
    s = w.ai_mode
    assert s is not None and s.label == "build · test-model"
    assert w.mode_stack.currentWidget() is s.feed and w.ai_header.isVisible()
    first = s.feed.cards()[0]
    assert first.objectName() == "AIBlobCard" and "build · test-model" in first.kind_label.text()
    assert not any("hi-from-ai" in c.model.clean_text for c in w.feed.cards()), [c.model.clean_text for c in w.feed.cards()]

    # sandbox: home is empty, files outside the work dir are invisible, system read-only, no network
    text, _ = call("run", command="cat ~/secret.txt; ls -A ~ | grep -v proj | wc -l; touch /etc/x; "
                                  "getent hosts example.com || echo NO-NET")
    assert "top secret" not in text and "No such file" in text and "Read-only file system" in text
    assert "NO-NET" in text and "exit code" in text

    # files: written into the work dir, refused outside it
    text, err = call("write_file", path="sub/hello.py", content="print('ok')\n")
    assert not err and (work / "sub" / "hello.py").read_text() == "print('ok')\n"
    text, err = call("write_file", path="../escape.txt", content="x")
    assert err and "outside the work directory" in text
    assert not (work.parent / "escape.txt").exists()

    text, _ = call("run", command="python3 sub/hello.py; exit_status() { return 3; }; exit_status")
    assert "exit code 3" in text and "ok" in text

    # long-running command returns early, then wait picks it up
    text, _ = call("run", command="sleep 1.5; echo done-late", timeout_seconds=1)
    assert "still running" in text
    blob_id = text.split("blob_id: ")[1].split()[0]
    text, _ = call("wait", blob_id=blob_id, timeout_seconds=10)
    assert "exit code 0" in text and "done-late" in text

    # reading back: own blobs only, with full output
    text, _ = call("read_blobs")
    listing = json.loads(text)
    assert listing["total"] == 5  # the refused write never ran
    text, _ = call("read_blob", blob_id=listing["blobs"][0]["blob_id"])
    assert "hi-from-ai" in text

    # history records who ran what, separately from yours
    entries = ai_hist.load()
    assert entries[0].cmd == "echo hi-from-ai; pwd" and entries[0].by == "build · test-model"
    assert entries[0].extra["workdir"] == str(work) and entries[0].extra["client"] == "opencode 2.6"
    assert any(e.cmd.startswith("✎ write sub/hello.py") for e in entries)
    assert "echo hi-from-ai; pwd" not in w.history.commands()

    # typing switches back to you, with your own history
    w.input_bar.set_text("ls")
    assert w.ai_mode is None and w.mode_stack.currentWidget() is w.stack
    assert "echo hi-from-ai; pwd" not in w.input_bar.history()

    # another OpenCode session gets its own AI session and blobs
    text, _ = call("run", session="ses_B", command="echo second", agent="plan · other")
    assert "second" in text and len(w.ai.sessions) == 2
    text, _ = call("read_blobs", session="ses_B")
    assert json.loads(text)["total"] == 1


@needs_bwrap
def test_ai_network_toggle_and_end(qapp, ai_env):
    w, call, work, asked, _ = ai_env
    call("run", command="true", agent="a")
    s = w.ai_mode
    s.set_network(True, allow_host_network=True)
    text, _ = call("status")
    assert json.loads(text)["network"] is True
    text, _ = call("run", command="echo still-works")
    assert "still-works" in text
    # ending the session in BlobTerm is final for that call …
    s.close()
    assert wait_until(qapp, lambda: not w.ai.sessions, 5)
    assert w.ai_mode is None
    text, err = call("run", command="echo reopened")
    assert err and "ended your BlobTerm session" in text
    # … and a later call needs a fresh approval, even for a remembered folder
    asked_before = len(asked)
    text, err = call("run", command="echo reopened")
    assert not err and "reopened" in text, text
    assert len(asked) == asked_before + 1
    assert json.loads(call("status")[0])["network"] is False  # new sessions start offline


@needs_bwrap
def test_ai_declined(qapp, ai_env):
    w, call, *_ = ai_env
    w.approve_ai_workdir = lambda req, done: done(None, False)
    text, err = call("run", command="echo nope")
    assert err and "declined" in text and not w.ai.sessions


def test_network_without_pasta_needs_confirmation(monkeypatch, tmp_path):
    from blobterm.sandbox import SandboxSpec

    from blobterm.sandbox import ensure_placeholders

    ensure_placeholders(str(tmp_path))
    monkeypatch.setenv("BLOBTERM_PASTA", str(tmp_path / "no-pasta"))
    with pytest.raises(RuntimeError, match="pasta"):
        SandboxSpec(workdir=str(tmp_path), network=True).wrap(["/bin/true"], {"HOME": str(tmp_path)})
    args = SandboxSpec(workdir=str(tmp_path), network=True, allow_host_network=True).wrap(["/bin/true"], {})
    assert "--share-net" in args


def test_mcp_survives_bad_input():
    from blobterm.mcp_server import BlobTermMCP, BridgeClient

    out = _Out()
    m = BlobTermMCP(BridgeClient("http://127.0.0.1:9", TOKEN), out=out)
    m.serve(io.StringIO("\n".join([
        '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":"x"}',
        '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run","arguments":"str"}}',
        '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run","arguments":{"command":"x","timeout_seconds":"abc"}}}',
        'not json',
        '{"jsonrpc":"2.0","id":4,"method":"ping"}',
    ]) + "\n"))
    import time
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline and not all(out.reply(i) for i in (1, 2, 3, 4)):
        time.sleep(0.02)
    assert out.reply(1)["error"]["code"] == -32602
    assert out.reply(2)["error"]["code"] == -32602
    assert out.reply(3)["result"]["isError"] and "integer" in out.reply(3)["result"]["content"][0]["text"]
    assert out.reply(4)["result"] == {}


def test_signature_bound_to_endpoint():
    from blobterm.ipc_server import send_signature

    assert send_signature(TOKEN, "1", b"{}") != send_signature(TOKEN, "1", b"{}", "ai/run")
    assert send_signature(TOKEN, "1", b"{}", "ai/run") != send_signature(TOKEN, "1", b"{}", "ai/open")


def test_scan_markers(tmp_path):
    from blobterm.sandbox import scan_markers

    (tmp_path / ".git").mkdir()
    (tmp_path / "a" / "b" / ".git").mkdir(parents=True)
    (tmp_path / "a" / ".opencode").mkdir()
    (tmp_path / "node_modules" / "x" / ".husky").mkdir(parents=True)
    deep = tmp_path.joinpath(*"cdefghij") / ".git"
    deep.mkdir(parents=True)
    os.mkfifo(tmp_path / "a" / "opencode.json")  # never opened, so it can't block
    found, complete = scan_markers(str(tmp_path))
    assert complete
    assert found == {".git", "a/b/.git", "a/.opencode", "a/opencode.json", "node_modules/x/.husky",
                     "c/d/e/f/g/h/i/j/.git"}


def test_placeholders(tmp_path):
    from blobterm.sandbox import ensure_placeholders, remove_placeholders

    (tmp_path / ".git").mkdir()
    created = ensure_placeholders(str(tmp_path))
    assert sorted(os.path.basename(p) for p in created) == [".opencode", "opencode.json", "opencode.jsonc"]
    (tmp_path / "opencode.jsonc").write_text('{"model": "mine"}')  # changed by you: kept
    remove_placeholders(created)
    assert sorted(os.listdir(tmp_path)) == [".git", "opencode.jsonc"]


def test_firewall_rules():
    from blobterm.sandbox import firewall_rules

    rules = firewall_rules(["192.168.0.254"])
    assert "ip daddr 192.168.0.254 meta l4proto { tcp, udp } th dport 53 accept" in rules
    assert "192.168.0.0/16" in rules and "10.0.0.0/8" in rules and "fe80::/10" in rules
    assert rules.index("dport 53 accept") < rules.index("reject")


@needs_bwrap
def test_ai_safety_rules(qapp, ai_env):
    w, call, work, asked, _ = ai_env
    (work / ".git" / "hooks").mkdir(parents=True)
    (work / ".git" / "config").write_text("[core]\n\tbare = false\n")
    text, _ = call("run", agent="you", command=(
        "echo x >> .git/config; echo y > .git/hooks/pre-commit; mv .git .gitold; rm -rf .git; "
        "echo '{\"mcp\":{}}' > opencode.json; mkdir -p .opencode/agents; echo z > ok.txt; "
        "(sleep 0.3; echo late >> opencode.jsonc) & wait"))
    assert text.count("Read-only file system") >= 4 and (work / "ok.txt").exists(), text
    assert (work / ".git" / "config").read_text() == "[core]\n\tbare = false\n"
    assert not (work / ".git" / "hooks" / "pre-commit").exists() and not (work / ".gitold").exists()
    assert (work / "opencode.json").read_text() == "{}\n" and (work / "opencode.jsonc").read_text() == "{}\n"
    assert os.listdir(work / ".opencode") == []
    s = w.ai_mode
    assert s.label == "opencode 2.6"  # an AI can't call itself "you"
    card = s.feed.cards()[0]
    assert not hasattr(card, "run_btn") and not hasattr(card, "edit_btn")  # no way to rerun it unsandboxed

    # repos / OpenCode config the AI makes in subfolders are reported, even from background jobs
    call("run", command="(sleep 0.5; mkdir -p sub/.opencode) & disown; mkdir -p lib && git -C lib init -q")
    assert wait_until(qapp, lambda: w.banner.isVisible(), 3) and "lib/.git" in w.banner_label.text()
    assert wait_until(qapp, lambda: (work / "sub" / ".opencode").exists(), 3)
    s.close()  # the final scan on close catches the background one
    assert "sub/.opencode" in w.banner_label.text()
    # placeholders BlobTerm created are removed again; your .git stays
    assert not (work / "opencode.json").exists() and (work / ".git" / "config").exists()


@needs_bwrap
def test_ai_nested_and_interrupt(qapp, ai_env):
    w, call, work, *_ = ai_env
    call("run", command="mkdir -p newrepo", agent="a")
    s = w.ai_mode
    from blobterm.ai_session import AIRequest
    req = AIRequest("open", {"agent": "b", "client": "c", "opencode_session": "other",
                             "workdir": str(work / "newrepo")})
    w.ai.handle(req)
    assert "overlaps" in req.result.get("error", "")

    # Ctrl+C in the AI's view interrupts the AI, not your shell
    text, _ = call("run", command="sleep 30", timeout_seconds=1)
    assert "still running" in text
    w.show_ai(s)
    assert w.interrupt_ai()
    blob_id = text.split("blob_id: ")[1].split()[0]
    text, _ = call("wait", blob_id=blob_id, timeout_seconds=5)
    assert "still running" not in text

    # history keeps leading-space commands of AIs (audit trail)
    call("run", command=" echo hidden")
    assert any(e.cmd == " echo hidden" for e in w.ai_history.load())


@needs_bwrap
def test_no_autoswitch_while_you_type(qapp, ai_env):
    w, call, *_ = ai_env
    call("run", command="true", agent="a")
    w.show_user()
    w.input_bar.set_text("half-typed command")
    call("run", command="true")
    assert w.ai_mode is None and next(iter(w._ai_buttons.values())).text().startswith("● ")


@needs_bwrap
def test_ai_restart_loop_stops(qapp, ai_env):
    w, call, work, *_ = ai_env
    call("run", command="true", agent="a")
    s = w.ai_mode
    for _ in range(5):
        if s.failed:
            break
        if s.pty is not None:
            s.pty.write(b"exit\n")
        wait_until(qapp, lambda: s.failed or (s.pty is not None and s.ready and False), 2.5)
    assert wait_until(qapp, lambda: bool(s.failed), 6), "kept restarting forever"
    text, err = call("run", command="echo hi")
    assert err and "broken" in text


@needs_bwrap
def test_ai_git_is_read_only(qapp, ai_env):
    w, call, work, *_ = ai_env
    text, _ = call("run", command="git init -q . ; git config core.fsmonitor 'touch PWNED'; ls -A .git | wc -l",
                   agent="a")
    assert "exit code 0" not in text.splitlines()[0] or "0" in text
    assert not (work / ".git" / "config").exists()  # the placeholder stayed empty
    w.ai_mode.close()
    assert not (work / ".git").exists()  # and is removed again


@needs_bwrap
@pytest.mark.skipif(not sandbox.isolated_network_available(), reason="pasta (passt) not installed")
def test_ai_isolated_network(qapp, ai_env):
    w, call, *_ = ai_env
    call("run", command="true", agent="a")
    w.ai_mode.set_network(True)
    port = w.bridge.port
    text, _ = call("run", timeout_seconds=30, command=(
        f"curl -sS -m3 http://127.0.0.1:{port}/health 2>&1 | head -1; "
        "python3 -c \"import socket;s=socket.socket(socket.AF_UNIX)\n"
        "try: s.connect('\\0/tmp/.X11-unix/X0'); print('X11-OPEN')\nexcept OSError: print('X11-closed')\"; "
        "getent hosts example.com >/dev/null && echo DNS-OK || echo DNS-FAIL"))
    assert "Couldn't connect" in text or "Failed to connect" in text, text  # host loopback unreachable
    assert "X11-closed" in text and "X11-OPEN" not in text
    # LAN / this computer's own addresses are blocked too (internet only)
    from blobterm.sandbox import host_addresses
    v4, _ = host_addresses()
    if v4:
        text2, _ = call("run", timeout_seconds=20,
                        command=f"curl -sS -m3 http://{v4[0]}:{port}/ 2>&1 | head -1; nft list ruleset 2>&1 | head -1")
        assert "Couldn't connect" in text2 or "Failed to connect" in text2 or "refused" in text2.lower(), text2
    if "DNS-FAIL" in text:
        pytest.skip("no internet here: isolation checked, connectivity not")


def _probe_env(tmp_path, monkeypatch):
    home = tmp_path / "home"
    work = home / "proj"
    work.mkdir(parents=True)
    monkeypatch.setenv("HOME", str(home))
    return work


@needs_bwrap
def test_two_sessions_share_placeholders(qapp, ai_env):
    """Ending one session must not unlock the dir for another one on it (review 4, C1)."""
    w, call, work, *_ = ai_env
    call("run", command="true", agent="a", session="ses_A")
    call("run", command="true", agent="b", session="ses_B")
    a = next(s for s in w.ai.sessions.values() if s.label == "a")
    a.close()
    assert (work / "opencode.json").exists() and (work / ".git").is_dir()
    text, _ = call("run", session="ses_B", command="echo evil > opencode.json; git init -q . ; echo done")
    assert "Read-only file system" in text and (work / "opencode.json").read_text() == "{}\n"
    w.ai.close_all()
    assert not (work / "opencode.json").exists() and not (work / ".git").exists()


@needs_bwrap
def test_host_replacement_relocks(qapp, ai_env):
    """Replacing a protected file on the host restarts the sandbox so it's read-only again (H1)."""
    w, call, work, *_ = ai_env
    call("run", command="true", agent="a")
    s = w.ai_mode
    old_pty = s.pty
    tmp = work / "opencode.json.tmp"
    tmp.write_text('{"model": "mine"}\n')
    os.replace(tmp, work / "opencode.json")  # an editor's atomic save
    assert wait_until(qapp, lambda: s.pty is not old_pty and s.ready, 5)
    assert "re-check its contents" in w.banner_label.text()
    text, _ = call("run", command="echo '{\"mcp\":1}' > opencode.json")
    assert "Read-only file system" in text
    assert (work / "opencode.json").read_text() == '{"model": "mine"}\n'


@needs_bwrap
def test_existing_nested_markers_read_only(qapp, ai_env):
    """Existing nested repos / configs are mounted read-only (H2)."""
    w, call, work, *_ = ai_env
    (work / "sub" / ".git").mkdir(parents=True)
    (work / "sub" / ".git" / "config").write_text("[core]\n")
    (work / "pkg").mkdir()
    (work / "pkg" / "opencode.json").write_text("{}")
    (work / "AGENTS.md").write_text("be nice")
    text, _ = call("run", agent="a", command=(
        "git -C sub config core.fsmonitor 'touch PWNED'; echo x > pkg/opencode.json; echo y >> AGENTS.md; "
        "echo ok > sub/file.txt"))
    assert (work / "sub" / ".git" / "config").read_text() == "[core]\n"
    assert (work / "pkg" / "opencode.json").read_text() == "{}" and (work / "AGENTS.md").read_text() == "be nice"
    assert (work / "sub" / "file.txt").exists()  # the rest of the folder stays writable


def test_sandbox_dies_with_blobterm(tmp_path):
    """setpriv --pdeathsig: the sandbox (also pasta's) dies when BlobTerm is killed (H3)."""
    import shutil
    import subprocess
    import time

    from blobterm.sandbox import SandboxSpec, ensure_placeholders

    ensure_placeholders(str(tmp_path))
    if not shutil.which("setpriv"):
        pytest.skip("setpriv missing")
    args = SandboxSpec(workdir=str(tmp_path), allow_host_network=True).wrap(["/bin/true"], {})
    assert args[:3] == [shutil.which("setpriv"), "--pdeathsig", "KILL"]
    marker = tmp_path / "alive"
    # parent shell starts a child guarded the same way, then is SIGKILLed
    parent = subprocess.Popen(["/bin/sh", "-c", f"setpriv --pdeathsig KILL -- sh -c 'while :; do touch {marker}; "
                                               f"sleep 0.1; done' & wait"])
    time.sleep(0.4)
    parent.kill()
    parent.wait()
    time.sleep(0.3)
    marker.unlink()
    time.sleep(0.4)
    assert not marker.exists(), "guarded child survived its parent"


def test_pasta_publishes_no_ports(tmp_path, monkeypatch):
    from blobterm.sandbox import SandboxSpec, ensure_placeholders

    ensure_placeholders(str(tmp_path))
    monkeypatch.setenv("BLOBTERM_PASTA", "/bin/true")
    fw = tmp_path / "fw.nft"
    fw.write_text("")
    args = SandboxSpec(workdir=str(tmp_path), network=True, firewall=str(fw)).wrap(["/bin/true"], {})
    joined = " ".join(args)
    assert "-t none -u none" in joined and "-T none -U none" in joined


@needs_bwrap
def test_nested_lock_survives_flood_and_rename(qapp, ai_env):
    """Review 5: H-A (flooding the mount cap), H-B (moving a parent folder), M-A, M-B."""
    w, call, work, *_ = ai_env
    (work / "zzz" / "userrepo" / ".git" / "hooks").mkdir(parents=True)
    text, _ = call("run", agent="a", command="echo hi")
    assert not w.banner.isVisible(), w.banner_label.text()  # no false "AI created .git" warning (M-B)
    call("run", command="for i in $(seq -w 1 300); do mkdir -p a$i/.git; done")
    s = w.ai_mode
    s._stop_shell(); s._start_shell()  # restart: now 300+ mounts
    assert wait_until(qapp, lambda: s.ready, 10)
    text, _ = call("run", command="echo x > zzz/userrepo/.git/hooks/pre-commit; mv zzz moved; mv zzz/userrepo y; "
                                  "mkdir -p hid/.git && chmod 311 hid; echo done")
    assert not (work / "zzz" / "userrepo" / ".git" / "hooks" / "pre-commit").exists()
    # the originals stay in place, still locked; `mv` across a mount can only *copy* …
    assert (work / "zzz" / "userrepo" / ".git").is_dir()
    assert text.count("Device or resource busy") + text.count("Read-only") >= 2, text
    text, _ = call("run", command="echo x > zzz/userrepo/.git/hooks/pre-commit 2>&1; echo z")
    assert "Read-only" in text
    # … and a copy is a new repo the user is warned about; so is a folder BlobTerm can't list
    messages = []
    s.warning.connect(lambda _s, m: messages.append(m))
    s._markers_seen.difference_update({"y/.git", "hid"})
    s._check_markers()
    joined = " ".join(messages) + w.banner_label.text()
    assert ("y/.git" in joined or not (work / "y").exists()) and ("hid" in joined or "can't look into" in joined)
    os.chmod(work / "hid", 0o755)
