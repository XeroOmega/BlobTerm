"""Card widget for a single input (amber, or violet for an AI) or output (cyan) blob."""

from __future__ import annotations

import math

from typing import Optional

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QColor, QFont, QTextCharFormat, QTextCursor, QTextOption
from PySide6.QtWidgets import (
    QApplication,
    QFileDialog,
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QSizePolicy,
    QTextEdit,
    QVBoxLayout,
    QWidget,
)

from blobterm.ansi import AnsiDecoder, Style
from blobterm.blob_model import BlockModel
from blobterm.theme import COLORS, mono_font

MAX_BODY_HEIGHT = 420
MAX_RENDERED_CHARS = 2_000_000

__all__ = ["BlobCard", "BlockModel"]


class AnsiTextSink:
    """Applies :class:`AnsiDecoder` operations to a QTextEdit document."""

    def __init__(self, edit: QTextEdit) -> None:
        self.edit = edit
        self.decoder = AnsiDecoder()
        self._pending_cr = False
        self._held_nl = 0  # trailing newlines, rendered only once more text follows
        self._formats: dict[Style, QTextCharFormat] = {}
        self.rendered_chars = 0
        self.truncated = False

    def _fmt(self, style: Style) -> QTextCharFormat:
        fmt = self._formats.get(style)
        if fmt is None:
            fmt = QTextCharFormat()
            fg, bg = style.fg, style.bg
            if style.inverse:
                fg, bg = (bg or COLORS["bg"]), (fg or COLORS["text"])
            if fg:
                fmt.setForeground(QColor(fg))
            if bg:
                fmt.setBackground(QColor(bg))
            if style.bold:
                fmt.setFontWeight(QFont.Weight.Bold)
            fmt.setFontItalic(style.italic)
            fmt.setFontUnderline(style.underline)
            fmt.setFontStrikeOut(style.strike)
            if style.dim and fg is None:
                fmt.setForeground(QColor(COLORS["muted"]))
            self._formats[style] = fmt
        return fmt

    def feed(self, data: bytes) -> None:
        if self.truncated:
            return
        cur = QTextCursor(self.edit.document())
        cur.movePosition(QTextCursor.MoveOperation.End)
        cur.beginEditBlock()
        for op in self.decoder.feed(data):
            kind = op[0]
            if kind == "text":
                body = op[1].rstrip("\n")
                newlines = len(op[1]) - len(body)
                if body:
                    self._flush_newlines(cur)
                    self._insert_text(cur, body, op[2])
                if newlines:
                    self._held_nl += newlines
                    self._pending_cr = False  # "\r\n" is just a line break
            elif kind == "cr":
                self._pending_cr = True
            elif kind == "bs":
                if not self._held_nl:  # backspace at column 0 does nothing
                    cur.deletePreviousChar()
            elif kind == "erase_line":
                if not self._held_nl:
                    self._clear_line(cur)
        cur.endEditBlock()
        if self.rendered_chars > MAX_RENDERED_CHARS:
            self.truncated = True
            self._flush_newlines(cur)
            cur.insertText("\n… output too large to display – use Copy or Save to get all of it.",
                           self._fmt(Style(fg=COLORS["warn"], italic=True)))

    def _flush_newlines(self, cur: QTextCursor) -> None:
        if self._held_nl:
            cur.insertText("\n" * self._held_nl)
            self.rendered_chars += self._held_nl
            self._held_nl = 0

    def _clear_line(self, cur: QTextCursor) -> None:
        cur.movePosition(QTextCursor.MoveOperation.StartOfBlock, QTextCursor.MoveMode.KeepAnchor)
        cur.removeSelectedText()

    def _insert_text(self, cur: QTextCursor, text: str, style: Style) -> None:
        fmt = self._fmt(style)
        if self._pending_cr:
            if text.startswith("\n"):
                self._pending_cr = False
            else:
                head, nl, rest = text.partition("\n")
                self._clear_line(cur)
                self._pending_cr = False
                cur.insertText(head, fmt)
                if not nl:
                    return
                text = nl + rest
        cur.insertText(text, fmt)
        self.rendered_chars += len(text)


