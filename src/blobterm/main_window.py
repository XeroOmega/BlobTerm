"""Main BlobTerm window."""

from __future__ import annotations

import html
import os
from datetime import datetime
from typing import Optional

from PySide6.QtCore import Qt, QTimer
from PySide6.QtGui import QFontMetrics
from PySide6.QtWidgets import (
    QApplication,
    QButtonGroup,
    QCheckBox,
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
from blobterm.ai_session import AIController, AISession
from blobterm.blob_manager import BlobManager
from blobterm.fallback.raw_view import RawView
from blobterm.history import HistoryStore, default_ai_path
from blobterm.ipc_server import BlobTermBridge, default_token_path
from blobterm.osc_parser import OscParser
from blobterm.paste_guard import PasteGuard, sanitize
from blobterm.pty_engine import PtyEngine
from blobterm.sandbox import isolated_network_available, validate_workdir
from blobterm.shortcuts import ShortcutHandler
from blobterm.theme import COLORS, mono_font
from blobterm.widgets.input_bar import InputBar
from blobterm.widgets.terminal_feed import TerminalFeed


class BlobTermWindow(QMainWindow):
    def __init__(self, shell: Optional[str] = None, cwd: Optional[str] = None,
                 autostart: bool = True, history: Optional[HistoryStore] = None,
                 ai_history: Optional[HistoryStore] = None) -> None:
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
        #: Hook asked when an AI wants a work dir: ``(OpenRequest, done)`` (replaced in tests).
        self.approve_ai_workdir = self._ask_ai_workdir
        #: Asked before sharing the host network (no pasta); replaced in tests.
        self.confirm_host_network = self._confirm_host_network
        self.ai_mode: Optional[AISession] = None  # None = you are driving
        self._ai_buttons: dict[str, QPushButton] = {}

        self.pty = PtyEngine(shell=shell, cwd=self.cwd, parent=self)
        self.paste_guard = PasteGuard(shell or os.environ.get("SHELL", "/bin/bash"))
        self.parser = OscParser(parent=self)
        self._build_ui()
        self._wire()

        self.history = history if history is not None else HistoryStore()
        self.input_bar.set_history(self.history.commands())
        self.ai_history = ai_history if ai_history is not None else HistoryStore(default_ai_path())
        self.ai = AIController(lambda req, done: self.approve_ai_workdir(req, done), self.ai_history, self)
        self.ai.session_opened.connect(self._on_ai_opened)
        self.ai.session_activity.connect(self._on_ai_activity)
        self.ai.session_closed.connect(self._on_ai_closed)
        self.ai.session_warning.connect(self._on_ai_warning)

        self.bridge = BlobTermBridge(parent=self)
        self.bridge.payload_received.connect(self._on_bridge_payload)
        self.bridge.ai_request.connect(self.ai.handle)  # queued: emitted on the HTTP thread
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
        self.legend = legend = QLabel()
        legend.setTextFormat(Qt.TextFormat.RichText)  # fixed text, no user data
        self._update_legend()
        self.status = dialogs.plain_label("")
        self.status.setObjectName("Status")
        self.paste_btn = QPushButton("📄 Paste to File  (Ctrl+B)")
        self.clear_btn = QPushButton("🧹 Clear  (Ctrl+L)")
        self.restart_top_btn = QPushButton("↻ Restart")
        self.colors_btn = QPushButton("🎨 Colors")
        self.colors_btn.setToolTip("Choose the colors of blobs, output and the window")
        self.pair_btn = QPushButton("🦊 Pair Firefox")
        self.pair_btn.setToolTip("Show the pairing code for the Send to BlobTerm extension")
        for b in (self.paste_btn, self.clear_btn, self.restart_top_btn, self.pair_btn, self.colors_btn):
            b.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        top.addWidget(title)
        top.addWidget(legend)
        top.addSpacing(16)
        top.addWidget(self.status, 1)
        top.addWidget(self.colors_btn)
        top.addWidget(self.pair_btn)
        top.addWidget(self.paste_btn)
        top.addWidget(self.clear_btn)
        top.addWidget(self.restart_top_btn)
        root.addLayout(top)

        # Mode bar: you, or one of the connected AIs. Switches automatically.
        self.mode_bar = QFrame()
        self.mode_bar.setObjectName("ModeBar")
        self._mode_lay = QHBoxLayout(self.mode_bar)
        self._mode_lay.setContentsMargins(0, 0, 0, 0)
        self.mode_group = QButtonGroup(self)
        self.mode_group.setExclusive(True)
        self.user_mode_btn = QPushButton("👤 You")
        self.user_mode_btn.setObjectName("ModeButton")
        self.user_mode_btn.setCheckable(True)
        self.user_mode_btn.setChecked(True)
        self.user_mode_btn.setToolTip("Your terminal (switches back automatically when you type)")
        self.user_mode_btn.clicked.connect(self.show_user)
        self.mode_group.addButton(self.user_mode_btn)
        self._mode_lay.addWidget(self.user_mode_btn)
        self.ai_hint = dialogs.plain_label("No AI connected – see README “AI agents (OpenCode)”")
        self.ai_hint.setObjectName("Hint")
        self._mode_lay.addWidget(self.ai_hint)
        self._mode_lay.addStretch()
        self.ai_history_btn = QPushButton("📜 AI history")
        self.ai_history_btn.setToolTip("Every command an AI ran: when, which AI, which work dir")
        self.ai_history_btn.clicked.connect(self.show_ai_history)
        self._mode_lay.addWidget(self.ai_history_btn)
        root.addWidget(self.mode_bar)

        self.ai_header = QFrame()
        self.ai_header.setObjectName("AIHeader")
        h_lay = QHBoxLayout(self.ai_header)
        h_lay.setContentsMargins(10, 4, 10, 4)
        self.ai_badge = dialogs.plain_label("")
        self.ai_badge.setObjectName("AIBadge")
        self.ai_where = dialogs.plain_label("")
        self.ai_where.setObjectName("Hint")
        self.ai_net = QCheckBox("🌐 Network")
        self.ai_net.setToolTip("Allow this AI's commands to use the network (restarts its sandboxed shell)")
        self.ai_net.clicked.connect(self._toggle_ai_network)
        self.ai_stop_btn = QPushButton("⏹ Interrupt")
        self.ai_stop_btn.setToolTip("Send Ctrl+C to the AI's running command")
        self.ai_stop_btn.clicked.connect(self.interrupt_ai)
        self.ai_end_btn = QPushButton("✕ End session")
        self.ai_end_btn.setToolTip("Stop this AI's sandboxed shell; it can't run commands until it reconnects")
        self.ai_end_btn.clicked.connect(lambda: self.ai_mode and self.ai_mode.close())
        h_lay.addWidget(self.ai_badge)
        h_lay.addWidget(self.ai_where, 1)
        for w in (self.ai_net, self.ai_stop_btn, self.ai_end_btn):
            w.setFocusPolicy(Qt.FocusPolicy.NoFocus)
            h_lay.addWidget(w)
        for b in (self.user_mode_btn, self.ai_history_btn):
            b.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        self.ai_header.hide()
        root.addWidget(self.ai_header)

        self.stack = QStackedWidget()
        self.feed = TerminalFeed()
        self.raw_view = RawView()
        self.stack.addWidget(self.feed)
        self.stack.addWidget(self.raw_view)
        self.mode_stack = QStackedWidget()  # your stack, then one feed per AI session
        self.mode_stack.addWidget(self.stack)
        root.addWidget(self.mode_stack, 1)

        self.input_bar = InputBar()
        self.input_bar.set_cwd(self.cwd)
        root.addWidget(self.input_bar)
        self.setCentralWidget(central)

        self.manager = BlobManager(self.feed, parent=self)
        self.manager.set_cwd(self.cwd)
        self.shortcuts = ShortcutHandler(self.pty, self.input_bar, window=self, parent=self)
        self.shortcuts.set_cwd(self.cwd)
        self.shortcuts.is_busy = lambda: self._busy
        # Ctrl+C while an AI's view is shown stops the AI's command, not your hidden one.
        self.shortcuts.interrupt_override = lambda: self.interrupt_ai() if self.ai_mode is not None else False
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
        self.input_bar.edited.connect(self._on_user_typed)
        self.manager.rerun_requested.connect(self.run_command)
        self.manager.load_requested.connect(self.input_bar.set_text)
        self.paste_btn.clicked.connect(self.shortcuts.paste_blob_to_file)
        self.clear_btn.clicked.connect(self.clear_feed)
        self.pair_btn.clicked.connect(self.show_pairing)
        self.colors_btn.clicked.connect(self.show_colors)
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
        self.show_user()  # the input box always drives *your* shell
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
        (self.ai_mode.feed if self.ai_mode is not None else self.feed).clear()

    _CLEAR_COMMANDS = {"clear", "reset", "tput clear", "tput reset", "cls"}

    def _on_output_clear(self) -> None:
        """Only an explicit ``clear`` wipes the feed – not any program's output."""
        cmd = self.manager.current_command
        if cmd is not None and cmd.strip() in self._CLEAR_COMMANDS:
            self.feed.clear()

    def _update_legend(self) -> None:
        self.legend.setText(f"<span style='color:{COLORS['input']}'>■ you</span>&nbsp;&nbsp;"
                            f"<span style='color:{COLORS['ai']}'>■ AI</span>&nbsp;&nbsp;"
                            f"<span style='color:{COLORS['output']}'>■ output</span>")

    def show_colors(self) -> None:
        dlg = dialogs.ColorsDialog(self)
        dlg.applied.connect(self.refresh_colors)
        dlg.exec()

    def refresh_colors(self) -> None:
        """Re-apply COLORS everywhere (after the Colors dialog changed them)."""
        from blobterm.theme import stylesheet

        app = QApplication.instance()
        if app is not None:
            app.setStyleSheet(stylesheet())
        self._update_legend()
        self.raw_view.restyle()
        feeds = [self.feed] + [s.feed for s in self.ai.sessions.values()]
        for feed in feeds:
            for card in feed.cards():
                if hasattr(card, "restyle"):
                    card.restyle()

    def show_pairing(self) -> None:
        status = (f"Bridge listening on 127.0.0.1:{self.bridge.port}" if self.bridge.running
                  else f"Bridge is OFF: {self.bridge.error}")
        dialogs.PairDialog(self.bridge.token, default_token_path(), status, self).exec()

    # -- AI sessions / modes --------------------------------------------------------
    def _ask_ai_workdir(self, request, done) -> None:
        dlg = dialogs.WorkdirApprovalDialog(request.label, request.client, request.workdir,
                                            validate_workdir, self)
        dlg.on_done = done
        dlg.setAttribute(Qt.WidgetAttribute.WA_DeleteOnClose)
        dlg.show()
        dlg.raise_()
        dlg.activateWindow()

    def _on_ai_opened(self, session: AISession) -> None:
        btn = QPushButton(f"🤖 {session.label}")
        btn.setObjectName("AIModeButton")
        btn.setCheckable(True)
        btn.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        btn.setToolTip(html.escape(f"{session.label} – sandboxed in {session.workdir}"))
        btn.clicked.connect(lambda _=False, s=session: self.show_ai(s))
        self.mode_group.addButton(btn)
        self._mode_lay.insertWidget(self._mode_lay.indexOf(self.ai_hint), btn)
        self._ai_buttons[session.sid] = btn
        self.ai_hint.hide()
        self.mode_stack.addWidget(session.feed)
        session.changed.connect(self._update_ai_header)
        self.flash(f"🤖 {session.label} connected (sandbox: {session.workdir})", 6000)

    def _on_ai_closed(self, session: AISession) -> None:
        if self.ai_mode is session:
            self.show_user()
        btn = self._ai_buttons.pop(session.sid, None)
        if btn is not None:
            self.mode_group.removeButton(btn)
            btn.deleteLater()
        self.mode_stack.removeWidget(session.feed)
        session.feed.deleteLater()
        self.ai_hint.setVisible(not self._ai_buttons)
        self.flash(f"🤖 {session.label}: session ended")

    def _on_ai_activity(self, session: AISession) -> None:
        """Auto-switch to the AI – unless that would get in the way of what you're doing."""
        you_busy = self.ai_mode is None and (
            self.stack.currentWidget() is self.raw_view   # vim, ssh, less …
            or self._busy                                 # your command may be waiting for input
            or bool(self.input_bar.text().strip()))       # you're typing
        if you_busy:
            btn = self._ai_buttons.get(session.sid)
            if btn is not None and not btn.text().startswith("● "):
                btn.setText("● " + btn.text())  # "new activity" badge, cleared when you open it
            return
        self.show_ai(session)

    def show_ai(self, session: AISession) -> None:
        """Switch to an AI's view (automatic whenever that AI runs a command)."""
        if session.sid not in self._ai_buttons:
            return
        if self.ai_mode is session:
            self._update_ai_header(session)
            return
        self.ai_mode = session
        self.mode_stack.setCurrentWidget(session.feed)
        btn = self._ai_buttons[session.sid]
        btn.setChecked(True)
        if btn.text().startswith("● "):
            btn.setText(btn.text()[2:])
        # The input box keeps *your* history: an AI's commands never get one Enter away
        # from running unsandboxed in your shell. AI commands are under 📜 AI history.
        self._update_ai_header(session)
        self.ai_header.show()

    def show_user(self) -> None:
        """Back to your own terminal (automatic as soon as you type)."""
        if self.ai_mode is None:
            return
        self.ai_mode = None
        self.mode_stack.setCurrentWidget(self.stack)
        self.user_mode_btn.setChecked(True)
        self.ai_header.hide()

    def _on_user_typed(self) -> None:
        if self.ai_mode is not None:
            self.show_user()

    def _update_ai_header(self, session: AISession) -> None:
        if session is not self.ai_mode:
            return
        if session.failed:
            state = "✗ stopped"
        else:
            state = ("● running" if session.busy else "ready") if session.ready else "starting…"
        self.ai_badge.setText(f"🤖 {session.label}  ·  {state}")
        self.ai_where.setText(f"🔒 sandbox: {session.workdir}   📁 {session.cwd}"
                              + (f"   ⚠ {session.last_error}" if session.last_error else ""))
        self.ai_net.setChecked(session.network)
        self.ai_stop_btn.setEnabled(session.busy)

    def interrupt_ai(self) -> bool:
        if self.ai_mode is None:
            return False
        self.ai_mode.interrupt()
        return True

    def _on_ai_warning(self, session: AISession, message: str) -> None:
        self.banner_label.setText(message)
        self.banner.show()

    def _toggle_ai_network(self, on: bool) -> None:
        session = self.ai_mode
        if session is None:
            return
        allow_host = False
        if on and not isolated_network_available():
            allow_host = self.confirm_host_network(session)
            if not allow_host:
                self.ai_net.setChecked(False)
                return
        session.set_network(on, allow_host_network=allow_host)
        self.flash(f"🌐 Network {'ON' if on else 'OFF'} for {session.label}")

    def _confirm_host_network(self, session: AISession) -> bool:
        from PySide6.QtWidgets import QMessageBox

        box = QMessageBox(self)
        box.setIcon(QMessageBox.Icon.Warning)
        box.setWindowTitle("Network without isolation")
        box.setTextFormat(Qt.TextFormat.PlainText)
        box.setText(
            "pasta (package 'passt') isn't installed, so BlobTerm can only give the AI your computer's "
            "own network.\n\nThen the AI can also reach services that listen only on this machine "
            "(other AI servers, databases, the OpenCode server) and your X display.\n\n"
            "Install it with:  sudo apt install passt   – then the AI gets internet only.\n\n"
            f"Share your network with {session.label} anyway?")
        yes = box.addButton("Share anyway", QMessageBox.ButtonRole.AcceptRole)
        box.addButton("Cancel", QMessageBox.ButtonRole.RejectRole)
        box.exec()
        return box.clickedButton() is yes

    def show_ai_history(self) -> None:
        dialogs.AIHistoryDialog(self.ai_history.load(), self).exec()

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
        self.ai.close_all()
        self.pty.stop()
        self.paste_guard.cleanup_all()

    def closeEvent(self, event) -> None:  # noqa: N802
        self.shutdown()
        super().closeEvent(event)
