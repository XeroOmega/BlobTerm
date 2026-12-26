"""Streaming parser for PTY output.

:class:`StreamParser` is a pure-Python state machine (unit-testable without
Qt) that splits raw PTY bytes into semantic events using the OSC 133 marks
emitted by :mod:`blobterm.shell_init`:

    PRE ──A──► PROMPT ──B──► INPUT ──C──► OUTPUT ──D──► IDLE ──A──► PROMPT …

* text in PROMPT / INPUT (the prompt and readline's echo of the command we
  sent) is dropped – BlobTerm renders its own input cards;
* text in OUTPUT becomes ``output`` events;
* text in PRE / IDLE (shell startup, background job notices) is ``unframed``;
* while the alternate screen is active (vim, less, htop …) all bytes are
  passed through untouched as ``alt_data`` for the raw terminal fallback.

Escape sequences split across reads are carried over to the next ``feed``.
:class:`OscParser` wraps the state machine in a QObject with Qt signals.
"""

from __future__ import annotations

import hmac
from typing import Optional
from urllib.parse import unquote, urlparse

from PySide6.QtCore import QObject, Signal

from .ansi import sequence_end

PRE, PROMPT, INPUT, OUTPUT, IDLE = "pre", "prompt", "input", "output", "idle"

_ALT_MODES = {b"?1049", b"?1047", b"?47"}
_MAX_CARRY = 4096          # longest incomplete escape sequence we wait for
_MAX_INPUT_BUF = 64 * 1024

Event = tuple


