"""Routes parser events into input / output blob cards on the feed."""

from __future__ import annotations

from typing import Optional

from PySide6.QtCore import QObject, Signal

from blobterm.ansi import strip_ansi
from blobterm.blob_model import BlockModel
from blobterm.widgets.blob_card import BlobCard
from blobterm.widgets.terminal_feed import TerminalFeed


class BlobManager(QObject):
    rerun_requested = Signal(str)
    load_requested = Signal(str)

    def __init__(self, feed: TerminalFeed, parent: Optional[QObject] = None,
                 author: Optional[str] = None) -> None:
        super().__init__(parent)
        self.feed = feed
        self.author = author  # None = your blobs; else the AI label shown on cards
        self._cwd = "/"
        self._input: Optional[BlobCard] = None     # card of the running command
        self._output: Optional[BlobCard] = None    # card receiving output
        self._output_is_framed = False
        self._pending = bytearray()                # invisible bytes before first text

    # -- state -------------------------------------------------------------
    def set_cwd(self, cwd: str) -> None:
        self._cwd = cwd

    @property
    def running(self) -> bool:
        return self._input is not None

    @property
    def current_command(self) -> Optional[str]:
        return self._input.text() if self._input is not None else None

    @property
    def active_output(self) -> Optional[BlobCard]:
        return self._output

    # -- commands ----------------------------------------------------------
    def record_input(self, command: str, cwd: Optional[str] = None) -> BlobCard:
        self._close_output(None)
        if cwd:
            self._cwd = cwd
        card = BlobCard(BlockModel.for_command(command, self._cwd, self.author))
        card.rerun_requested.connect(self.rerun_requested)
        card.load_requested.connect(self.load_requested)
        self.feed.add_card(card)
        self._input = card
        return card

    def on_output_started(self) -> None:
        self._close_output(None)
        self._output_is_framed = True
        self._pending.clear()

    def on_output_chunk(self, chunk: bytes) -> None:
        self._append(chunk, framed=True)

    def on_unframed_output(self, chunk: bytes) -> None:
        if self._output is not None and self._output_is_framed:
            self._close_output(None)
        self._append(chunk, framed=False)

    def on_command_finished(self, exit_code: int, ran: bool = True) -> None:
        if self._output is not None and self._output_is_framed:
            self._close_output(exit_code)
        if self._input is not None:
            self._input.mark_finished(exit_code)
            self._input = None
        self._output_is_framed = False
        self._pending.clear()

    def abandon(self, reason: str = "") -> None:
        """Shell died / restarted: close everything that is still open."""
        self._close_output(None)
        if self._input is not None:
            self._input.mark_finished(None)
            self._input = None
        if reason:
            self.on_unframed_output(f"\x1b[33m{reason}\x1b[0m\n".encode())
            self._close_output(None)

    # -- internals -----------------------------------------------------------
    def _append(self, chunk: bytes, framed: bool) -> None:
        if not chunk:
            return
        if self._output is None:
            self._pending.extend(chunk)
            # Only the new chunk needs checking (re-scanning the whole buffer
            # was quadratic for long runs of blank output).
            if not strip_ansi(chunk).strip() and len(self._pending) < 64 * 1024:
                return  # only escapes / whitespace so far: don't create a card yet
            card = BlobCard(BlockModel.for_output(self._cwd, self.author))
            self.feed.add_card(card)
            self._output = card
            self._output_is_framed = framed
            data, self._pending = bytes(self._pending), bytearray()
            card.append_bytes(data.lstrip(b"\r\n"))
            return
        self._output.append_bytes(chunk)

    def _close_output(self, exit_code: Optional[int]) -> None:
        if self._output is not None:
            self._output.mark_finished(exit_code)
            self._output = None
        self._pending.clear()
