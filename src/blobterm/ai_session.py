"""AI sessions: sandboxed shells driven by AI agents through the MCP bridge.

Each :class:`AISession` owns a bubblewrap-sandboxed bash (see
:mod:`blobterm.sandbox`) confined to one user-approved work directory, its own
blob feed, and the list of blobs it produced (the only blobs that AI can read
back).  :class:`AIController` turns authenticated bridge requests
(``/ai/<op>``) into session operations on the GUI thread.
"""

from __future__ import annotations

import base64
import itertools
import json
import os
import re
import shlex
import threading
import time
from dataclasses import dataclass, field
from datetime import datetime
from typing import Callable, Optional

from PySide6.QtCore import QFileSystemWatcher, QObject, QTimer, Signal

from blobterm.ansi import strip_ansi
from blobterm.blob_manager import BlobManager
from blobterm.history import HistoryStore
from blobterm.osc_parser import OscParser
from blobterm.paste_guard import PasteGuard
from blobterm.pty_engine import PtyEngine
from blobterm.sandbox import (PROTECTED_NAMES, SandboxSpec, ensure_placeholders, protected_identity,
                              remove_placeholders, scan_markers)
from blobterm.sandbox import WorkdirRejected, available as sandbox_available, overlaps, validate_workdir
from blobterm.widgets.terminal_feed import TerminalFeed

MAX_CAPTURE = 2 * 1024 * 1024   # output bytes kept per AI blob
MAX_REPLY_CHARS = 30_000        # output returned to the AI per call
MAX_TIMEOUT = 1800
MAX_SESSIONS = 8
MAX_PENDING_APPROVALS = 3
MAX_FILE_BYTES = 4 * 1024 * 1024
MAX_SESSION_BYTES = 64 * 1024 * 1024  # captured output kept per session (oldest dropped first)
MAX_RESTARTS = 3                       # shell deaths within RESTART_WINDOW before giving up
RESTART_WINDOW = 20.0
RESERVED_LABELS = {"you", "user", "me", ""}
ENDED_BY_USER = "ended by the user"


def clean_label(raw: str, fallback: str = "AI") -> str:
    """Printable, short, and never one that looks like *you*."""
    text = "".join(ch for ch in str(raw or "") if ch.isprintable()).strip()[:60]
    if text.lower() in RESERVED_LABELS:
        text = fallback
    return text or "AI"


class AIError(Exception):
    pass


@dataclass
class AIBlob:
    id: str
    command: str        # what actually runs
    display: str        # what the card / AI listing shows
    by: str
    started: datetime = field(default_factory=datetime.now)
    finished: Optional[datetime] = None
    exit_code: Optional[int] = None
    output: bytearray = field(default_factory=bytearray)
    output_dropped: int = 0
    note: str = ""

    @property
    def running(self) -> bool:
        return self.finished is None

    def capture(self, chunk: bytes) -> None:
        room = MAX_CAPTURE - len(self.output)
        if room > 0:
            self.output.extend(chunk[:room])
        self.output_dropped += max(0, len(chunk) - max(room, 0))

    def text(self) -> str:
        return strip_ansi(bytes(self.output))

    def summary(self) -> dict:
        first = self.display.splitlines()[0] if self.display else ""
        return {"blob_id": self.id, "command": first[:200], "exit_code": self.exit_code,
                "running": self.running, "started": self.started.isoformat(timespec="seconds")}


class _Waiter:
    """One pending reply; fires exactly once (finish, timeout or abort)."""

    def __init__(self, reply: Callable[[dict], None]) -> None:
        self.reply = reply
        self.done = False

    def fire(self, result: dict) -> None:
        if not self.done:
            self.done = True
            self.reply(result)


def _clip(text: str, limit: int = MAX_REPLY_CHARS) -> tuple[str, bool]:
    if len(text) <= limit:
        return text, False
    head = limit // 3
    return text[:head] + f"\n\n[... {len(text) - limit:,} characters omitted ...]\n\n" + text[-(limit - head):], True