class StreamParser:
    """Incremental OSC 133 / alt-screen aware splitter."""

    def __init__(self, nonce: Optional[str] = None) -> None:
        #: Per-session secret every shell mark must carry (``bt=<nonce>``).
        #: ``None`` accepts unauthenticated marks (tests / foreign shells).
        self.nonce = nonce
        self.state = PRE
        self.alt_screen = False
        self._carry = b""
        self._input_buf = bytearray()  # echo (+ parse errors) after the prompt

    def reset(self, nonce: Optional[str] = None) -> None:
        self.__init__(nonce)

    # -- public -----------------------------------------------------------
    def feed(self, data: bytes) -> list[Event]:
        buf = self._carry + data
        self._carry = b""
        events: list[Event] = []
        n = len(buf)
        i = 0
        text_start = 0

        def flush(upto: int) -> None:
            if upto > text_start:
                self._route(buf[text_start:upto], events)

        while i < n:
            j = buf.find(b"\x1b", i)
            if j == -1:
                break
            end = sequence_end(buf, j)
            if end is None:  # incomplete escape sequence – carry it over
                if n - j > _MAX_CARRY:
                    i = j + 1
                    continue
                flush(j)
                self._carry = buf[j:]
                return self._merge(events)
            seq = buf[j:end]
            handled = self._handle_sequence(seq, events, lambda: flush(j))
            if handled:
                text_start = end
            i = end
        flush(n)
        return self._merge(events)

    # -- internals --------------------------------------------------------
    def _handle_sequence(self, seq: bytes, events: list[Event], flush) -> bool:
        """Handle *seq*; return True if it was consumed (not passed as text)."""
        if seq.startswith(b"\x1b]"):
            body = seq[2:].rstrip(b"\x07").removesuffix(b"\x1b\\")
            if body.startswith(b"133;"):
                flush()
                self._handle_osc133(body[4:].decode("utf-8", "replace"), events)
                return True
            if body.startswith(b"7;"):
                flush()
                if self.nonce is None:  # authenticated sessions report cwd in the D mark
                    path = self._parse_osc7(body[2:].decode("utf-8", "replace"))
                    if path:
                        events.append(("cwd", path))
                return True
            return False
        if seq.startswith(b"\x1b[") and seq[-1:] in (b"h", b"l"):
            params = seq[2:-1]
            modes = set(params.split(b";")) if not params.startswith(b"?") else {
                b"?" + p for p in params[1:].split(b";")
            }
            if modes & _ALT_MODES:
                flush()
                on = seq.endswith(b"h")
                if on != self.alt_screen:
                    self.alt_screen = on
                    events.append(("alt", on))
                return True
        if not self.alt_screen and seq in (b"\x1b[2J", b"\x1b[3J") and self.state == OUTPUT:
            flush()
            events.append(("clear",))
            return True
        return False

    def _authentic(self, fields: dict) -> bool:
        if self.nonce is None:
            return True
        return hmac.compare_digest(fields.get("bt", ""), self.nonce)

    def _end_alt_screen(self, events: list[Event]) -> None:
        """A real prompt means the full-screen program is gone (even if it
        crashed without restoring the normal screen)."""
        if self.alt_screen:
            self.alt_screen = False
            events.append(("alt", False))

    def _handle_osc133(self, payload: str, events: list[Event]) -> None:
        parts = payload.split(";")
        mark = parts[0]
        fields = dict(p.split("=", 1) for p in parts[1:] if "=" in p)
        positional = [p for p in parts[1:] if "=" not in p]
        if not self._authentic(fields):
            return  # forged by program output: drop it
        if mark in ("A", "D"):
            self._end_alt_screen(events)
        if mark == "A":
            self.state = PROMPT
            self._input_buf.clear()
            events.append(("prompt_start",))
        elif mark == "B":
            self.state = INPUT
            self._input_buf.clear()
            events.append(("prompt_end",))
        elif mark == "C":
            self.state = OUTPUT
            self._input_buf.clear()  # it was only the echo of the command
            events.append(("output_start",))
        elif mark == "D":
            try:
                rc = int(positional[0]) if positional else 0
            except ValueError:
                rc = -1
            cwd = unquote(fields.get("cwd", ""))
            if cwd.startswith("/"):
                events.append(("cwd", cwd))
            was_running = self.state == OUTPUT
            if self.state == INPUT:
                # No C mark: the shell rejected the line (e.g. syntax error).
                # Everything after the echoed line is the shell's complaint.
                _, nl, rest_bytes = bytes(self._input_buf).partition(b"\n")
                if nl and rest_bytes.strip():
                    events.append(("output_start",))
                    events.append(("output", rest_bytes))
                    was_running = True
                self._input_buf.clear()
            self.state = IDLE
            events.append(("finished", rc, was_running))

    @staticmethod
    def _parse_osc7(uri: str) -> str:
        if uri.startswith("file://"):
            return unquote(urlparse(uri).path)
        return unquote(uri) if uri.startswith("/") else ""

    def _route(self, chunk: bytes, events: list[Event]) -> None:
        if self.alt_screen:
            events.append(("alt_data", chunk))
        elif self.state == OUTPUT:
            events.append(("output", chunk))
        elif self.state in (PRE, IDLE):
            events.append(("unframed", chunk))
        elif self.state == INPUT and len(self._input_buf) < _MAX_INPUT_BUF:
            self._input_buf.extend(chunk)
        # PROMPT text (and INPUT echo once C arrives) is dropped.

    @staticmethod
    def _merge(events: list[Event]) -> list[Event]:
        merged: list[Event] = []
        for ev in events:
            if merged and ev[0] in ("output", "unframed", "alt_data") and merged[-1][0] == ev[0]:
                merged[-1] = (ev[0], merged[-1][1] + ev[1])
            else:
                merged.append(ev)
        return merged


class OscParser(QObject):
    """Qt facade over :class:`StreamParser`."""

    prompt_ready = Signal()
    output_started = Signal()
    output_chunk = Signal(bytes)
    command_finished = Signal(int, bool)  # exit code, whether a command ran
    cwd_changed = Signal(str)
    alt_screen_changed = Signal(bool)
    alt_data = Signal(bytes)
    unframed_output = Signal(bytes)
    clear_requested = Signal()

    def __init__(self, parent: Optional[QObject] = None) -> None:
        super().__init__(parent)
        self.core = StreamParser()

    @property
    def state(self) -> str:
        return self.core.state

    def reset(self, nonce: Optional[str] = None) -> None:
        self.core.reset(nonce)

    def feed(self, data: bytes) -> None:
        for ev in self.core.feed(bytes(data)):
            kind = ev[0]
            if kind == "output":
                self.output_chunk.emit(ev[1])
            elif kind == "unframed":
                self.unframed_output.emit(ev[1])
            elif kind == "alt_data":
                self.alt_data.emit(ev[1])
            elif kind == "output_start":
                self.output_started.emit()
            elif kind == "finished":
                self.command_finished.emit(ev[1], ev[2])
            elif kind == "prompt_end":
                self.prompt_ready.emit()
            elif kind == "cwd":
                self.cwd_changed.emit(ev[1])
            elif kind == "alt":
                self.alt_screen_changed.emit(ev[1])
            elif kind == "clear":
                self.clear_requested.emit()
