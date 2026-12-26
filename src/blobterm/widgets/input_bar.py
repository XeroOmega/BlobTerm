"""Multi-line command input with cwd badge and history."""

from __future__ import annotations

from typing import List, Optional

from PySide6.QtCore import Qt, Signal
from PySide6.QtGui import QKeyEvent, QTextCursor
from PySide6.QtWidgets import (
    QApplication,
    QFrame,
    QHBoxLayout,
    QLabel,
    QPlainTextEdit,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from blobterm.paste_guard import sanitize
from blobterm.theme import mono_font

MAX_EDITOR_LINES = 10


def normalize_paste(text: str) -> tuple[str, int]:
    """Clean pasted text: line endings -> ``\n``, NBSP -> space, and control /
    bidi-override characters removed (they could act as readline keystrokes
    or disguise what runs).  Returns ``(text, removed_count)``."""
    return sanitize(text.replace("\u00a0", " "))


class _Editor(QPlainTextEdit):
    submitted = Signal()
    history_prev = Signal()
    history_next = Signal()
    pasted_unsafe = Signal(int)

    def keyPressEvent(self, e: QKeyEvent) -> None:  # noqa: N802
        key, mods = e.key(), e.modifiers()
        if key in (Qt.Key.Key_Return, Qt.Key.Key_Enter):
            if mods & Qt.KeyboardModifier.ShiftModifier:
                self.insertPlainText("\n")
            else:
                self.submitted.emit()
            return
        cur = self.textCursor()
        if key == Qt.Key.Key_Up and not mods and cur.blockNumber() == 0:
            self.history_prev.emit()
            return
        if key == Qt.Key.Key_Down and not mods and cur.blockNumber() == self.blockCount() - 1:
            self.history_next.emit()
            return
        super().keyPressEvent(e)

    def insertFromMimeData(self, source) -> None:  # noqa: N802
        # Paste as plain text and normalise line endings from web/AI UIs.
        if source.hasText():
            text, removed = normalize_paste(source.text())
            self.insertPlainText(text)
            if removed:
                self.pasted_unsafe.emit(removed)
        else:
            super().insertFromMimeData(source)


class InputBar(QFrame):
    """Command entry.  Emits :attr:`command_executed` with the full text."""

    command_executed = Signal(str)
    notice = Signal(str)
    #: Text changed by typing / pasting / loading – not by Up/Down history browsing.
    edited = Signal()

    def __init__(self, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.setObjectName("InputBar")
        self._cwd = "/"
        self._history: List[str] = []
        self._hist_pos = 0
        self._draft = ""
        self._busy = False
        self._navigating = False
        self._build()

    def _build(self) -> None:
        outer = QVBoxLayout(self)
        outer.setContentsMargins(8, 6, 8, 6)
        outer.setSpacing(4)

        top = QHBoxLayout()
        self.cwd_label = QLabel()
        self.cwd_label.setObjectName("CwdBadge")
        self.mode_label = QLabel()
        self.mode_label.setObjectName("ModeBadge")
        self.lines_label = QLabel()
        for label in (self.cwd_label, self.mode_label, self.lines_label):
            label.setTextFormat(Qt.TextFormat.PlainText)  # cwd is untrusted
        self.lines_label.setObjectName("Hint")
        top.addWidget(self.cwd_label)
        top.addWidget(self.mode_label)
        top.addStretch()
        top.addWidget(self.lines_label)
        outer.addLayout(top)

        row = QHBoxLayout()
        self.editor = _Editor(self)
        self.editor.setObjectName("InputEditor")
        self.editor.setFont(mono_font())
        self.editor.setTabChangesFocus(False)
        self.editor.setLineWrapMode(QPlainTextEdit.LineWrapMode.WidgetWidth)
        self.editor.submitted.connect(self.submit)
        self.editor.history_prev.connect(self._history_prev)
        self.editor.history_next.connect(self._history_next)
        self.editor.textChanged.connect(self._update_height)
        self.editor.textChanged.connect(self._on_text_changed)
        self.editor.pasted_unsafe.connect(self._report_removed)
        self.paste_btn = QPushButton("📋 Paste")
        self.paste_btn.setObjectName("PasteButton")
        self.paste_btn.setToolTip("Paste the clipboard into the input box (Ctrl+V)")
        self.paste_btn.setCursor(Qt.CursorShape.PointingHandCursor)
        self.paste_btn.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        self.paste_btn.clicked.connect(self.paste_clipboard)
        self.run_btn = QPushButton("▶ Run")
        self.run_btn.setObjectName("RunButton")
        self.run_btn.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        self.run_btn.clicked.connect(self.submit)
        buttons = QVBoxLayout()
        buttons.setSpacing(4)
        buttons.addStretch(1)
        buttons.addWidget(self.paste_btn)
        buttons.addWidget(self.run_btn)
        row.addWidget(self.editor, 1)
        row.addLayout(buttons)
        outer.addLayout(row)

        clipboard = QApplication.clipboard()
        clipboard.dataChanged.connect(self._update_paste_button)
        self._update_paste_button()

        self.set_cwd(self._cwd)
        self.set_busy(False)
        self._update_height()

    # -- public API ----------------------------------------------------------
    def text(self) -> str:
        return self.editor.toPlainText()

    def set_text(self, text: str) -> None:
        self.editor.setPlainText(text)
        self.editor.moveCursor(QTextCursor.MoveOperation.End)
        self.editor.setFocus()

    def insert_text(self, text: str) -> None:
        self.editor.insertPlainText(text)
        self.editor.setFocus()

    def paste_clipboard(self) -> None:
        """Insert the clipboard text at the cursor (replacing any selection)."""
        text = QApplication.clipboard().text()
        if not text:
            self._update_paste_button()
            return
        clean, removed = normalize_paste(text)
        self.editor.insertPlainText(clean)
        self._report_removed(removed)
        self.editor.ensureCursorVisible()
        self.editor.setFocus()

    def _report_removed(self, removed: int) -> None:
        if removed:
            self.notice.emit(f"⚠ Removed {removed} hidden control/bidi character(s) from the pasted text")

    def _update_paste_button(self) -> None:
        has_text = bool(QApplication.clipboard().text())
        self.paste_btn.setEnabled(has_text)
        self.paste_btn.setToolTip(
            "Paste the clipboard into the input box (Ctrl+V)" if has_text else "Clipboard is empty"
        )

    def clear(self) -> None:
        self.editor.clear()

    def focus(self) -> None:
        self.editor.setFocus()

    def set_cwd(self, cwd: str) -> None:
        self._cwd = cwd
        self.cwd_label.setText(f"📁 {cwd}")
        self.cwd_label.setToolTip(cwd)

    def set_busy(self, busy: bool) -> None:
        """While a command runs, Enter sends the line to its stdin."""
        self._busy = busy
        if busy:
            self.mode_label.setText("● running – Enter sends input to the program, Ctrl+C interrupts")
            self.editor.setPlaceholderText("stdin for the running program…")
            self.run_btn.setText("⏎ Send")
        else:
            self.mode_label.setText("")
            self.editor.setPlaceholderText("Enter a command or paste an AI blob…  (Shift+Enter = newline)")
            self.run_btn.setText("▶ Run")

    @property
    def busy(self) -> bool:
        return self._busy

    def set_history(self, commands: List[str]) -> None:
        self._history = list(commands)
        self._hist_pos = len(self._history)
        self._draft = ""

    def add_history(self, command: str, limit: int = 5000) -> None:
        if command.strip() and (not self._history or self._history[-1] != command):
            self._history.append(command)
            del self._history[:-limit]
        self._hist_pos = len(self._history)

    def history(self) -> List[str]:
        return list(self._history)

    def submit(self) -> None:
        text = self.text()
        self._hist_pos = len(self._history)
        self._draft = ""
        self.editor.clear()
        self.command_executed.emit(text)

    def _on_text_changed(self) -> None:
        if not self._navigating and self.text():
            self.edited.emit()

    def _show_history(self, text: str) -> None:
        self._navigating = True
        try:
            self.set_text(text)
        finally:
            self._navigating = False

    # -- history ---------------------------------------------------------------
    def _history_prev(self) -> None:
        if not self._history or self._hist_pos == 0:
            return
        if self._hist_pos == len(self._history):
            self._draft = self.text()
        self._hist_pos -= 1
        self._show_history(self._history[self._hist_pos])

    def _history_next(self) -> None:
        if self._hist_pos >= len(self._history):
            return
        self._hist_pos += 1
        self._show_history(self._draft if self._hist_pos == len(self._history) else self._history[self._hist_pos])

    # -- sizing ------------------------------------------------------------------
    def _update_height(self) -> None:
        lines = max(1, self.editor.document().blockCount())
        fm = self.editor.fontMetrics()
        visible = min(lines, MAX_EDITOR_LINES)
        self.editor.setFixedHeight(fm.lineSpacing() * visible + 14)
        n = len(self.text())
        self.lines_label.setText(f"{lines} lines · {n:,} chars" if lines > 1 or n > 200 else "")