class AISession(QObject):
    activity = Signal(object)   # a command started (for auto-switching the UI)
    changed = Signal(object)    # status changed (busy / network / ready)
    ended = Signal(object)
    warning = Signal(object, str)  # session, message for the user

    def __init__(self, sid: str, label: str, client: str, workdir: str,
                 history: Optional[HistoryStore] = None, parent: Optional[QObject] = None) -> None:
        super().__init__(parent)
        self.sid, self.label, self.client, self.workdir = sid, label, client, workdir
        self.cwd = workdir
        self.history = history
        self.network = False
        self.blobs: list[AIBlob] = []
        self._ids = itertools.count(1)
        self._current: Optional[AIBlob] = None
        self._waiters: dict[str, list[_Waiter]] = {}
        self._queued: list[tuple[AIBlob, Callable[[dict], None], int]] = []
        self._ready = False
        self._closed = False
        self._pending_script: Optional[str] = None
        self.last_error = ""
        self.failed = ""                 # set when the sandbox can't (re)start: no more commands
        self.allow_host_network = False  # user confirmed sharing the host network (no pasta)
        self.ended_by_user = False
        self._restarts: list[float] = []
        # Existing markers are yours: they are mounted read-only; warn about new ones.
        self._markers_seen, complete = scan_markers(workdir)
        self._markers_seen |= set(PROTECTED_NAMES)  # BlobTerm's own placeholders
        self._scan_incomplete_warned = False
        self._identity: dict = {}
        self._released = False
        self._watcher = QFileSystemWatcher([workdir], self)
        self._watcher.directoryChanged.connect(lambda _p: self._check_identity())
        self._scan_timer = QTimer(self)
        self._scan_timer.setInterval(15_000)
        self._scan_timer.timeout.connect(self._check_markers)
        self._scan_timer.start()

        self.feed = TerminalFeed()
        self.feed._placeholder.setText(
            f"🤖 {label} works here, sandboxed in\n{workdir}\n\n"
            "Network is OFF unless you switch it on above. Typing anything returns you to your own terminal.")
        self.guard = PasteGuard("/bin/bash")
        self.parser = OscParser(self)
        self.manager = BlobManager(self.feed, self, author=label)
        self.manager.set_cwd(workdir)
        self.pty: Optional[PtyEngine] = None
        self._wire_parser()
        self._start_shell()

    # -- shell -------------------------------------------------------------
    def _wire_parser(self) -> None:
        p = self.parser
        p.prompt_ready.connect(self._on_ready)
        p.output_started.connect(self.manager.on_output_started)
        p.output_chunk.connect(self._on_output)
        p.alt_data.connect(self._on_output)  # AIs can't drive full-screen apps; keep the bytes
        p.unframed_output.connect(self.manager.on_unframed_output)
        p.command_finished.connect(self._on_finished)
        p.cwd_changed.connect(self._on_cwd)

    def _start_shell(self) -> None:
        # Re-check on every (re)start: bwrap follows symlinks, so a work dir swapped
        # for a symlink since approval must not be mounted.
        try:
            if validate_workdir(self.workdir) != self.workdir:
                raise WorkdirRejected(f"{self.workdir} changed (it is now a symlink)")
        except WorkdirRejected as exc:
            self._fail(f"work directory no longer allowed: {exc}")
            return
        try:
            acquire_placeholders(self.workdir, self.sid)
        except OSError as exc:
            self._fail(f"could not protect .git / OpenCode config in the work dir: {exc}")
            return
        unreadable: set[str] = set()
        markers, _ = scan_markers(self.workdir, unreadable)
        # Unlistable folders could hide a repo: lock them read-only too.
        nested = sorted(os.path.join(self.workdir, m) for m in (markers | unreadable) if m not in PROTECTED_NAMES)
        self._identity = protected_identity(self.workdir)
        spec = SandboxSpec(workdir=self.workdir, network=self.network, ro_paths=[self.guard.staging_dir()],
                           allow_host_network=self.allow_host_network, ro_inside=nested)
        self.pty = PtyEngine(cwd=self.workdir, parent=self, sandbox=spec)
        self.pty.data_received.connect(self.parser.feed)
        self.pty.shell_exited.connect(self._on_shell_exit)
        self.pty.error_occurred.connect(self._on_shell_error)
        self._ready = False
        self.pty.resize(40, 160)
        self.pty.start()
        if not self.pty.running:
            self._fail(self.last_error or "the sandboxed shell could not start")
            return
        self.parser.reset(self.pty.nonce)

    def _fail(self, msg: str) -> None:
        self.failed = self.last_error = msg
        self._abort_current(msg)
        self._stop_shell()
        self.manager.on_unframed_output(f"\x1b[31m[{msg}]\x1b[0m\n".encode())
        self.changed.emit(self)

    def _stop_shell(self) -> None:
        if self.pty is not None:
            try:
                self.pty.shell_exited.disconnect(self._on_shell_exit)
            except (RuntimeError, TypeError):
                pass
            self.pty.stop()
            self.pty.deleteLater()
            self.pty = None

    @property
    def busy(self) -> bool:
        return self._current is not None

    @property
    def ready(self) -> bool:
        return self._ready

    def _on_ready(self) -> None:
        if not self._ready and self.pty is not None:
            self.pty.discard_init_files()
        self._ready = True
        if self._current is not None:  # prompt without a D mark (e.g. Ctrl+C)
            self._on_finished(130, False)
        if self._queued and self._current is None:
            blob, reply, timeout = self._queued.pop(0)
            self._launch(blob, reply, timeout)
        self.changed.emit(self)

    def _on_output(self, chunk: bytes) -> None:
        if self._current is not None:
            self._current.capture(chunk)
        self.manager.on_output_chunk(chunk)

    def _on_cwd(self, cwd: str) -> None:
        self.cwd = cwd
        self.manager.set_cwd(cwd)

    def _on_finished(self, rc: int, ran: bool) -> None:
        self.manager.on_command_finished(rc, ran)
        blob = self._current
        if blob is None:
            return
        blob.exit_code, blob.finished = rc, datetime.now()
        self._current = None
        if self._pending_script:
            self.guard.cleanup_script(self._pending_script)
            self._pending_script = None
        self._check_markers()
        for w in self._waiters.pop(blob.id, []):
            w.fire(self.result(blob))
        self.changed.emit(self)

    def _check_markers(self) -> None:
        """Warn about git repos / OpenCode config / hook files the AI created.

        Runs after every command, every 15 s (background jobs) and when the session ends.
        Ones that exist when the shell (re)starts are mounted read-only.
        """
        self._check_identity()
        unreadable: set[str] = set()
        found, complete = scan_markers(self.workdir, unreadable)
        if unreadable - self._markers_seen:
            hidden = sorted(unreadable - self._markers_seen)
            self._markers_seen.update(hidden)
            self.warning.emit(self, f"⚠ {self.label} made folders BlobTerm can't look into: {', '.join(hidden)[:200]} "
                                    "– they may hide a git repo or config. Check them before using git there.")
            complete = True  # reported above
        new = sorted(found - self._markers_seen)
        if new:
            self._markers_seen.update(new)
            self.warning.emit(self, f"⚠ {self.label} created {', '.join(new)[:240]} in {self.workdir}. git, OpenCode "
                                    "or hook tools run settings from these OUTSIDE the sandbox – check them before "
                                    "using git or OpenCode there.")
        if not complete and not self._scan_incomplete_warned:
            self._scan_incomplete_warned = True
            self.warning.emit(self, f"⚠ {self.workdir} is too big/deep for BlobTerm to check completely for git "
                                    "repos or config the AI creates.")

    def _check_identity(self) -> None:
        """A protected entry was replaced/deleted on the host: its read-only mount no longer
        covers the name, so stop the sandbox at once and start a fresh one (re-protected)."""
        if self._closed or self.failed or self.pty is None or not self._identity:
            return
        now = protected_identity(self.workdir)
        if now == self._identity:
            return
        replaced = [n for n, ident in now.items() if self._identity.get(n, (0, 0)) != (0, 0) and ident != self._identity[n]]
        if not replaced:  # only newly *created* entries: the marker scan reports those
            self._identity = now
            return
        t = time.monotonic()
        self._restarts = [x for x in self._restarts if t - x < RESTART_WINDOW] + [t]
        if len(self._restarts) > MAX_RESTARTS * 2:
            self._fail(f"protected files in {self.workdir} keep being replaced ({', '.join(replaced)}); stopped")
            return
        self.warning.emit(self, f"⚠ {', '.join(replaced)} in {self.workdir} was replaced or deleted on your side – "
                                f"{self.label}'s sandbox was restarted to lock it again. An AI racing in the "
                                "background could have written to the new file in that instant: re-check its "
                                "contents before git / OpenCode use it.")
        self._abort_current("a protected file changed on the host; the sandbox was restarted")
        self._stop_shell()
        self._start_shell()

    def _on_shell_exit(self, code: int) -> None:
        if self._closed or self.failed:
            return
        now = time.monotonic()
        self._restarts = [t for t in self._restarts if now - t < RESTART_WINDOW] + [now]
        if len(self._restarts) > MAX_RESTARTS:
            self._fail(f"the sandboxed shell keeps exiting (status {code}); stopped restarting it")
            return
        self._abort_current(f"the sandboxed shell exited (status {code}); it was restarted")
        QTimer.singleShot(500 * len(self._restarts), self, self._restart_after_exit)

    def _restart_after_exit(self) -> None:
        if not self._closed and not self.failed:
            self._stop_shell()
            self._start_shell()

    def _on_shell_error(self, msg: str) -> None:
        self.last_error = msg
        self._abort_current(f"shell error: {msg}")
        self.changed.emit(self)

    def _abort_current(self, note: str) -> None:
        if self._current is not None or self.manager.running:
            self.manager.abandon(f"[{note}]")
        blob = self._current
        self._current = None
        if blob is not None:
            blob.finished, blob.note = datetime.now(), note
            for w in self._waiters.pop(blob.id, []):
                w.fire(self.result(blob))
        for blob, reply, _ in self._queued:
            blob.finished, blob.note = datetime.now(), note
            reply(self.result(blob))
        self._queued.clear()

    # -- operations (called on the GUI thread) ------------------------------------
    def result(self, blob: AIBlob) -> dict:
        text, clipped = _clip(blob.text())
        out = {
            "blob_id": blob.id,
            "command": blob.display,
            "exit_code": blob.exit_code,
            "running": blob.running,
            "cwd": self.cwd,
            "duration_s": round(((blob.finished or datetime.now()) - blob.started).total_seconds(), 2),
            "output": text,
            "output_truncated": clipped or blob.output_dropped > 0,
        }
        if blob.note:
            out["note"] = blob.note
        return out

    def run(self, command: str, reply: Callable[[dict], None], timeout: int = 120,
            display: Optional[str] = None) -> None:
        if self._closed:
            raise AIError(f"session {ENDED_BY_USER}" if self.ended_by_user else "session closed")
        if self.failed:
            raise AIError(f"this BlobTerm session is broken: {self.failed}")
        command = command.replace("\r\n", "\n").strip("\n")
        if not command.strip():
            raise AIError("empty command")
        if self._current is not None or self._queued:
            cur = self._current or self._queued[0][0]
            raise AIError(f"blob {cur.id} is still running – use wait or interrupt first")
        blob = AIBlob(id=f"{self.sid}-{next(self._ids)}", command=command, display=display or command, by=self.label)
        self.blobs.append(blob)
        del self.blobs[:-500]
        self._trim_captures()
        if self.history is not None:
            # Always recorded (even with a leading space or huge): this is the audit trail.
            self.history.add(blob.display, self.cwd, by=self.label, client=self.client, session=self.sid,
                             workdir=self.workdir, always=True)
        timeout = max(1, min(int(timeout or 120), MAX_TIMEOUT))
        if not self._ready:
            self._queued.append((blob, reply, timeout))
            return
        self._launch(blob, reply, timeout)

    def _trim_captures(self) -> None:
        total = sum(len(b.output) for b in self.blobs)
        for b in self.blobs[:-1]:
            if total <= MAX_SESSION_BYTES:
                break
            if b.output and not b.running:
                total -= len(b.output)
                b.output_dropped += len(b.output)
                b.output = bytearray()
                b.note = b.note or "output discarded to save memory"

    def _launch(self, blob: AIBlob, reply: Callable[[dict], None], timeout: int) -> None:
        self.manager.record_input(blob.display, self.cwd)
        prepared = self.guard.prepare(blob.command)
        self._pending_script = prepared.temp_script_path
        self._current = blob
        self._add_waiter(blob, reply, timeout)
        assert self.pty is not None
        self.pty.write(prepared.pty_bytes)
        self.activity.emit(self)
        self.changed.emit(self)

    def _add_waiter(self, blob: AIBlob, reply: Callable[[dict], None], timeout: int) -> None:
        w = _Waiter(reply)
        self._waiters.setdefault(blob.id, []).append(w)

        def on_timeout() -> None:
            res = self.result(blob)
            res["note"] = (f"still running after {timeout}s – call wait with blob_id {blob.id!r} "
                           "to keep waiting, or interrupt to stop it")
            w.fire(res)
        QTimer.singleShot(timeout * 1000, self, on_timeout)

    def wait(self, blob_id: str, reply: Callable[[dict], None], timeout: int = 120) -> None:
        blob = self.find(blob_id)
        if not blob.running:
            reply(self.result(blob))
            return
        self._add_waiter(blob, reply, max(1, min(int(timeout or 120), MAX_TIMEOUT)))

    def find(self, blob_id: str) -> AIBlob:
        for b in self.blobs:
            if b.id == blob_id:
                return b
        raise AIError(f"no blob {blob_id!r} in this session")

    def read_blob(self, blob_id: str, offset: int = 0) -> dict:
        blob = self.find(blob_id)
        text = blob.text()
        offset = max(0, int(offset or 0))
        chunk = text[offset:offset + MAX_REPLY_CHARS]
        res = self.result(blob)
        res.update(output=chunk, offset=offset, total_chars=len(text),
                   next_offset=offset + len(chunk) if offset + len(chunk) < len(text) else None)
        return res

    def list_blobs(self, last: int = 10) -> dict:
        last = max(1, min(int(last or 10), 100))
        return {"blobs": [b.summary() for b in self.blobs[-last:]], "total": len(self.blobs)}

    def write_file(self, path: str, content: str, reply: Callable[[dict], None]) -> None:
        rel = self.relative_path(path)
        data = content.encode("utf-8")
        if len(data) > MAX_FILE_BYTES:
            raise AIError(f"file too large ({len(data):,} bytes, max {MAX_FILE_BYTES:,})")
        target = os.path.join(self.workdir, rel)
        b64 = base64.encodebytes(data).decode("ascii")
        parent = os.path.dirname(target)
        cmd = (f"mkdir -p -- {shlex.quote(parent)} && base64 -d > {shlex.quote(target)} <<'__BLOBTERM_EOF__'\n"
               f"{b64}__BLOBTERM_EOF__")
        self.run(cmd, reply, timeout=60, display=f"✎ write {rel}  ({len(data):,} bytes)")

    def relative_path(self, path: str) -> str:
        if not path or "\x00" in path:
            raise AIError("invalid path")
        full = os.path.normpath(path if os.path.isabs(path) else os.path.join(self.workdir, path))
        if full != self.workdir and not full.startswith(self.workdir + "/"):
            raise AIError(f"{path!r} is outside the work directory {self.workdir}")
        rel = os.path.relpath(full, self.workdir)
        if rel == ".":
            raise AIError("path must name a file")
        return rel

    def interrupt(self) -> dict:
        if self.pty is not None:
            self.pty.send_interrupt()
        return {"interrupted": self._current.id if self._current else None}

    def set_network(self, on: bool, allow_host_network: bool = False) -> None:
        if on == self.network or self._closed:
            return
        self.network = on
        self.allow_host_network = on and allow_host_network
        self.failed = ""
        self._restarts.clear()
        self._abort_current(f"network turned {'ON' if on else 'OFF'} by the user; the shell was restarted")
        self._stop_shell()
        self._start_shell()
        self.changed.emit(self)

    def status(self) -> dict:
        return {"session": self.sid, "agent": self.label, "workdir": self.workdir, "cwd": self.cwd,
                "network": self.network, "busy": self.busy, "ready": self._ready,
                **({"error": f"session broken: {self.failed}"} if self.failed else {}),
                "running_blob": self._current.id if self._current else None, "blobs": len(self.blobs),
                "rules": "Commands run in a sandbox: only the work directory is visible and writable in "
                         "your home; system dirs are read-only; network only if the user enabled it."}

    def close(self, by_user: bool = True, cleanup: bool = True) -> None:
        if self._closed:
            return
        self.ended_by_user = by_user
        self._abort_current(f"session {ENDED_BY_USER}" if by_user else "BlobTerm is closing")
        self._closed = True
        self._stop_shell()
        self._scan_timer.stop()
        self._check_markers()
        if cleanup:
            self.release()

    def release(self) -> None:
        """Give up this session's claim on the work dir's placeholders (after its shell stopped)."""
        if not self._released:
            self._released = True
            release_placeholders(self.workdir, self.sid)
        self.guard.cleanup_all()
        self.ended.emit(self)


