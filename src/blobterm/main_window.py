"""Main BlobTerm window."""

from __future__ import annotations

import os
from datetime import datetime
from typing import Optional

from PySide6.QtCore import Qt, QTimer
from PySide6.QtGui import QFontMetrics
from PySide6.QtWidgets import (
    QApplication,
    QFrame,
    QHBoxLayout,
    QLabel,
    QMainWindow,
    QPushButton,
    QStackedWidget,
    QVBoxLayout,
    QWidget,
)

from blobterm import dialogs
from blobterm.blob_manager import BlobManager
from blobterm.fallback.raw_view import RawView
from blobterm.history import HistoryStore
from blobterm.ipc_server import BlobTermBridge, default_token_path
from blobterm.osc_parser import OscParser
from blobterm.paste_guard import PasteGuard, sanitize
from blobterm.pty_engine import PtyEngine
from blobterm.shortcuts import ShortcutHandler
from blobterm.theme import mono_font
from blobterm.widgets.input_bar import InputBar
from blobterm.widgets.terminal_feed import TerminalFeed


class BlobTermWindow(QMainWindow):
    def __init__(self, shell: Optional[str] = None, cwd: Optional[str] = None,
                 autostart: bool = True, history: Optional[HistoryStore] = None) -> None:
        super().__init__()
        self.setWindowTitle("BlobTerm")
        self.resize(1120, 780)
        self.cwd = os.path.abspath(cwd or os.getcwd())
        self._pending_script: Optional[str] = None
        self._busy = False
        self._shell_ready = False
        self._queued: list[str] = []
        self._integration = True  # shell reports OSC 133 marks
        #: Hook used for "run" requests from the browser (replaced in tests).
        self.confirm_bridge_run = lambda code: dialogs.confirm_run(self, code, self.cwd)

        self.pty = PtyEngine(shell=shell, cwd=self.cwd, parent=self)
        self.paste_guard = PasteGuard(shell or os.environ.get("SHELL", "/bin/bash"))
        self.parser = OscParser(parent=self)
        self._build_ui()
        self._wire()

        self.history = history if history is not None else HistoryStore()
        self.input_bar.set_history(self.history.commands())

        self.bridge = BlobTermBridge(parent=self)
        self.bridge.payload_received.connect(self._on_bridge_payload)
        if not self.bridge.start():
            QTimer.singleShot(1500, lambda: self.flash(f"Firefox bridge off: {self.bridge.error}", 8000))
        if autostart:
            QTimer.singleShot(0, self.start_shell)

    # -- construction ------------------------------------------------------
    def _build_ui(self) -> None:
        central = QWidget(self)
        central.setObjectName("Central")
        root = QVBoxLayout(central)
        root.setContentsMargins(10, 8, 10, 10)
        root.setSpacing(8)

        self.banner = QFrame()
        self.banner.setObjectName("Banner")
        b_lay = QHBoxLayout(self.banner)
        self.banner_label = dialogs.plain_label("Shell exited.")
        self.banner_label.setWordWrap(True)
        self.restart_btn = QPushButton("↻ Restart Shell")
        self.restart_btn.clicked.connect(self.restart_shell)
        b_lay.addWidget(self.banner_label)
        b_lay.addStretch()
        b_lay.addWidget(self.restart_btn)
        self.banner.hide()
        root.addWidget(self.banner)

        top = QHBoxLayout()
        title = QLabel("BlobTerm")
        title.setObjectName("Title")
        title.setTextFormat(Qt.TextFormat.PlainText)
        legend = QLabel("<span style='color:#e05263'>■ input</span>&nbsp;&nbsp;"
                        "<span style='color:#2dd4bf'>■ output</span>")
        legend.setTextFormat(Qt.TextFormat.RichText)  # fixed text, no user data
        self.status = dialogs.plain_label("")
        self.status.setObjectName("Status")
        self.paste_btn = QPushButton("📄 Paste to File  (Ctrl+B)")
        self.clear_btn = QPushButton("🧹 Clear  (Ctrl+L)")
        self.restart_top_btn = QPushButton("↻ Restart")
        self.pair_btn = QPushButton("🦊 Pair Firefox")
        self.pair_btn.setToolTip("Show the pairing code for the Send to BlobTerm extension")
        for b in (self.paste_btn, self.clear_btn, self.restart_top_btn, self.pair_btn):
            b.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        top.addWidget(title)
        top.addWidget(legend)
        top.addSpacing(16)
        top.addWidget(self.status, 1)
        top.addWidget(self.pair_btn)
        top.addWidget(self.paste_btn)
        top.addWidget(self.clear_btn)
        top.addWidget(self.restart_top_btn)
        root.addLayout(top)

        self.stack = QStackedWidget()
        self.feed = TerminalFeed()
        self.raw_view = RawView()
        self.stack.addWidget(self.feed)
        self.stack.addWidget(self.raw_view)
        root.addWidget(self.stack, 1)

        self.input_bar = InputBar()
        self.input_bar.set_cwd(self.cwd)
        root.addWidget(self.input_bar)
        self.setCentralWidget(central)

        self.manager = BlobManager(self.feed, parent=self)
        self.manager.set_cwd(self.cwd)
        self.shortcuts = ShortcutHandler(self.pty, self.input_bar, window=self, parent=self)
        self.shortcuts.set_cwd(self.cwd)
        self.shortcuts.is_busy = lambda: self._busy
        QApplication.instance().installEventFilter(self.shortcuts)
        QApplication.instance().aboutToQuit.connect(self.shutdown)

        self._status_timer = QTimer(self)
        self._status_timer.setSingleShot(True)
        self._status_timer.timeout.connect(lambda: self.status.setText(""))

        self._ready_timer = QTimer(self)
        self._ready_timer.setSingleShot(True)
        self._ready_timer.setInterval(8000)
        self._ready_timer.timeout.connect(self._on_integration_timeout)

    def _wire(self) -> None:
        self.input_bar.command_executed.connect(self.submit)
        self.manager.rerun_requested.connect(self.run_command)
        self.manager.load_requested.connect(self.input_bar.set_text)
        self.paste_btn.clicked.connect(self.shortcuts.paste_blob_to_file)
        self.clear_btn.clicked.connect(self.clear_feed)
        self.pair_btn.clicked.connect(self.show_pairing)
        self.input_bar.notice.connect(self.flash)
        self.restart_top_btn.clicked.connect(self.restart_shell)
        self.shortcuts.clear_requested.connect(self.clear_feed)
        self.shortcuts.message.connect(self.flash)
        self.shortcuts.paste_file_saved.connect(
            lambda path, n: self.flash(f"✓ Saved {n:,} chars → {path}")
        )

        self.pty.data_received.connect(self.parser.feed)
        self.pty.shell_exited.connect(self._on_shell_exited)
        self.pty.error_occurred.connect(self._on_shell_error)

        self.parser.prompt_ready.connect(self._on_prompt_ready)
        self.parser.output_started.connect(self.manager.on_output_started)
        self.parser.output_chunk.connect(self.manager.on_output_chunk)
        self.parser.unframed_output.connect(self.manager.on_unframed_output)
        self.parser.command_finished.connect(self._on_command_finished)
        self.parser.cwd_changed.connect(self._on_cwd_changed)
        self.parser.alt_screen_changed.connect(self._on_alt_screen)
        self.parser.alt_data.connect(self.raw_view.feed_bytes)
        self.parser.clear_requested.connect(self._on_output_clear)

        self.raw_view.key_bytes.connect(self.pty.write)
        self.raw_view.size_changed.connect(self._on_raw_resized)

    # -- shell lifecycle -----------------------------------------------------
    def start_shell(self) -> None:
        self._shell_ready = False
        self._integration = True
        self._sync_pty_size()
        self.pty.start()
        # Only marks carrying this session's secret are trusted.
        self.parser.reset(self.pty.nonce)
        if self.pty.running:
            self.banner.hide()
            self.flash(f"{self.pty.shell_name} started")
            self._ready_timer.start()
        self.input_bar.focus()

    def _on_integration_timeout(self) -> None:
        """No prompt marks arrived: a prompt theme or rc file broke the hooks."""
        if self._shell_ready or not self.pty.running:
            return
        self._integration = False
        self._shell_ready = True
        self.banner_label.setText(
            "⚠ Shell integration not detected (no prompt marks). Something in your shell "
            "config (prompt theme, PROMPT_COMMAND, exec) overrides BlobTerm's hooks. Commands "
            "still run, but output isn't split into blobs and exit codes aren't shown.")
        self.banner.show()
        self._flush_queue()

    def restart_shell(self) -> None:
        self.manager.abandon()
        self._set_busy(False)
        self._cleanup_pending_script()
        self.stack.setCurrentWidget(self.feed)
        self.pty.stop()
        self.start_shell()

    def _on_shell_exited(self, code: int) -> None:
        self._shell_ready = False
        self._set_busy(False)
        self._cleanup_pending_script()
        self.manager.abandon(f"[shell exited with status {code}]")
        self.stack.setCurrentWidget(self.feed)
        self.banner_label.setText(f"⚠ The shell exited with status {code}. "
                                  "Press Restart or run a command to start a new one.")
        self.banner.show()

    def _on_shell_error(self, msg: str) -> None:
        self.banner_label.setText(f"⚠ Shell error: {msg}")
        self.banner.show()

    # -- commands --------------------------------------------------------------
    def submit(self, text: str) -> None:
        """Input box Enter: stdin for a running program, else a new command."""
        if self._busy:
            data = text.replace("\r\n", "\n").encode("utf-8")
            if any(len(line) > 4095 for line in data.split(b"\n")):
                # Canonical tty mode silently drops everything past 4095 bytes per line.
                self.input_bar.set_text(text)
                self.flash("Line too long for terminal input (max 4095 bytes) – "
                           "save it to a file with Ctrl+B and redirect it instead", 8000)
                return
            self.pty.write(data + b"\n")
            return
        self.run_command(text)

    def run_command(self, text: str) -> None:
        cmd = text.replace("\r\n", "\n").strip("\n")
        if not cmd.strip():
            return
        if self._busy:
            self.flash("A command is still running – Ctrl+C to interrupt it first")
            return
        if not self.pty.running:
            self.start_shell()
        if not self._shell_ready:
            self._queued.append(cmd)
            self.flash("Waiting for the shell to start…")
            return
        self.manager.record_input(cmd, self.cwd)
        self.input_bar.add_history(cmd)
        if not self.history.add(cmd, self.cwd) and self.history.error:
            self.flash(f"History not saved: {self.history.error}", 6000)
            self.history.error = None
        prepared = self.paste_guard.prepare(cmd)
        self._pending_script = prepared.temp_script_path
        if self._integration:
            self._set_busy(True)
        else:
            # Without prompt marks we can't tell when it ends: never lock the input.
            self.manager.on_output_started()
            # We won't learn when it finishes; PasteGuard deletes it on exit.
            self._pending_script = None
        self.pty.write(prepared.pty_bytes)

    def _on_prompt_ready(self) -> None:
        if not self._shell_ready:
            self.pty.discard_init_files()
        self._ready_timer.stop()
        if not self._integration:
            self._integration = True
            self.banner.hide()
        self._shell_ready = True
        if self._busy:  # prompt came back without a D mark (e.g. Ctrl+C at PS2)
            self._on_command_finished(130, False)
        self._flush_queue()

    def _flush_queue(self) -> None:
        if self._queued:
            cmds, self._queued = self._queued, []
            self.run_command(cmds[0])
            self._queued.extend(cmds[1:])

    def _on_command_finished(self, rc: int, ran: bool) -> None:
        self.manager.on_command_finished(rc, ran)
        if self._busy:
            self._set_busy(False)
            self._cleanup_pending_script()

    def _set_busy(self, busy: bool) -> None:
        self._busy = busy
        self.input_bar.set_busy(busy)

    def _cleanup_pending_script(self) -> None:
        if self._pending_script:
            self.paste_guard.cleanup_script(self._pending_script)
            self._pending_script = None

    # -- Firefox bridge ----------------------------------------------------------
    def _on_bridge_payload(self, code: str, action: str) -> None:
        code = code.replace("\r\n", "\n")
        if action == "load":
            clean, removed = sanitize(code)
            self.input_bar.set_text(clean)
            self._bring_to_front()
            self.flash("📥 Loaded blob from Firefox" +
                       (f" (removed {removed} hidden control characters)" if removed else ""))
        elif action == "run":
            self._bring_to_front()
            # The page controls this text (hidden spans, swapped content…):
            # always show exactly what will run and let the user decide.
            choice = self.confirm_bridge_run(code)
            if choice == dialogs.LOAD:
                self._on_bridge_payload(code, "load")
                return
            if choice != dialogs.RUN:
                self.flash("Firefox blob not run")
                return
            if self._busy:
                self.input_bar.set_text(sanitize(code)[0])
                self.flash("A command is still running – Firefox blob loaded into the input instead")
                return
            self.run_command(code)  # PasteGuard stages multi-line / large blobs
            self.flash("▶ Running blob from Firefox")
        elif action == "save_file":
            try:
                path = self._save_blob(code)
            except OSError as exc:
                self.flash(f"✗ Could not save Firefox blob: {exc}", 8000)
                return
            self.input_bar.insert_text(os.path.basename(path))
            self._bring_to_front()
            self.flash(f"💾 Saved {len(code):,} chars from Firefox → {path}")

    def _save_blob(self, code: str) -> str:
        stem = f"blob_{datetime.now():%Y%m%d_%H%M%S}"
        path = os.path.join(self.cwd, stem + ".txt")
        n = 1
        while os.path.exists(path):
            path = os.path.join(self.cwd, f"{stem}_{n}.txt")
            n += 1
        with open(path, "x", encoding="utf-8", newline="") as f:
            f.write(code)
        return path

    def _bring_to_front(self) -> None:
        if self.isMinimized():
            self.showNormal()
        self.raise_()
        self.activateWindow()
        self.input_bar.focus()

    # -- misc events -------------------------------------------------------------
    def _on_cwd_changed(self, cwd: str) -> None:
        self.cwd = cwd
        self.input_bar.set_cwd(cwd)
        self.manager.set_cwd(cwd)
        self.shortcuts.set_cwd(cwd)
        self.setWindowTitle(f"BlobTerm — {cwd}")

    def _on_alt_screen(self, active: bool) -> None:
        if active:
            self.raw_view.reset_screen()
            self.stack.setCurrentWidget(self.raw_view)
            rows, cols = self.raw_view.grid_size()
            self.pty.resize(rows, cols)
            self.raw_view.setFocus()
        else:
            self.stack.setCurrentWidget(self.feed)
            self._sync_pty_size()
            self.input_bar.focus()

    def _on_raw_resized(self, rows: int, cols: int) -> None:
        if self.stack.currentWidget() is self.raw_view:
            self.pty.resize(rows, cols)

    def _sync_pty_size(self) -> None:
        """In feed mode, size the PTY to the width of a card body."""
        fm = QFontMetrics(mono_font())
        cw = max(1, fm.horizontalAdvance("M"))
        cols = max(40, (self.feed.width() - 60) // cw)
        rows = max(10, self.feed.height() // max(1, fm.lineSpacing()))
        self.pty.resize(rows, cols)

    def resizeEvent(self, event) -> None:  # noqa: N802
        super().resizeEvent(event)
        if self.stack.currentWidget() is self.feed:
            self._sync_pty_size()

    def clear_feed(self) -> None:
        self.feed.clear()

    _CLEAR_COMMANDS = {"clear", "reset", "tput clear", "tput reset", "cls"}

    def _on_output_clear(self) -> None:
        """Only an explicit ``clear`` wipes the feed – not any program's output."""
        cmd = self.manager.current_command
        if cmd is not None and cmd.strip() in self._CLEAR_COMMANDS:
            self.feed.clear()

    def show_pairing(self) -> None:
        status = (f"Bridge listening on 127.0.0.1:{self.bridge.port}" if self.bridge.running
                  else f"Bridge is OFF: {self.bridge.error}")
        dialogs.PairDialog(self.bridge.token, default_token_path(), status, self).exec()

    def flash(self, text: str, ms: int = 4000) -> None:
        self.status.setText(text)
        self._status_timer.start(ms)

    def shutdown(self) -> None:
        """Stop the shell and remove temp files (idempotent)."""
        app = QApplication.instance()
        if app is not None:
            app.removeEventFilter(self.shortcuts)
        self._ready_timer.stop()
        self.bridge.stop()
        self.pty.stop()
        self.paste_guard.cleanup_all()

    def closeEvent(self, event) -> None:  # noqa: N802
        self.shutdown()
        super().closeEvent(event)
