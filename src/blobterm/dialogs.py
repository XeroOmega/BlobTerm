"""Dialogs: confirm running a browser blob, and Firefox pairing."""

from __future__ import annotations

from typing import Optional

from PySide6.QtCore import Qt, QTimer
from PySide6.QtWidgets import (
    QApplication,
    QDialog,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPlainTextEdit,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from blobterm.paste_guard import is_dangerous, visible_controls
from blobterm.theme import COLORS, mono_font

RUN, LOAD, CANCEL = "run", "load", "cancel"


def plain_label(text: str = "", parent: Optional[QWidget] = None) -> QLabel:
    """A QLabel that never interprets its text as HTML."""
    label = QLabel(parent)
    label.setTextFormat(Qt.TextFormat.PlainText)
    label.setText(text)
    return label


class RunConfirmDialog(QDialog):
    """Shows exactly what a web page asked BlobTerm to run.

    Control and bidi characters are made visible, so text hidden on the page
    (zero-size fonts, transparent spans, right-to-left overrides) shows up.
    """

    def __init__(self, code: str, cwd: str, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.choice = CANCEL
        self.setWindowTitle("Run blob from Firefox?")
        self.setModal(True)
        self.resize(760, 460)
        lay = QVBoxLayout(self)

        lines = code.count("\n") + 1
        head = plain_label(f"A web page asked BlobTerm to run this ({lines} lines, {len(code):,} chars) in:\n{cwd}")
        head.setWordWrap(True)
        lay.addWidget(head)
        warn = plain_label("Review it carefully: the page decides what is sent, including text "
                           "that may have been invisible on the page.")
        warn.setWordWrap(True)
        warn.setStyleSheet(f"color:{COLORS['warn']};")
        lay.addWidget(warn)
        if visible_controls(code) != code:
            lay.addWidget(self._alert("⚠ Contains hidden control / bidi characters (shown as ␀ or ⟦U+…⟧)."))
        if is_dangerous(code):
            lay.addWidget(self._alert("⚠ Contains exit / exec / errexit – it will run in a separate shell."))

        view = QPlainTextEdit(visible_controls(code))
        view.setReadOnly(True)
        view.setFont(mono_font())
        view.setLineWrapMode(QPlainTextEdit.LineWrapMode.WidgetWidth)
        view.setObjectName("InputEditor")
        view.setStyleSheet(f"QPlainTextEdit {{ border:1px solid {COLORS['input']}; border-radius:6px; }}")
        lay.addWidget(view, 1)

        buttons = QHBoxLayout()
        buttons.addStretch()
        cancel = QPushButton("Cancel")
        load = QPushButton("📥 Load into input")
        run = QPushButton("▶ Run")
        run.setObjectName("RunButton")
        for btn, choice in ((cancel, CANCEL), (load, LOAD), (run, RUN)):
            btn.clicked.connect(lambda _=False, c=choice: self._choose(c))
            btn.setAutoDefault(False)
            buttons.addWidget(btn)
        load.setDefault(True)  # Enter never runs by accident
        load.setFocus()
        lay.addLayout(buttons)

    def _alert(self, text: str) -> QLabel:
        label = plain_label(text)
        label.setStyleSheet(f"color:{COLORS['input']}; font-weight:bold;")
        return label

    def _choose(self, choice: str) -> None:
        self.choice = choice
        self.accept() if choice != CANCEL else self.reject()


def confirm_run(parent: QWidget, code: str, cwd: str) -> str:
    dlg = RunConfirmDialog(code, cwd, parent)
    dlg.exec()
    return dlg.choice


class PairDialog(QDialog):
    """Shows the bridge pairing code to paste into the Firefox extension."""

    def __init__(self, token: str, token_path: str, bridge_status: str,
                 parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.setWindowTitle("Pair the Firefox extension")
        self.resize(640, 260)
        lay = QVBoxLayout(self)
        intro = plain_label(
            "1. In Firefox, open Add-ons → Send to BlobTerm → Preferences (or click the\n"
            "   extension's toolbar button).\n"
            "2. Paste this pairing code and press Save. The extension checks it right away.\n\n"
            "Keep it private: anyone with this code can send commands to BlobTerm."
        )
        lay.addWidget(intro)
        row = QHBoxLayout()
        self.field = QLineEdit(token)
        self.field.setReadOnly(True)
        self.field.setFont(mono_font(10))
        self.field.setEchoMode(QLineEdit.EchoMode.Password)
        show = QPushButton("👁 Show")
        show.setCheckable(True)
        show.toggled.connect(lambda on: self.field.setEchoMode(
            QLineEdit.EchoMode.Normal if on else QLineEdit.EchoMode.Password))
        self.copy_btn = QPushButton("📋 Copy")
        self.copy_btn.clicked.connect(self._copy)
        row.addWidget(self.field, 1)
        row.addWidget(show)
        row.addWidget(self.copy_btn)
        lay.addLayout(row)
        meta = plain_label(f"Stored in {token_path}\n{bridge_status}")
        meta.setObjectName("Hint")
        lay.addWidget(meta)
        close = QPushButton("Close")
        close.clicked.connect(self.accept)
        lay.addWidget(close, 0, Qt.AlignmentFlag.AlignRight)
        self._token = token

    def _copy(self) -> None:
        QApplication.clipboard().setText(self._token)
        self.copy_btn.setText("✓ Copied")
        QTimer.singleShot(1500, lambda: self.copy_btn.setText("📋 Copy"))
