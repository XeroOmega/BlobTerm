"""Localhost bridge so the "Send to BlobTerm" Firefox extension can hand
code blobs to the running terminal.

Endpoints (``127.0.0.1:47321`` only):

* ``OPTIONS *``     – CORS preflight (answered only for extension origins)
* ``GET /health``   – ``{"status": "ok", "app": "BlobTerm"}``
* ``POST /send``    – ``{"code": "...", "action": "load" | "run" | "save_file"}``

Security.  ``"run"`` executes code, so only the paired extension may send.

* **Pairing secret** – a random token in ``~/.config/blobterm/bridge-token``
  (``0600``), pasted once into the extension's options.  It never crosses the
  wire:

  - ``GET /health?challenge=<hex>`` answers with
    ``proof = HMAC(token, "blobterm-server:" + challenge)`` so the extension
    can verify it is talking to *this* BlobTerm (not another local user or
    program squatting on the port) before sending anything;
  - ``POST /send`` must carry ``X-BlobTerm-Time`` (unix seconds) and
    ``X-BlobTerm-Signature = HMAC(token, "blobterm-send:" + time + ":" + body)``;
    old timestamps and replayed signatures are rejected.

  This stops other local users, sandboxed apps sharing the network, other
  browser extensions and web pages alike.
* ``Host`` must be ``127.0.0.1:<port>`` / ``localhost:<port>`` (DNS rebinding).
* ``Origin`` must be absent or a browser-extension origin, and every request
  needs the ``X-BlobTerm-Client`` header (so ``<img>``/form requests from web
  pages are refused without even revealing that BlobTerm is running).
"""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import re
import secrets
import threading
import time
from urllib.parse import parse_qs, urlsplit
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Optional

from PySide6.QtCore import QObject, Signal

DEFAULT_HOST = "127.0.0.1"
DEFAULT_PORT = 47321
ACTIONS = ("load", "run", "save_file")
AI_OPS = ("open", "run", "wait", "write_file", "read_blob", "read_blobs", "status", "interrupt")
CLIENT_HEADER = "X-BlobTerm-Client"
TIME_HEADER = "X-BlobTerm-Time"
SIGNATURE_HEADER = "X-BlobTerm-Signature"
MAX_BODY = 8 * 1024 * 1024
MAX_CLOCK_SKEW = 120  # seconds
MAX_AI_WAITING = 64   # concurrent long-polling AI requests
_HEX_RE = re.compile(r"^[0-9a-fA-F]{16,128}$")


def default_token_path() -> str:
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.join(os.path.expanduser("~"), ".config")
    return os.path.join(config, "blobterm", "bridge-token")


def load_or_create_token(path: Optional[str] = None) -> str:
    """Read the pairing token, creating a new random one (``0600``) if needed."""
    path = path or default_token_path()
    try:
        with open(path, encoding="ascii") as f:
            token = f.read().strip()
        if _HEX_RE.match(token) and len(token) >= 32:
            return token
    except (FileNotFoundError, UnicodeDecodeError):
        pass
    os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
    token = secrets.token_hex(32)
    fd = os.open(path + ".tmp", os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="ascii") as f:
        f.write(token + "\n")
    os.replace(path + ".tmp", path)
    return token


def sign(token: str, message: bytes) -> str:
    return hmac.new(token.encode("ascii"), message, hashlib.sha256).hexdigest()


def server_proof(token: str, challenge: str) -> str:
    return sign(token, b"blobterm-server:" + challenge.encode("ascii"))


def send_signature(token: str, timestamp: str, body: bytes, scope: str = "send") -> str:
    """``scope`` is ``"send"`` (Firefox) or ``"ai/<op>"``, so a body signed for one endpoint is useless on another."""
    prefix = b"blobterm-send:" if scope == "send" else b"blobterm-" + scope.encode("ascii") + b":"
    return sign(token, prefix + timestamp.encode("ascii") + b":" + body)
_EXTENSION_SCHEMES = ("moz-extension://", "chrome-extension://")


def origin_allowed(origin: Optional[str]) -> bool:
    """No Origin (curl, scripts) or a browser-extension origin."""
    if origin is None or origin == "":
        return True
    return origin.startswith(_EXTENSION_SCHEMES)


