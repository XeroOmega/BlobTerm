"""Persistent command history in a small gzip file (Qt-free).

Location: ``$BLOBTERM_HISTFILE`` or ``$XDG_STATE_HOME/blobterm/history.jsonl.gz``
(default ``~/.local/state/blobterm/history.jsonl.gz``).  AI sessions use a
separate file, :func:`default_ai_path` (``ai-history.jsonl.gz``), whose entries
also record *who* ran the command (``by``: agent / model label, ``client``,
``session``) and in which sandbox ``workdir``.

Format: gzip-compressed JSON lines ``{"cmd": ..., "cwd": ..., "ts": ...}``.
Each command is appended as its own gzip member, so recording is a cheap
append (concatenated gzip members are a valid gzip stream).  When the file
has collected enough appended members it is *compacted*: rewritten as one
well-compressed member holding only the newest :data:`MAX_ENTRIES` entries.

Size is bounded by:

* :data:`MAX_ENTRIES` commands kept,
* commands longer than :data:`MAX_ENTRY_CHARS` are never stored,
* compaction after :data:`COMPACT_EVERY` appends.

Privacy: the file is created ``0600`` in a ``0700`` directory, and commands
starting with a space are not stored (same convention as bash's
``HISTCONTROL=ignorespace``).  A corrupt or truncated file is read up to the
damage and then repaired by the next compaction.
"""

from __future__ import annotations

import fcntl
import gzip
import json
import os
import tempfile
import time
import zlib
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Iterator, List, Optional

MAX_ENTRIES = 5000
MAX_ENTRY_CHARS = 100_000
COMPACT_EVERY = 200


@dataclass
class HistoryEntry:
    cmd: str
    cwd: str = ""
    ts: float = 0.0
    by: str = "you"
    extra: dict = field(default_factory=dict)

    def to_json(self) -> dict:
        data = {"cmd": self.cmd, "cwd": self.cwd, "ts": self.ts}
        if self.by != "you":
            data["by"] = self.by
        data.update(self.extra)
        return data


def default_path() -> str:
    explicit = os.environ.get("BLOBTERM_HISTFILE")
    if explicit:
        return os.path.expanduser(explicit)
    state = os.environ.get("XDG_STATE_HOME") or os.path.join(os.path.expanduser("~"), ".local", "state")
    return os.path.join(state, "blobterm", "history.jsonl.gz")


def default_ai_path() -> str:
    explicit = os.environ.get("BLOBTERM_AI_HISTFILE")
    if explicit:
        return os.path.expanduser(explicit)
    return os.path.join(os.path.dirname(default_path()), "ai-history.jsonl.gz")


def should_store(cmd: str) -> bool:
    return bool(cmd.strip()) and not cmd.startswith(" ") and len(cmd) <= MAX_ENTRY_CHARS


