"""MCP server that lets AI agents (OpenCode, …) use BlobTerm.

OpenCode starts it over stdio (``blobterm --mcp`` or
``python -m blobterm.mcp_server``).  It forwards tool calls to the running
BlobTerm through the authenticated localhost bridge (pairing token from
``~/.config/blobterm/bridge-token``, HMAC-signed requests).

Every OpenCode session gets its own AI session in BlobTerm: a sandboxed shell
confined to a work directory the user approves (default: the directory
OpenCode runs the server in, or ``$BLOBTERM_WORKDIR``).  The agent sees only
its own blobs.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import secrets
import sys
import threading
import time
import urllib.error
import urllib.request
from typing import Any, Optional

PROTOCOL_VERSIONS = ("2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05")
from blobterm import __version__ as SERVER_VERSION

INSTRUCTIONS = """\
BlobTerm gives you a real shell, shown live to the user as "blobs" in their terminal.
- Use blobterm `run` for every shell command. Commands run in a bubblewrap sandbox:
  only your work directory (see `status`) is visible and writable inside the home directory;
  system directories are read-only; anything written elsewhere is discarded.
  Network access is OFF unless the user turns it on in BlobTerm – don't try to bypass it.
- Use `write_file` to create or replace files (paths relative to the work directory).
- git is read-only for you (status/diff/log work); .git and OpenCode config files are locked.
- Long commands: `run` returns after timeout_seconds with running=true; then call `wait`.
- `read_blobs` / `read_blob` show your earlier commands and their full output. You can only see your own blobs.
- Pass `agent` (your agent name and model, e.g. "build · claude-opus-5-5") on your first call so the
  user's history shows who ran each command.