# -- requests from the bridge ----------------------------------------------------
class AIRequest:
    """A bridge request handed to the GUI thread; the HTTP thread waits on it."""

    def __init__(self, op: str, params: dict) -> None:
        self.op, self.params = op, params
        self._event = threading.Event()
        self.result: dict = {}
        self.expired = False  # the HTTP side gave up waiting

    def respond(self, result: dict) -> None:
        if not self._event.is_set():
            self.result = result
            self._event.set()

    def wait(self, timeout: float) -> bool:
        return self._event.wait(timeout)


def remembered_path() -> str:
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.join(os.path.expanduser("~"), ".config")
    return os.path.join(config, "blobterm", "ai-workdirs.json")


def load_remembered() -> set[str]:
    try:
        with open(remembered_path(), encoding="utf-8") as f:
            data = json.load(f)
        return {p for p in data if isinstance(p, str)} if isinstance(data, list) else set()
    except (OSError, ValueError):
        return set()


def remember_workdir(path: str) -> None:
    items = sorted(load_remembered() | {path})
    target = remembered_path()
    os.makedirs(os.path.dirname(target), mode=0o700, exist_ok=True)
    fd = os.open(target + ".tmp", os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        json.dump(items, f, indent=1)
    os.replace(target + ".tmp", target)


@dataclass
class OpenRequest:
    label: str
    client: str
    workdir: str
    opencode_session: str


#: approve(open_request, done) – call ``done(workdir_or_None, remember)`` later.
Approver = Callable[[OpenRequest, Callable[[Optional[str], bool], None]], None]


class AIController(QObject):
    session_opened = Signal(object)
    session_activity = Signal(object)
    session_closed = Signal(object)
    session_warning = Signal(object, str)

    def __init__(self, approver: Approver, history: Optional[HistoryStore] = None,
                 parent: Optional[QObject] = None) -> None:
        super().__init__(parent)
        self.approver = approver
        self.history = history
        self.sessions: dict[str, AISession] = {}
        self._by_key: dict[tuple[str, str], str] = {}
        self._key_of: dict[str, tuple[str, str]] = {}
        self._ended_sids: set[str] = set()
        self._ended_keys: set[tuple[str, str]] = set()  # must be approved again, even if remembered
        self._pending: dict[tuple[str, str], list[AIRequest]] = {}
        self._ids = itertools.count(1)

    # Connected (queued) to BlobTermBridge.ai_request.
    def handle(self, request: AIRequest) -> None:
        try:
            if request.op == "open":
                self._open(request)
                return
            session = self._session(request.params.get("session"))
            op, p = request.op, request.params
            if op == "run":
                session.run(str(p.get("command", "")), request.respond, int(p.get("timeout_seconds") or 120))
            elif op == "wait":
                session.wait(str(p.get("blob_id", "")), request.respond, int(p.get("timeout_seconds") or 120))
            elif op == "write_file":
                session.write_file(str(p.get("path", "")), str(p.get("content", "")), request.respond)
            elif op == "read_blob":
                request.respond(session.read_blob(str(p.get("blob_id", "")), int(p.get("offset") or 0)))
            elif op == "read_blobs":
                request.respond(session.list_blobs(int(p.get("last") or 10)))
            elif op == "status":
                request.respond(session.status())
            elif op == "interrupt":
                request.respond(session.interrupt())
            else:
                request.respond({"error": f"unknown operation {op!r}"})
        except AIError as exc:
            request.respond({"error": str(exc)})
        except (ValueError, TypeError, OverflowError) as exc:
            request.respond({"error": f"bad arguments: {exc}"})

    def _session(self, sid) -> AISession:
        sid = str(sid or "")
        session = self.sessions.get(sid)
        if session is None:
            if sid in self._ended_sids:
                raise AIError(f"this BlobTerm session was {ENDED_BY_USER}")
            raise AIError("unknown or ended session")
        return session

    def _open(self, request: AIRequest) -> None:
        p = request.params
        client = clean_label(p.get("client"), "AI")[:80]
        label = clean_label(p.get("agent"), client) if p.get("agent") else client
        oc_session = str(p.get("opencode_session") or "")[:120]
        key = (client + "|" + str(p.get("instance") or "")[:40], oc_session)
        existing = self.sessions.get(self._by_key.get(key, ""))
        if existing is not None:
            request.respond(existing.status())
            return
        if key in self._pending:  # a retry while the approval dialog is still open
            if len(self._pending[key]) < 8:
                self._pending[key].append(request)
            else:
                request.respond({"error": "already waiting for the user's approval"})
            return
        if len(self._pending) >= MAX_PENDING_APPROVALS:
            request.respond({"error": "too many AI sessions are waiting for approval in BlobTerm"})
            return
        if not sandbox_available():
            request.respond({"error": "BlobTerm can't sandbox AI commands: install bubblewrap (bwrap)"})
            return
        if len(self.sessions) >= MAX_SESSIONS:
            request.respond({"error": "too many AI sessions open in BlobTerm"})
            return
        try:
            workdir = validate_workdir(str(p.get("workdir") or ""))
        except WorkdirRejected as exc:
            request.respond({"error": f"work directory rejected: {exc}"})
            return
        open_req = OpenRequest(label=label, client=client, workdir=workdir, opencode_session=oc_session)
        self._pending[key] = [request]

        def answer(result: dict) -> None:
            for r in self._pending.pop(key, []):
                r.respond(result)

        def done(chosen: Optional[str], remember: bool) -> None:
            if key not in self._pending:
                return
            if not chosen:
                answer({"error": "the user declined this work directory"})
                return
            try:
                final = validate_workdir(chosen)
                for other in self.sessions.values():
                    # Nested work dirs would let one AI swap the other's dir for a symlink.
                    if other.workdir != final and overlaps(other.workdir, final):
                        raise WorkdirRejected(f"it overlaps {other.label}'s work dir {other.workdir}")
            except WorkdirRejected as exc:
                answer({"error": f"work directory rejected: {exc}"})
                return
            if remember:
                remember_workdir(final)
            self._ended_keys.discard(key)
            sid = f"ai{next(self._ids)}"
            session = AISession(sid, label, client, final, self.history, self)
            session.activity.connect(self.session_activity)
            session.warning.connect(self.session_warning)
            session.ended.connect(self._on_ended)
            self.sessions[sid] = session
            self._by_key[key] = sid
            self._key_of[sid] = key
            self.session_opened.emit(session)
            answer(session.status())

        if workdir in load_remembered() and key not in self._ended_keys:
            done(workdir, False)
        else:
            self.approver(open_req, done)

    def _on_ended(self, session: AISession) -> None:
        self.sessions.pop(session.sid, None)
        key = self._key_of.pop(session.sid, None)
        if key is not None and self._by_key.get(key) == session.sid:
            del self._by_key[key]
        if session.ended_by_user:
            self._ended_sids.add(session.sid)
            if key is not None:
                self._ended_keys.add(key)
        self.session_closed.emit(session)
        session.deleteLater()

    def close_all(self) -> None:
        sessions = list(self.sessions.values())
        for session in sessions:  # stop every sandbox first …
            session.close(by_user=False, cleanup=False)
        for session in sessions:  # … then remove placeholders nobody uses any more
            session.release()


# -- placeholders shared by all sessions on one work dir --------------------------
_PLACEHOLDERS: dict[str, list[str]] = {}
_USERS: dict[str, set[str]] = {}


def acquire_placeholders(workdir: str, sid: str) -> None:
    _USERS.setdefault(workdir, set()).add(sid)
    _PLACEHOLDERS.setdefault(workdir, []).extend(ensure_placeholders(workdir))


def release_placeholders(workdir: str, sid: str) -> None:
    """Remove placeholders only when the *last* session on this work dir is gone."""
    users = _USERS.get(workdir, set())
    users.discard(sid)
    if not users:
        _USERS.pop(workdir, None)
        remove_placeholders(_PLACEHOLDERS.pop(workdir, []))
