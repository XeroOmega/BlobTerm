"""Application-wide keyboard shortcuts.

=================  ==========================================================
Ctrl+C             copy the selection if there is one, otherwise interrupt
                   the running command (or clear the input box when idle)
Ctrl+Shift+C       copy selection
Ctrl+B             save the clipboard to a file and insert its name
Ctrl+D             send EOF when the input box is empty
Ctrl+L             clear the feed
Ctrl+Z             suspend the running command
=================  ==========================================================

Keys typed while a read-only card has focus are redirected to the input box.
While the raw (alternate-screen) view has focus every key goes to the PTY.
"""

from __future__ import annotations

import os
from datetime import datetime
from typing import Optional

from PySide6.QtCore import QEvent, QObject, Qt, Signal
from PySide6.QtGui import QKeyEvent
from PySide6.QtWidgets import QApplication, QInputDialog, QLabel, QMessageBox, QPlainTextEdit, QTextEdit, QWidget

from blobterm.fallback.raw_view import RawView

CTRL = Qt.KeyboardModifier.ControlModifier
SHIFT = Qt.KeyboardModifier.ShiftModifier


def selected_text(widget: Optional[QWidget]) -> str:
    if isinstance(widget, (QTextEdit, QPlainTextEdit)):
        cur = widget.textCursor()
        if cur.hasSelection():
            return cur.selectedText().replace("\u2029", "\n").replace("\u2028", "\n")
    if isinstance(widget, QLabel) and widget.hasSelectedText():
        return widget.selectedText()
    return ""


class ShortcutHandler(QObject):
    paste_file_saved = Signal(str, int)
    clear_requested = Signal()
    message = Signal(str)

    def __init__(self, pty_engine, input_bar, window: Optional[QWidget] = None,
                 parent: Optional[QObject] = None) -> None:
        super().__init__(parent)
        self.pty = pty_engine
        self.input_bar = input_bar
        self.window = window
        self.cwd = os.getcwd()
        self.is_busy = lambda: False  # replaced by the main window
        self.interrupt_override = lambda: False  # True if it handled Ctrl+C (AI view)

    def set_cwd(self, cwd: str) -> None:
        if cwd:
            self.cwd = cwd

    # -- event filter --------------------------------------------------------
    def eventFilter(self, obj: QObject, event: QEvent) -> bool:  # noqa: N802
        if event.type() != QEvent.Type.KeyPress:
            return False
        focus = QApplication.focusWidget()
        if focus is None or (self.window is not None and focus.window() is not self.window):
            return False  # dialogs etc. behave normally
        if isinstance(focus, RawView):
            return False  # full-screen program gets every key
        if obj is not focus:
            return False  # handle each key once, when it reaches the focus widget
        return self.handle_key(focus, event)

    def handle_key(self, focus: QWidget, event: QKeyEvent) -> bool:
        key, mods = event.key(), event.modifiers()

        if mods == CTRL | SHIFT and key == Qt.Key.Key_C:
            self.copy_selection(focus)
            return True
        if mods == CTRL and key == Qt.Key.Key_C:
            if self.copy_selection(focus):
                return True
            if not self.input_bar.text() and self.interrupt_override():
                return True
            if self.is_busy() or not self.input_bar.text():
                self.pty.send_interrupt()
            else:
                self.input_bar.clear()
            return True
        if mods == CTRL and key == Qt.Key.Key_B:
            self.paste_blob_to_file()
            return True
        if mods == CTRL and key == Qt.Key.Key_D and not self.input_bar.text():
            self.pty.send_eof()
            return True
        if mods == CTRL and key == Qt.Key.Key_L:
            self.clear_requested.emit()
            return True
        if mods == CTRL and key == Qt.Key.Key_Z and self.is_busy():
            self.pty.write(b"\x1a")
            return True

        # Typing while a read-only card body is focused → go to the input box.
        if (isinstance(focus, (QTextEdit, QPlainTextEdit)) and focus.isReadOnly()
                and not (mods & (CTRL | Qt.KeyboardModifier.AltModifier | Qt.KeyboardModifier.MetaModifier))
                and event.text() and event.text().isprintable()):
            self.input_bar.insert_text(event.text())
            return True
        return False

    # -- actions ---------------------------------------------------------------
    def copy_selection(self, focus: Optional[QWidget]) -> bool:
        text = selected_text(focus)
        if text:
            QApplication.clipboard().setText(text)
            self.message.emit(f"Copied {len(text):,} chars")
            return True
        return False

    def paste_blob_to_file(self) -> None:
        text = QApplication.clipboard().text()
        parent = self.window or self.input_bar
        if not text:
            self.message.emit("Clipboard is empty – nothing to save")
            return
        default_name = f"blob_{datetime.now():%Y%m%d_%H%M%S}.txt"
        dlg = QInputDialog(parent)
        dlg.setWindowTitle("Paste Blob to File")
        dlg.setLabelText(f"Save {len(text):,} chars ({text.count(chr(10)) + 1} lines) to a file in\n{self.cwd}:")
        dlg.setTextValue(default_name)
        for label in dlg.findChildren(QLabel):
            label.setTextFormat(Qt.TextFormat.PlainText)  # cwd may contain "<…>"
        if dlg.exec() != QInputDialog.DialogCode.Accepted:
            return
        filename = dlg.textValue().strip()
        if not filename:
            return
        target = os.path.expanduser(filename)
        if not os.path.isabs(target):
            target = os.path.join(self.cwd, target)
        if os.path.islink(target):
            _message(parent, QMessageBox.Icon.Warning, "Not saved",
                     f"{target} is a symbolic link – choose another name.")
            return
        if os.path.lexists(target):
            if _message(parent, QMessageBox.Icon.Question, "Overwrite?", f"{target} exists. Overwrite it?",
                        QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No) \
                    != QMessageBox.StandardButton.Yes:
                return
        try:
            os.makedirs(os.path.dirname(target) or ".", exist_ok=True)
            fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o644)
            with os.fdopen(fd, "w", encoding="utf-8", newline="") as f:
                f.write(text.replace("\r\n", "\n"))
        except OSError as exc:
            _message(parent, QMessageBox.Icon.Warning, "Save failed", str(exc))
            return
        self.input_bar.insert_text(filename)
        self.paste_file_saved.emit(target, len(text))


def _message(parent, icon, title: str, text: str,
             buttons=QMessageBox.StandardButton.Ok) -> QMessageBox.StandardButton:
    """QMessageBox that shows *text* literally (file names may contain HTML)."""
    box = QMessageBox(icon, title, text, buttons, parent)
    box.setTextFormat(Qt.TextFormat.PlainText)
    return QMessageBox.StandardButton(box.exec())