"""

_AGENT_PROP = {"agent": {"type": "string",
                         "description": "Your agent name and model, shown to the user and kept in BlobTerm's AI history."}}

TOOLS = [
    {
        "name": "run",
        "description": "Run a shell command (or a multi-line bash script) in your sandboxed BlobTerm session "
                       "and return its exit code and output.",
        "inputSchema": {"type": "object", "properties": {
            "command": {"type": "string", "description": "Shell command or multi-line bash script."},
            "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 1800, "default": 120,
                                "description": "Return after this long even if still running (it keeps running)."},
            **_AGENT_PROP}, "required": ["command"]},
    },
    {
        "name": "wait",
        "description": "Wait for a still-running blob to finish and return its output.",
        "inputSchema": {"type": "object", "properties": {
            "blob_id": {"type": "string"},
            "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 1800, "default": 120},
            **_AGENT_PROP}, "required": ["blob_id"]},
    },
    {
        "name": "write_file",
        "description": "Create or overwrite a text file inside your work directory.",
        "inputSchema": {"type": "object", "properties": {
            "path": {"type": "string", "description": "Path relative to the work directory."},
            "content": {"type": "string"}, **_AGENT_PROP}, "required": ["path", "content"]},
    },
    {
        "name": "read_blobs",
        "description": "List your most recent blobs (commands with exit codes).",
        "inputSchema": {"type": "object", "properties": {
            "last": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10}, **_AGENT_PROP}},
    },
    {
        "name": "read_blob",
        "description": "Read the full output of one of your blobs (paged by character offset).",
        "inputSchema": {"type": "object", "properties": {
            "blob_id": {"type": "string"}, "offset": {"type": "integer", "minimum": 0, "default": 0},
            **_AGENT_PROP}, "required": ["blob_id"]},
    },
    {
        "name": "status",
        "description": "Show your session: work directory, current directory, network on/off, running blob.",
        "inputSchema": {"type": "object", "properties": {**_AGENT_PROP}},
    },
    {
        "name": "interrupt",
        "description": "Send Ctrl+C to your running command.",
        "inputSchema": {"type": "object", "properties": {**_AGENT_PROP}},
    },
]
_TOOL_NAMES = {t["name"] for t in TOOLS}


def token_path() -> str:
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.join(os.path.expanduser("~"), ".config")
    return os.path.join(config, "blobterm", "bridge-token")


class BridgeError(Exception):
    pass


class BridgeClient:
    def __init__(self, base_url: Optional[str] = None, token: Optional[str] = None) -> None:
        self.base_url = (base_url or os.environ.get("BLOBTERM_BRIDGE_URL") or "http://127.0.0.1:47321").rstrip("/")
        self._token = token

    @property
    def token(self) -> str:
        if self._token is None:
            try:
                with open(token_path(), encoding="ascii") as f:
                    self._token = f.read().strip()
            except OSError:
                raise BridgeError("BlobTerm isn't set up yet: start BlobTerm once so it creates its pairing token")
        return self._token

    def _sign(self, message: bytes) -> str:
        return hmac.new(self.token.encode("ascii"), message, hashlib.sha256).hexdigest()

    def verify_server(self) -> None:
        challenge = secrets.token_hex(16)
        req = urllib.request.Request(f"{self.base_url}/health?challenge={challenge}",
                                     headers={"X-BlobTerm-Client": "mcp"})
        try:
            with urllib.request.urlopen(req, timeout=5) as r:
                body = json.loads(r.read())
        except (urllib.error.URLError, OSError, ValueError):
            raise BridgeError("BlobTerm is not running – ask the user to start BlobTerm")
        expected = self._sign(b"blobterm-server:" + challenge.encode())
        if not hmac.compare_digest(str(body.get("proof", "")), expected):
            raise BridgeError("the program on the BlobTerm port is not the user's BlobTerm (pairing check failed)")

    def call(self, op: str, params: dict, timeout: float) -> dict:
        # A fresh nonce makes identical calls in the same second distinct (the bridge rejects replays).
        body = json.dumps({**params, "_nonce": secrets.token_hex(8)}).encode("utf-8")
        ts = str(int(time.time()))
        headers = {"Content-Type": "application/json", "X-BlobTerm-Client": "mcp", "X-BlobTerm-Time": ts,
                   "X-BlobTerm-Signature": self._sign(f"blobterm-ai/{op}:".encode() + ts.encode() + b":" + body)}
        req = urllib.request.Request(f"{self.base_url}/ai/{op}", data=body, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                data = json.loads(r.read())
        except ValueError:
            raise BridgeError("BlobTerm sent an unreadable reply")
        except urllib.error.HTTPError as exc:
            try:
                detail = json.loads(exc.read()).get("error", "")
            except ValueError:
                detail = ""
            raise BridgeError(f"BlobTerm refused ({exc.code}): {detail}")
        except (urllib.error.URLError, OSError):
            raise BridgeError("BlobTerm is not running – ask the user to start BlobTerm")
        if not isinstance(data, dict):
            raise BridgeError("BlobTerm sent an unexpected reply")
        return data


class BlobTermMCP:
    def __init__(self, client: Optional[BridgeClient] = None, out=None) -> None:
        self.client = client or BridgeClient()
        self.out = out or sys.stdout
        self._write_lock = threading.Lock()
        self._sessions: dict[str, str] = {}   # opencode session id -> BlobTerm AI session
        self._labels: dict[str, str] = {}
        self._session_lock = threading.Lock()          # guards the dicts only
        self._open_locks: dict[str, threading.Lock] = {}  # one per OpenCode session
        self.client_name = "AI"
        self.instance = secrets.token_hex(4)
        self.workdir = os.path.abspath(os.environ.get("BLOBTERM_WORKDIR") or os.getcwd())
        self.default_agent = os.environ.get("BLOBTERM_AGENT", "")

    # -- JSON-RPC plumbing ----------------------------------------------------
    def send(self, message: dict) -> None:
        line = json.dumps(message, ensure_ascii=False)
        with self._write_lock:
            self.out.write(line + "\n")
            self.out.flush()

    def serve(self, stream=None) -> None:
        stream = stream or sys.stdin
        for raw in stream:
            raw = raw.strip()
            if not raw:
                continue
            try:
                msg = json.loads(raw)
            except ValueError:
                self.send({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "parse error"}})
                continue
            for item in msg if isinstance(msg, list) else [msg]:
                if isinstance(item, dict):
                    try:
                        self.dispatch(item)
                    except Exception as exc:  # never let one bad message kill the server
                        if item.get("id") is not None:
                            self.send({"jsonrpc": "2.0", "id": item.get("id"),
                                       "error": {"code": -32603, "message": f"internal error: {exc}"}})

    def dispatch(self, msg: dict) -> None:
        method, mid = msg.get("method"), msg.get("id")
        if method is None:
            return  # a response to something we never send
        params = msg.get("params") or {}
        if not isinstance(params, dict):
            if mid is not None:
                self.send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "params must be an object"}})
            return
        if method == "tools/call" and mid is not None:
            threading.Thread(target=self._call_thread, args=(mid, params), daemon=True).start()
            return
        try:
            result = self.handle(method, params)
        except _RpcError as exc:
            if mid is not None:
                self.send({"jsonrpc": "2.0", "id": mid, "error": {"code": exc.code, "message": str(exc)}})
            return
        if mid is not None:
            self.send({"jsonrpc": "2.0", "id": mid, "result": result})

    def handle(self, method: str, params: dict) -> Any:
        if method == "initialize":
            info = params.get("clientInfo") or {}
            name = str(info.get("name") or "AI")
            self.client_name = f"{name} {info.get('version', '')}".strip()
            requested = params.get("protocolVersion")
            version = requested if requested in PROTOCOL_VERSIONS else PROTOCOL_VERSIONS[1]
            return {"protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": "blobterm", "version": SERVER_VERSION},
                    "instructions": INSTRUCTIONS}
        if method == "ping":
            return {}
        if method == "tools/list":
            return {"tools": TOOLS}
        if method.startswith("notifications/"):
            return None
        raise _RpcError(-32601, f"method not found: {method}")

    def _call_thread(self, mid, params: dict) -> None:
        name = params.get("name")
        args = params.get("arguments") or {}
        meta = params.get("_meta") or {}
        if name not in _TOOL_NAMES or not isinstance(args, dict) or not isinstance(meta, dict):
            self.send({"jsonrpc": "2.0", "id": mid,
                       "error": {"code": -32602, "message": f"unknown tool or bad arguments: {name}"}})
            return
        oc_session = str(meta.get("ai.opencode/sessionID") or "default")
        try:
            text, is_error = self.call_tool(name, args, oc_session), False
        except BridgeError as exc:
            text, is_error = f"BlobTerm: {exc}", True
        except Exception as exc:  # bad argument types etc. – always answer
            text, is_error = f"BlobTerm: bad request: {exc}", True
        self.send({"jsonrpc": "2.0", "id": mid,
                   "result": {"content": [{"type": "text", "text": text}], "isError": is_error}})

    # -- tools -----------------------------------------------------------------
    def _session(self, oc_session: str, agent: str) -> str:
        with self._session_lock:
            if agent:
                self._labels[oc_session] = agent[:60]
            sid = self._sessions.get(oc_session)
            if sid:
                return sid
            lock = self._open_locks.setdefault(oc_session, threading.Lock())
        with lock:  # other OpenCode sessions aren't blocked while this one awaits approval
            with self._session_lock:
                sid = self._sessions.get(oc_session)
            if sid:
                return sid
            self.client.verify_server()
            label = self._labels.get(oc_session) or self.default_agent or self.client_name
            res = self.client.call("open", {"agent": label, "client": self.client_name, "instance": self.instance,
                                            "opencode_session": oc_session, "workdir": self.workdir}, timeout=960)
            if "error" in res or not isinstance(res.get("session"), str):
                raise BridgeError(str(res.get("error") or "BlobTerm did not open a session"))
            with self._session_lock:
                self._sessions[oc_session] = res["session"]
            return res["session"]

    def call_tool(self, name: str, args: dict, oc_session: str) -> str:
        agent = str(args.get("agent") or "")
        try:
            timeout = float(max(1, min(int(args.get("timeout_seconds") or 120), 1800))) + 90
        except (TypeError, ValueError):
            raise BridgeError("timeout_seconds must be an integer")
        for attempt in (1, 2):
            sid = self._session(oc_session, agent)
            params = {k: v for k, v in args.items() if k != "agent"}
            params["session"] = sid
            res = self.client.call(name, params, timeout=timeout)
            err = str(res.get("error", ""))
            if "ended by the user" in err:
                with self._session_lock:
                    self._sessions.pop(oc_session, None)
                raise BridgeError("the user ended your BlobTerm session. Don't retry unless the user asks you to; "
                                  "a new call will ask them to approve a new session.")
            if "unknown or ended session" in err and attempt == 1:
                with self._session_lock:
                    self._sessions.pop(oc_session, None)  # BlobTerm restarted: open a new one
                continue
            break
        if "error" in res:
            raise BridgeError(res["error"])
        return format_result(name, res)


class _RpcError(Exception):
    def __init__(self, code: int, message: str) -> None:
        super().__init__(message)
        self.code = code


def format_result(tool: str, res: dict) -> str:
    if tool in ("run", "wait", "write_file", "read_blob") and "blob_id" in res:
        state = "still running" if res.get("running") else f"exit code {res.get('exit_code')}"
        lines = [f"{state}  ({res.get('duration_s', 0)} s)   blob_id: {res['blob_id']}   cwd: {res.get('cwd', '')}"]
        if res.get("note"):
            lines.append(f"note: {res['note']}")
        if tool == "read_blob" and res.get("next_offset") is not None:
            lines.append(f"(showing chars {res['offset']}–{res['next_offset']} of {res['total_chars']}; "
                         f"call read_blob with offset={res['next_offset']} for more)")
        elif res.get("output_truncated"):
            lines.append("(output truncated – use read_blob to page through all of it)")
        lines.append("--- output ---")
        lines.append(res.get("output", "").rstrip("\n") or "(no output)")
        return "\n".join(lines)
    return json.dumps(res, indent=1, ensure_ascii=False)


def main() -> int:
    try:
        BlobTermMCP().serve()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())


# -- OpenCode setup ----------------------------------------------------------------
AGENT_MD = """\
---
description: Works only through BlobTerm's sandboxed shell, shown live to you as blobs
mode: primary
permissions:
  # Deny everything (own shell, edits, file reads on the host, subagents,
  # other MCP servers, web …), then allow only BlobTerm and asking you.
  # It reads files with `cat` etc. inside the sandbox instead.
  - action: "*"
    resource: "*"
    effect: deny
  - action: blobterm_*
    resource: "*"
    effect: allow
  - action: question
    resource: "*"
    effect: allow
