"""Data model for input/output blobs (Qt-free)."""

from __future__ import annotations

import uuid
from dataclasses import dataclass, field
from datetime import datetime
from typing import Optional

from .ansi import strip_ansi

INPUT = "input"
OUTPUT = "output"

#: Output kept per block.  Beyond this only the first HEAD and the most
#: recent bytes are kept, so ``yes`` or ``cat huge.log`` can't exhaust RAM.
MAX_RAW_BYTES = 8 * 1024 * 1024
HEAD_BYTES = 1024 * 1024


@dataclass
class BlockModel:
    """A single shell interaction: a command typed by the user (``input``)
    or the bytes the shell produced for it (``output``)."""

    kind: str = INPUT
    cwd: str = "/"
    raw_bytes: bytearray = field(default_factory=bytearray)
    block_id: str = field(default_factory=lambda: uuid.uuid4().hex[:12])
    started: datetime = field(default_factory=datetime.now)
    finished: Optional[datetime] = None
    exit_code: Optional[int] = None
    omitted_bytes: int = 0
    #: Who produced the block: ``None`` for you, else the AI's label.
    author: Optional[str] = None

    @classmethod
    def for_command(cls, command: str, cwd: str, author: Optional[str] = None) -> "BlockModel":
        return cls(kind=INPUT, cwd=cwd, raw_bytes=bytearray(command.encode("utf-8")), author=author)

    @classmethod
    def for_output(cls, cwd: str, author: Optional[str] = None) -> "BlockModel":
        return cls(kind=OUTPUT, cwd=cwd, author=author)

    @property
    def is_input(self) -> bool:
        return self.kind == INPUT

    @property
    def is_active(self) -> bool:
        return self.finished is None

    @property
    def timestamp(self) -> str:
        return self.started.strftime("%H:%M:%S")

    @property
    def clean_text(self) -> str:
        """Contents with ANSI escape codes removed."""
        return strip_ansi(bytes(self.raw_bytes))

    @property
    def duration(self) -> Optional[float]:
        if self.finished is None:
            return None
        return (self.finished - self.started).total_seconds()

    def append(self, chunk: bytes) -> None:
        self.raw_bytes.extend(chunk)
        # Trim in batches (25 % slack) so the cost stays amortised O(1).
        if len(self.raw_bytes) > MAX_RAW_BYTES + MAX_RAW_BYTES // 4:
            self._trim()

    def _trim(self) -> None:
        marker = b"\n\x1b[0m\x1b[33m[... output truncated by BlobTerm ...]\x1b[0m\n"
        head_end = HEAD_BYTES
        if self.omitted_bytes:  # head + marker already in place
            head_end += len(marker)
        keep_tail = MAX_RAW_BYTES - head_end
        cut = len(self.raw_bytes) - keep_tail
        self.omitted_bytes += cut - head_end
        tail = self.raw_bytes[cut:]
        nl = tail.find(b"\n")  # resume at a line start
        if 0 <= nl < 4096:
            self.omitted_bytes += nl + 1
            tail = tail[nl + 1:]
        head = self.raw_bytes[:HEAD_BYTES]
        self.raw_bytes = bytearray(head + marker + tail)

    def finish(self, exit_code: Optional[int]) -> None:
        self.exit_code = exit_code
        self.finished = datetime.now()
