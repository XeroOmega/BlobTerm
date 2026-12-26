"""Dialogs: browser-blob confirmation, Firefox pairing, AI work dirs and history."""

from __future__ import annotations

import html
from typing import Optional

from PySide6.QtCore import Qt, QTimer, Signal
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
        view.setStyleSheet(f"QPlainTextEdit {{ border:1px solid {COLORS['error']}; border-radius:6px; }}")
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
        label.setStyleSheet(f"color:{COLORS['error']}; font-weight:bold;")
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


class WorkdirApprovalDialog(QDialog):
    """An AI agent asks for a sandboxed session in a work directory.

    Non-modal: the bridge request waits for :attr:`finished_with`
    (``workdir or None``, ``remember``) while the rest of BlobTerm stays usable.
    """

    def __init__(self, label: str, client: str, workdir: str, validate,
                 parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        from PySide6.QtWidgets import QCheckBox, QFileDialog  # noqa: F401  (local: rarely used)

        self.setWindowTitle("AI wants a BlobTerm session")
        self.resize(640, 300)
        self._validate = validate
        self._result: tuple[Optional[str], bool] = (None, False)
        self.on_done = lambda workdir, remember: None
        lay = QVBoxLayout(self)
        head = plain_label(f"🤖 {label}" + (f"   ({client})" if client and client != label else ""))
        head.setStyleSheet(f"color:{COLORS['ai']}; font-weight:bold; font-size:14px;")
        lay.addWidget(head)
        info = plain_label(
            "wants to run commands in BlobTerm. Its commands run in a sandbox: only this work "
            "directory is visible and writable in your home, system folders are read-only, and "
            "the network is off until you turn it on.")
        info.setWordWrap(True)
        lay.addWidget(info)
        row = QHBoxLayout()
        self.path = QLineEdit(workdir)
        self.path.setFont(mono_font(10))
        browse = QPushButton("📂 Choose…")
        browse.clicked.connect(self._browse)
        row.addWidget(self.path, 1)
        row.addWidget(browse)
        lay.addLayout(row)
        self.error = plain_label("")
        self.error.setStyleSheet(f"color:{COLORS['error']};")
        self.error.setWordWrap(True)
        lay.addWidget(self.error)
        self.remember = QCheckBox("Always allow AI sessions in this folder without asking")
        lay.addWidget(self.remember)
        buttons = QHBoxLayout()
        buttons.addStretch()
        deny = QPushButton("Deny")
        allow = QPushButton("🤖 Allow")
        allow.setObjectName("RunButton")
        deny.clicked.connect(self.reject)
        allow.clicked.connect(self._allow)
        deny.setDefault(True)
        buttons.addWidget(deny)
        buttons.addWidget(allow)
        lay.addLayout(buttons)
        self.finished.connect(lambda _code: self.on_done(*self._result))

    def _browse(self) -> None:
        from PySide6.QtWidgets import QFileDialog

        chosen = QFileDialog.getExistingDirectory(self, "AI work directory", self.path.text())
        if chosen:
            self.path.setText(chosen)

    def _allow(self) -> None:
        try:
            workdir = self._validate(self.path.text().strip())
        except ValueError as exc:
            self.error.setText(f"✗ {exc}")
            return
        self._result = (workdir, self.remember.isChecked())
        self.accept()


class AIHistoryDialog(QDialog):
    """Read-only list of commands AI agents ran: when, who, where."""

    def __init__(self, entries, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        from datetime import datetime

        from PySide6.QtWidgets import QTreeWidget, QTreeWidgetItem

        self.setWindowTitle("AI command history")
        self.resize(980, 560)
        lay = QVBoxLayout(self)
        tree = QTreeWidget()
        tree.setHeaderLabels(["When", "Who", "Work dir", "Command"])
        tree.setRootIsDecorated(False)
        tree.setUniformRowHeights(True)
        for e in reversed(entries):
            when = datetime.fromtimestamp(e.ts).strftime("%Y-%m-%d %H:%M:%S") if e.ts else ""
            first = e.cmd.splitlines()[0] if e.cmd else ""
            more = f"  (+{e.cmd.count(chr(10))} lines)" if "\n" in e.cmd else ""
            item = QTreeWidgetItem([when, e.by, e.extra.get("workdir", e.cwd), first[:300] + more])
            item.setToolTip(3, html.escape(e.cmd[:4000]))  # AI-controlled: never rich text
            item.setToolTip(1, html.escape(e.extra.get("client", "")))
            tree.addTopLevelItem(item)
        for col, width in ((0, 150), (1, 200), (2, 240)):
            tree.setColumnWidth(col, width)
        tree.setFont(mono_font(10))
        self.tree = tree
        lay.addWidget(plain_label(f"{len(entries):,} AI commands (newest first; hover a command for the full text)"))
        lay.addWidget(tree, 1)
        close = QPushButton("Close")
        close.clicked.connect(self.accept)
        lay.addWidget(close, 0, Qt.AlignmentFlag.AlignRight)


class ColorsDialog(QDialog):
    """Pick every BlobTerm color; saved to ``~/.config/blobterm/colors.json``."""

    applied = Signal()

    def __init__(self, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        from PySide6.QtWidgets import QGridLayout, QGroupBox, QScrollArea

        from blobterm import theme
        from blobterm.ansi import PALETTE_16

        self._theme = theme
        self.setWindowTitle("BlobTerm colors")
        self.resize(720, 640)
        self.ui = dict(theme.COLORS)
        self.ansi = list(PALETTE_16)
        self._buttons: dict[object, QPushButton] = {}

        lay = QVBoxLayout(self)
        intro = plain_label(f"Click a swatch to change it. Saved to {theme.colors_path()} "
                            "(you can also edit that file; only changed colors are stored).")
        intro.setWordWrap(True)
        intro.setObjectName("Hint")
        lay.addWidget(intro)
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        body = QWidget()
        body.setObjectName("Central")
        b_lay = QVBoxLayout(body)

        ui_box = QGroupBox("Blobs and window")
        grid = QGridLayout(ui_box)
        for row, (key, label) in enumerate(theme.COLOR_LABELS.items()):
            grid.addWidget(plain_label(label), row, 0)
            grid.addWidget(self._swatch(key), row, 1)
        b_lay.addWidget(ui_box)

        ansi_box = QGroupBox("Program output colors (ANSI 16-color palette)")
        grid = QGridLayout(ansi_box)
        for i, name in enumerate(theme.ANSI_NAMES):
            r, c = i % 8, (i // 8) * 2
            grid.addWidget(plain_label(name), r, c)
            grid.addWidget(self._swatch(i), r, c + 1)
        b_lay.addWidget(ansi_box)
        scroll.setWidget(body)
        lay.addWidget(scroll, 1)

        self.error = plain_label("")
        self.error.setStyleSheet(f"color:{theme.COLORS['error']};")
        lay.addWidget(self.error)
        buttons = QHBoxLayout()
        reset = QPushButton("↺ Reset to defaults")
        reset.clicked.connect(self.reset_defaults)
        buttons.addWidget(reset)
        buttons.addStretch()
        cancel = QPushButton("Cancel")
        cancel.clicked.connect(self.reject)
        save = QPushButton("✓ Save")
        save.setObjectName("RunButton")
        save.clicked.connect(self.save)
        buttons.addWidget(cancel)
        buttons.addWidget(save)
        lay.addLayout(buttons)

    def _get(self, key) -> str:
        return self.ansi[key] if isinstance(key, int) else self.ui[key]

    def _set(self, key, value: str) -> None:
        if isinstance(key, int):
            self.ansi[key] = value
        else:
            self.ui[key] = value
        self._paint(key)

    def _swatch(self, key) -> QPushButton:
        btn = QPushButton()
        btn.setFixedSize(110, 26)
        btn.setFont(mono_font(10))
        btn.clicked.connect(lambda _=False, k=key: self._pick(k))
        self._buttons[key] = btn
        self._paint(key)
        return btn

    def _paint(self, key) -> None:
        from PySide6.QtGui import QColor

        value = self._get(key)
        fg = "#000000" if QColor(value).lightness() > 128 else "#ffffff"
        btn = self._buttons[key]
        btn.setText(value)
        btn.setStyleSheet(f"QPushButton {{ background-color:{value}; color:{fg}; "
                          "border:1px solid #888; border-radius:4px; }")

    def _pick(self, key) -> None:
        from PySide6.QtGui import QColor
        from PySide6.QtWidgets import QColorDialog

        color = QColorDialog.getColor(QColor(self._get(key)), self, "Pick a color")
        if color.isValid():
            self._set(key, color.name())

    def reset_defaults(self) -> None:
        from blobterm.ansi import DEFAULT_PALETTE_16

        for key, value in self._theme.DEFAULT_COLORS.items():
            self._set(key, value)
        for i, value in enumerate(DEFAULT_PALETTE_16):
            self._set(i, value)

    def save(self) -> None:
        from blobterm.ansi import PALETTE_16

        try:
            self._theme.save_user_colors(self.ui, self.ansi)
        except OSError as exc:
            self.error.setText(f"✗ Could not save: {exc}")
            return
        self._theme.COLORS.update(self.ui)
        PALETTE_16[:] = self.ansi
        self.applied.emit()
        self.accept()
