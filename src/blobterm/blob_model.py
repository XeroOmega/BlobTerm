"""Data model for input/output blobs (Qt-free)."""

from __future__ import annotations

import uuid
from dataclasses import dataclass, field
from datetime import datetime
from typing import Optional

from .ansi import strip_ansi

INPUT = "input"
OUTPUT = "output"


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

    @classmethod
    def for_command(cls, command: str, cwd: str) -> "BlockModel":
        return cls(kind=INPUT, cwd=cwd, raw_bytes=bytearray(command.encode("utf-8")))

    @classmethod
    def for_output(cls, cwd: str) -> "BlockModel":
        return cls(kind=OUTPUT, cwd=cwd)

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

    def finish(self, exit_code: Optional[int]) -> None:
        self.exit_code = exit_code
        self.finished = datetime.now()