class _Handler(BaseHTTPRequestHandler):
    server_version = "BlobTermBridge/1.2"
    protocol_version = "HTTP/1.1"
    timeout = 15  # seconds per socket operation (slow / stalled clients)
    bridge: "BlobTermBridge"  # injected per server via a subclass

    def log_message(self, format: str, *args) -> None:  # noqa: A002 - silence stderr spam
        pass

    # -- helpers ---------------------------------------------------------
    def _host_ok(self) -> bool:
        host = (self.headers.get("Host") or "").strip().lower()
        port = self.server.server_address[1]
        return host in (f"127.0.0.1:{port}", f"localhost:{port}")

    def _cors_headers(self) -> None:
        origin = self.headers.get("Origin")
        if origin and origin_allowed(origin):
            self.send_header("Access-Control-Allow-Origin", origin)
            self.send_header("Vary", "Origin")
            self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
            self.send_header("Access-Control-Allow-Headers",
                             f"Content-Type, {CLIENT_HEADER}, {TIME_HEADER}, {SIGNATURE_HEADER}")
            self.send_header("Access-Control-Max-Age", "600")

    def _reply(self, status: int, payload: Optional[dict] = None) -> None:
        body = json.dumps(payload).encode("utf-8") if payload is not None else b""
        self.send_response(status)
        self._cors_headers()
        self.send_header("Cache-Control", "no-store")
        if payload is not None:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def _guard(self) -> bool:
        if not self._host_ok():
            self._reply(403, {"error": "bad host"})
            return False
        if not origin_allowed(self.headers.get("Origin")):
            self._reply(403, {"error": "origin not allowed"})
            return False
        return True

    # -- verbs -------------------------------------------------------------
    def _client_ok(self) -> bool:
        if not self.headers.get(CLIENT_HEADER):
            self._reply(403, {"error": f"missing {CLIENT_HEADER} header"})
            return False
        return True

    def do_OPTIONS(self) -> None:  # noqa: N802
        if self._guard():
            self._reply(204)

    def do_GET(self) -> None:  # noqa: N802
        if not self._guard() or not self._client_ok():
            return
        url = urlsplit(self.path)
        if url.path != "/health":
            self._reply(404, {"error": "not found"})
            return
        reply = {"status": "ok", "app": "BlobTerm"}
        challenge = (parse_qs(url.query).get("challenge") or [""])[0]
        if challenge:
            if not _HEX_RE.match(challenge):
                self._reply(400, {"error": "challenge must be 16-128 hex characters"})
                return
            reply["proof"] = server_proof(self.bridge.token, challenge)
        self._reply(200, reply)

    def do_POST(self) -> None:  # noqa: N802
        if not self._guard() or not self._client_ok():
            return
        path = self.path.split("?")[0]
        ai_op = path[len("/ai/"):] if path.startswith("/ai/") else None
        if path != "/send" and ai_op not in AI_OPS:
            self._reply(404, {"error": "not found"})
            return
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            length = -1
        if length <= 0 or length > MAX_BODY:
            self.close_connection = True
            self._reply(413 if length > MAX_BODY else 400, {"error": "bad or missing body"})
            return
        try:
            raw = self.rfile.read(length)
        except OSError:
            self.close_connection = True
            return
        problem = self.bridge.check_signature(self.headers.get(TIME_HEADER, ""),
                                              self.headers.get(SIGNATURE_HEADER, ""), raw,
                                              "send" if ai_op is None else f"ai/{ai_op}")
        if problem:
            self._reply(401, {"error": problem})
            return
        try:
            data = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._reply(400, {"error": "body must be JSON"})
            return
        if ai_op is not None:
            self._handle_ai(ai_op, data)
            return
        code = data.get("code") if isinstance(data, dict) else None
        action = data.get("action", "load") if isinstance(data, dict) else None
        if not isinstance(code, str) or not code.strip():
            self._reply(400, {"error": "'code' must be a non-empty string"})
            return
        if action not in ACTIONS:
            self._reply(400, {"error": f"'action' must be one of {', '.join(ACTIONS)}"})
            return
        # Emitted from the server thread; Qt queues it to the GUI thread.
        self.bridge.payload_received.emit(code, action)
        self._reply(200, {"status": "ok", "action": action, "chars": len(code)})


    def _handle_ai(self, op: str, data) -> None:
        from blobterm.ai_session import AIRequest  # local import: keeps this module light

        if not isinstance(data, dict):
            self._reply(400, {"error": "body must be a JSON object"})
            return
        if op == "open":
            limit = 900.0  # the user may take a while to approve the work dir
        elif op in ("run", "wait", "write_file"):
            try:
                limit = max(1, min(int(data.get("timeout_seconds") or 120), 1800)) + 30.0
            except (TypeError, ValueError):
                self._reply(400, {"error": "timeout_seconds must be an integer"})
                return
        else:
            limit = 30.0
        with self.bridge._ai_lock:
            if self.bridge._ai_waiting >= MAX_AI_WAITING:
                self._reply(503, {"error": "too many AI requests waiting"})
                return
            self.bridge._ai_waiting += 1
        try:
            request = AIRequest(op, data)
            self.bridge.ai_request.emit(request)  # queued to the GUI thread
            answered = request.wait(limit)
        finally:
            with self.bridge._ai_lock:
                self.bridge._ai_waiting -= 1
        if not answered:
            request.expired = True
            self._reply(504, {"error": "BlobTerm did not answer in time"})
            return
        self._reply(200, request.result)