---

You work in the user's BlobTerm terminal. Run every shell command (including
reading files: cat, ls, grep, find) with the blobterm_run tool and create files
with blobterm_write_file; your own shell, file and edit tools are disabled.
Git is read-only for you (status/diff/log work; the user makes commits). Your commands run in a sandbox that only exposes the
project work directory; system directories are read-only and the network is off
unless the user enables it. Do not try to get around the sandbox.

On your first BlobTerm call pass `agent` as "<your agent name> · <your model>"
so the user's history shows who ran each command.
"""


def mcp_command() -> list[str]:
    """How OpenCode should start this server."""
    appimage = os.environ.get("APPIMAGE")
    if appimage:
        return [appimage, "--mcp"]
    if getattr(sys, "frozen", False):
        return [sys.executable, "--mcp"]
    return [sys.executable, "-m", "blobterm.mcp_server"]


def opencode_config_dir() -> str:
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.join(os.path.expanduser("~"), ".config")
    return os.path.join(config, "opencode")


def setup_opencode(config_dir: Optional[str] = None, command: Optional[list[str]] = None) -> list[str]:
    """Register the MCP server in OpenCode's global config and add the ``blobterm`` agent.

    Returns a list of human-readable lines describing what was done.
    """
    config_dir = config_dir or opencode_config_dir()
    command = command or mcp_command()
    os.makedirs(config_dir, exist_ok=True)
    done: list[str] = []
    path = next((os.path.join(config_dir, n) for n in ("opencode.json", "opencode.jsonc")
                 if os.path.exists(os.path.join(config_dir, n))), os.path.join(config_dir, "opencode.json"))
    server = {"type": "local", "command": command, "protocol": "legacy", "codemode": False,
              "timeout": {"execution": 2_100_000}}
    try:
        with open(path, encoding="utf-8") as f:
            text = f.read()
    except FileNotFoundError:
        text = ""
    try:
        config = json.loads(text) if text.strip() else {"$schema": "https://opencode.ai/config.json"}
    except ValueError:
        snippet = json.dumps({"mcp": {"servers": {"blobterm": server}}}, indent=2)
        done.append(f"! {path} has comments, so it was not changed. Add this to it:\n{snippet}")
    else:
        if not isinstance(config, dict):
            config = {}
        if text:
            backup = path + ".blobterm-backup"
            if os.path.exists(backup):  # keep the very first backup (the original config)
                backup = f"{path}.blobterm-backup-{time.strftime('%Y%m%d-%H%M%S')}"
            mode = os.stat(path).st_mode & 0o777
            fd = os.open(backup, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                f.write(text)
            done.append(f"backed up {path} → {backup}")
        else:
            mode = 0o600
        mcp = config.get("mcp")
        if not isinstance(mcp, dict):
            mcp = config["mcp"] = {}
        if not isinstance(mcp.get("servers"), dict):
            mcp["servers"] = {}
        mcp["servers"]["blobterm"] = server
        tmp = path + ".tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode)
        os.fchmod(fd, mode)  # keep a private (0600) config private
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(config, f, indent=2, ensure_ascii=False)
            f.write("\n")
        os.replace(tmp, path)
        done.append(f"registered MCP server 'blobterm' in {path}: {' '.join(command)}")
    agents = os.path.join(config_dir, "agents")
    os.makedirs(agents, exist_ok=True)
    agent_path = os.path.join(agents, "blobterm.md")
    with open(agent_path, "w", encoding="utf-8") as f:
        f.write(AGENT_MD)
    done.append(f"wrote agent 'blobterm' → {agent_path} (OpenCode's own shell/edit tools disabled)")
    return done