class BlobCard(QFrame):
    """Visual representation of a :class:`BlockModel`.

    Signals
    -------
    rerun_requested(str) – user clicked ▶ Run on an input card
    load_requested(str)  – user wants the command loaded into the input box
    """

    rerun_requested = Signal(str)
    load_requested = Signal(str)

    def __init__(self, model: BlockModel, is_input: Optional[bool] = None,
                 parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.model = model
        self.is_input = model.is_input if is_input is None else is_input
        self.collapsed = False
        self.is_ai = model.author is not None
        if self.is_ai:
            self.setObjectName("AIBlobCard" if self.is_input else "AIOutputBlobCard")
        else:
            self.setObjectName("InputBlobCard" if self.is_input else "OutputBlobCard")
        self.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Maximum)
        self._build()
        self.sink = AnsiTextSink(self.body)
        if model.raw_bytes:
            self.sink.feed(bytes(model.raw_bytes))
        self._refresh_badge()
        self._fit_height()

    # -- construction ----------------------------------------------------
    def _build(self) -> None:
        lay = QVBoxLayout(self)
        lay.setContentsMargins(10, 6, 10, 8)
        lay.setSpacing(4)

        header = QHBoxLayout()
        header.setSpacing(10)
        if self.is_ai:
            accent = COLORS["ai"] if self.is_input else COLORS["output"]
            kind = f"🤖 {self.model.author}" if self.is_input else "◆ OUTPUT"
        else:
            accent = COLORS["input"] if self.is_input else COLORS["output"]
            kind = "👤 YOU" if self.is_input else "◆ OUTPUT"
        self.kind_label = QLabel(kind)
        self.kind_label.setStyleSheet(f"color:{accent}; font-weight:bold;")
        self._accent_key = ("ai" if self.is_ai else "input") if self.is_input else "output"
        self.cwd_label = QLabel(f"📁 {self.model.cwd}")
        self.cwd_label.setObjectName("CardMeta")
        self.cwd_label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        self.time_label = QLabel(self.model.timestamp)
        self.time_label.setObjectName("CardMeta")
        self.badge = QLabel()
        self.badge.setObjectName("Badge")
        for label in (self.kind_label, self.cwd_label, self.time_label, self.badge):
            label.setTextFormat(Qt.TextFormat.PlainText)  # cwd comes from the shell
        header.addWidget(self.kind_label)
        header.addWidget(self.cwd_label)
        header.addWidget(self.time_label)
        header.addWidget(self.badge)
        header.addStretch()

        self.copy_btn = self._button("📋 Copy", "Copy to clipboard", self._copy)
        header.addWidget(self.copy_btn)
        if self.is_input and not self.is_ai:
            # Not on AI cards: re-running AI-written text in *your* shell would skip the sandbox.
            self.edit_btn = self._button("✎ Edit", "Load into your input box", self._load)
            self.run_btn = self._button("▶ Run", "Run again (Shift+click: load into input)", self._run)
            header.addWidget(self.edit_btn)
            header.addWidget(self.run_btn)
        elif not self.is_input:
            self.save_btn = self._button("💾 Save", "Save output to a file", self._save)
            self.fold_btn = self._button("▾", "Collapse / expand", self.toggle_collapsed)
            header.addWidget(self.save_btn)
            header.addWidget(self.fold_btn)
        lay.addLayout(header)

        self.body = QTextEdit(self)
        self.body.setObjectName("CardBody")
        self.body.setReadOnly(True)
        self.body.setFont(mono_font())
        self.body.setFrameShape(QFrame.Shape.NoFrame)
        self.body.setLineWrapMode(QTextEdit.LineWrapMode.WidgetWidth)
        self.body.setWordWrapMode(QTextOption.WrapMode.WrapAnywhere)
        self.body.setTextInteractionFlags(
            Qt.TextInteractionFlag.TextSelectableByMouse | Qt.TextInteractionFlag.TextSelectableByKeyboard
        )
        self.body.setVerticalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAsNeeded)
        self.body.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self.body.document().setDocumentMargin(2)
        self.body.document().contentsChanged.connect(self._schedule_fit)
        lay.addWidget(self.body)

        self._fit_timer = QTimer(self)
        self._fit_timer.setSingleShot(True)
        self._fit_timer.setInterval(30)
        self._fit_timer.timeout.connect(self._fit_height)

    def _button(self, text: str, tip: str, slot) -> QPushButton:
        btn = QPushButton(text, self)
        btn.setObjectName("CardButton")
        btn.setToolTip(tip)
        btn.setCursor(Qt.CursorShape.PointingHandCursor)
        btn.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        btn.clicked.connect(slot)
        return btn

    # -- sizing ------------------------------------------------------------
    def _schedule_fit(self) -> None:
        if not self._fit_timer.isActive():
            self._fit_timer.start()

    def _fit_height(self) -> None:
        if self.collapsed:
            return
        doc = self.body.document()
        doc.setTextWidth(max(50, self.body.viewport().width()))
        h = math.ceil(doc.size().height()) + 2 * self.body.frameWidth() + 2
        if not self.model.raw_bytes and not self.is_input:
            h = 0
        self.body.setFixedHeight(max(0, min(h, MAX_BODY_HEIGHT)))
        if h > MAX_BODY_HEIGHT and self.model.is_active:
            sb = self.body.verticalScrollBar()
            sb.setValue(sb.maximum())

    def resizeEvent(self, event) -> None:  # noqa: N802 (Qt API)
        super().resizeEvent(event)
        self._schedule_fit()

    # -- actions -------------------------------------------------------------
    def text(self) -> str:
        return self.model.clean_text

    def _copy(self) -> None:
        QApplication.clipboard().setText(self.text())
        self.copy_btn.setText("✓ Copied!")
        QTimer.singleShot(1500, lambda: self.copy_btn.setText("📋 Copy"))

    def _run(self) -> None:
        if QApplication.keyboardModifiers() & Qt.KeyboardModifier.ShiftModifier:
            self.load_requested.emit(self.text())
        else:
            self.rerun_requested.emit(self.text())

    def _load(self) -> None:
        self.load_requested.emit(self.text())

    def _save(self) -> None:
        name, _ = QFileDialog.getSaveFileName(
            self, "Save output", f"{self.model.cwd}/output_{self.model.started:%Y%m%d_%H%M%S}.txt"
        )
        if name:
            with open(name, "w", encoding="utf-8") as f:
                f.write(self.text())

    def toggle_collapsed(self) -> None:
        self.collapsed = not self.collapsed
        self.body.setVisible(not self.collapsed)
        if not self.is_input:
            self.fold_btn.setText("▸" if self.collapsed else "▾")
        if not self.collapsed:
            self._fit_height()

    # -- streaming -------------------------------------------------------------
    def append_bytes(self, chunk: bytes) -> None:
        self.model.append(chunk)
        self.sink.feed(chunk)

    def has_visible_text(self) -> bool:
        return bool(self.body.toPlainText().strip())

    def mark_finished(self, exit_code: Optional[int]) -> None:
        self.model.finish(exit_code)
        self._refresh_badge()

    def restyle(self) -> None:
        """Re-read COLORS after the user changed them (already-rendered output keeps its colors)."""
        self.kind_label.setStyleSheet(f"color:{COLORS[self._accent_key]}; font-weight:bold;")
        self._refresh_badge()
        self.sink._formats.clear()
        self.style().unpolish(self)
        self.style().polish(self)

    def _refresh_badge(self) -> None:
        m = self.model
        if m.is_active:
            text, color = ("● running" if self.is_input else "streaming…"), COLORS["warn"]
        elif m.exit_code is None:
            text, color = "", COLORS["muted"]
        elif m.exit_code == 0:
            text, color = "✓ 0", COLORS["ok"]
        else:
            text, color = f"✗ {m.exit_code}", COLORS["error"]
        if not m.is_active and m.duration is not None and m.duration >= 0.5:
            text += f"  {m.duration:.1f}s"
        self.badge.setText(text)
        self.badge.setStyleSheet(f"color:{color}; font-weight:bold;")