class BlobTermBridge(QObject):
    """Runs the HTTP bridge in a daemon thread and re-emits payloads as a Qt signal."""

    payload_received = Signal(str, str)  # code, action
    ai_request = Signal(object)          # blobterm.ai_session.AIRequest

    def __init__(self, host: str = DEFAULT_HOST, port: int = DEFAULT_PORT,
                 parent: Optional[QObject] = None, token: Optional[str] = None) -> None:
        super().__init__(parent)
        self.token = token or load_or_create_token()
        self._seen: dict[str, float] = {}  # signature -> expiry (replay protection)
        self._seen_lock = threading.Lock()
        self._ai_lock = threading.Lock()
        self._ai_waiting = 0
        self.host = host
        self._requested_port = port
        self._server: Optional[ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.error: Optional[str] = None

    @property
    def running(self) -> bool:
        return self._server is not None

    def check_signature(self, timestamp: str, signature: str, body: bytes, scope: str = "send") -> Optional[str]:
        """``None`` if the request is authentic, else a short reason."""
        if not timestamp or not signature:
            return "not paired: open the extension options and paste the BlobTerm pairing code"
        try:
            ts = int(timestamp)
        except ValueError:
            return "bad timestamp"
        now = time.time()
        if abs(now - ts) > MAX_CLOCK_SKEW:
            return "request expired (check the system clock)"
        expected = send_signature(self.token, timestamp, body, scope)
        if not hmac.compare_digest(expected, signature.lower()):
            return "bad signature: the pairing code in the extension doesn't match"
        with self._seen_lock:
            for sig, expiry in list(self._seen.items()):
                if expiry < now:
                    del self._seen[sig]
            if expected in self._seen:
                return "replayed request"
            self._seen[expected] = now + 2 * MAX_CLOCK_SKEW
        return None

    @property
    def port(self) -> int:
        return self._server.server_address[1] if self._server else self._requested_port

    def start(self) -> bool:
        """Start listening; returns False (and sets :attr:`error`) if the port is taken."""
        if self._server is not None:
            return True
        handler = type("BlobTermHandler", (_Handler,), {"bridge": self})
        try:
            server = ThreadingHTTPServer((self.host, self._requested_port), handler)
        except OSError as exc:
            self.error = f"{self.host}:{self._requested_port} unavailable ({exc.strerror or exc})"
            return False
        server.daemon_threads = True
        self._server = server
        self.error = None
        self._thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.25},
                                        name="blobterm-bridge", daemon=True)
        self._thread.start()
        return True

    def stop(self) -> None:
        server, self._server = self._server, None
        if server is not None:
            server.shutdown()
            server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=2)
            self._thread = None
