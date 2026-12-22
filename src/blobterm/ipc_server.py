"""Localhost bridge so the "Send to BlobTerm" Firefox extension can hand
code blobs to the running terminal.

Endpoints (``127.0.0.1:47321`` only):

* ``OPTIONS *``     – CORS preflight (answered only for extension origins)
* ``GET /health``   – ``{"status": "ok", "app": "BlobTerm"}``
* ``POST /send``    – ``{"code": "...", "action": "load" | "run" | "save_file"}``

Security: because ``"run"`` executes code, a web page must never be able to
reach ``/send``.  Browsers always attach an ``Origin`` header to cross-origin
requests and cannot forge it, so requests are rejected unless

* the ``Host`` header is ``127.0.0.1:<port>`` / ``localhost:<port>``
  (defeats DNS rebinding),
* the ``Origin`` is absent (local non-browser tools) or a browser-extension
  origin (``moz-extension://`` / ``chrome-extension://``), and
* ``POST /send`` carries the ``X-BlobTerm-Client`` header (a custom header
  forces a CORS preflight, which web origins never pass).
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Optional

from PySide6.QtCore import QObject, Signal

DEFAULT_HOST = "127.0.0.1"
DEFAULT_PORT = 47321
ACTIONS = ("load", "run", "save_file")
CLIENT_HEADER = "X-BlobTerm-Client"
MAX_BODY = 8 * 1024 * 1024
_EXTENSION_SCHEMES = ("moz-extension://", "chrome-extension://")


def origin_allowed(origin: Optional[str]) -> bool:
    """No Origin (curl, scripts) or a browser-extension origin."""
    if origin is None or origin == "":
        return True
    return origin.startswith(_EXTENSION_SCHEMES)


class _Handler(BaseHTTPRequestHandler):
    server_version = "BlobTermBridge/1.1"
    protocol_version = "HTTP/1.1"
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
            self.send_header("Access-Control-Allow-Headers", f"Content-Type, {CLIENT_HEADER}")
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
    def do_OPTIONS(self) -> None:  # noqa: N802
        if self._guard():
            self._reply(204)

    def do_GET(self) -> None:  # noqa: N802
        if not self._guard():
            return
        if self.path.split("?")[0] == "/health":
            self._reply(200, {"status": "ok", "app": "BlobTerm"})
        else:
            self._reply(404, {"error": "not found"})

    def do_POST(self) -> None:  # noqa: N802
        if not self._guard():
            return
        if self.path.split("?")[0] != "/send":
            self._reply(404, {"error": "not found"})
            return
        if not self.headers.get(CLIENT_HEADER):
            self._reply(403, {"error": f"missing {CLIENT_HEADER} header"})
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
            data = json.loads(self.rfile.read(length).decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._reply(400, {"error": "body must be JSON"})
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


class BlobTermBridge(QObject):
    """Runs the HTTP bridge in a daemon thread and re-emits payloads as a Qt signal."""

    payload_received = Signal(str, str)  # code, action

    def __init__(self, host: str = DEFAULT_HOST, port: int = DEFAULT_PORT,
                 parent: Optional[QObject] = None) -> None:
        super().__init__(parent)
        self.host = host
        self._requested_port = port
        self._server: Optional[ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.error: Optional[str] = None

    @property
    def running(self) -> bool:
        return self._server is not None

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