class HistoryStore:
    def __init__(self, path: Optional[str] = None, max_entries: int = MAX_ENTRIES,
                 compact_every: int = COMPACT_EVERY) -> None:
        self.path = path or default_path()
        self.max_entries = max_entries
        self.compact_every = compact_every
        self._appends = 0
        self.error: Optional[str] = None
        self.damaged = False  # set when a read hit a corrupt / torn tail

    # -- reading -----------------------------------------------------------
    def load(self) -> List[HistoryEntry]:
        """Newest-last list of entries (at most ``max_entries``)."""
        entries: List[HistoryEntry] = []
        state = {"damaged": False}
        try:
            with gzip.open(self.path, "rt", encoding="utf-8") as f:
                for line in _safe_lines(f, state):
                    entry = _parse(line)
                    if entry is not None:
                        entries.append(entry)
        except FileNotFoundError:
            self.damaged = False
            return []
        except OSError as exc:
            self.error = str(exc)
            state["damaged"] = True
        self.damaged = state["damaged"]
        entries = _dedupe_adjacent(entries)
        return entries[-self.max_entries:]

    def commands(self) -> List[str]:
        return [e.cmd for e in self.load()]

    # -- writing -----------------------------------------------------------
    def add(self, cmd: str, cwd: str = "", by: str = "you", always: bool = False, **extra: str) -> bool:
        """Append *cmd*; returns False if it was skipped or could not be written.

        *always* (AI audit trail): ignore the leading-space rule, truncate instead of skipping.
        """
        if always:
            if not cmd.strip():
                return False
            if len(cmd) > MAX_ENTRY_CHARS:
                cmd = cmd[:MAX_ENTRY_CHARS - 40] + f"\n[... {len(cmd):,} chars total, truncated]"
        elif not should_store(cmd):
            return False
        entry = HistoryEntry(cmd=cmd, cwd=cwd, ts=round(time.time(), 3), by=by,
                             extra={k: str(v) for k, v in extra.items() if v is not None})
        line = json.dumps(entry.to_json(), ensure_ascii=False)
        try:
            self._ensure_dir()
            with self._locked():
                if self.damaged or (self._appends == 0 and self._has_damage()):
                    # Appending after a torn member would make the new entry unreadable.
                    self._compact_locked()
                fd = os.open(self.path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
                with os.fdopen(fd, "ab") as raw:
                    raw.write(gzip.compress((line + "\n").encode("utf-8"), compresslevel=6))
                self._appends += 1
                if self._appends >= self.compact_every:
                    self._compact_locked()
        except OSError as exc:
            self.error = str(exc)
            return False
        return True

    def compact(self) -> None:
        try:
            self._ensure_dir()
            with self._locked():
                self._compact_locked()
        except OSError as exc:
            self.error = str(exc)

    def clear(self) -> None:
        try:
            with self._locked():
                os.remove(self.path)
        except FileNotFoundError:
            pass
        except OSError as exc:
            self.error = str(exc)

    # -- internals -----------------------------------------------------------
    def _compact_locked(self) -> None:
        entries = self.load()
        body = "".join(json.dumps(e.to_json(), ensure_ascii=False) + "\n" for e in entries).encode("utf-8")
        directory = os.path.dirname(self.path) or "."
        fd, tmp = tempfile.mkstemp(prefix=".history.", dir=directory)
        try:
            with os.fdopen(fd, "wb") as raw:
                raw.write(gzip.compress(body, compresslevel=9))
                raw.flush()
                os.fsync(raw.fileno())
            os.chmod(tmp, 0o600)
            os.replace(tmp, self.path)
        except BaseException:
            try:
                os.remove(tmp)
            except OSError:
                pass
            raise
        self._appends = 0
        self.damaged = False

    def _has_damage(self) -> bool:
        if not os.path.exists(self.path):
            return False
        self.load()
        return self.damaged

    def _ensure_dir(self) -> None:
        directory = os.path.dirname(self.path)
        if directory:
            os.makedirs(directory, mode=0o700, exist_ok=True)

    @contextmanager
    def _locked(self) -> Iterator[None]:
        """Serialise writers (several BlobTerm windows share the file)."""
        fd = os.open(self.path + ".lock", os.O_RDWR | os.O_CREAT, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            yield
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
            os.close(fd)


def _safe_lines(f, state: dict) -> Iterator[str]:
    """Yield lines until the end of the file or the first sign of corruption."""
    while True:
        try:
            line = f.readline()
        except (EOFError, gzip.BadGzipFile, zlib.error, UnicodeDecodeError):
            state["damaged"] = True
            return
        if not line:
            return
        yield line


def _parse(line: str) -> Optional[HistoryEntry]:
    try:
        data = json.loads(line)
    except json.JSONDecodeError:
        return None
    if not isinstance(data, dict) or not isinstance(data.get("cmd"), str):
        return None
    cwd = data.get("cwd") if isinstance(data.get("cwd"), str) else ""
    ts = data.get("ts") if isinstance(data.get("ts"), (int, float)) else 0.0
    by = data.get("by") if isinstance(data.get("by"), str) else "you"
    extra = {k: v for k, v in data.items() if k not in ("cmd", "cwd", "ts", "by") and isinstance(v, str)}
    return HistoryEntry(cmd=data["cmd"], cwd=cwd, ts=float(ts), by=by, extra=extra)


def _dedupe_adjacent(entries: List[HistoryEntry]) -> List[HistoryEntry]:
    out: List[HistoryEntry] = []
    for e in entries:
        if out and out[-1].cmd == e.cmd:
            out[-1] = e
        else:
            out.append(e)
    return out
