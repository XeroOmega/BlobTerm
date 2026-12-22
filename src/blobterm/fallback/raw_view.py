"""Raw terminal view used while a full-screen program (vim, less, htop…)
has the alternate screen active.

Uses :mod:`pyte` (a VT100/xterm emulator) when available; otherwise falls
back to appending escape-stripped text.
"""

from __future__ import annotations

import html
from typing import Optional

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QKeyEvent
from PySide6.QtWidgets import QTextEdit, QWidget

from blobterm.ansi import PALETTE_16, strip_ansi
from blobterm.theme import COLORS, mono_font

try:  # pragma: no cover - import guard
    import pyte
except ImportError:  # pragma: no cover
    pyte = None

# pyte stores DEC private mode ``?n`` as ``n << 5`` and has no constant for
# cursor-key application mode (DECCKM, ``ESC [ ? 1 h``), so define it here.
DECCKM = 1 << 5

_PYTE_COLORS = {
    "black": PALETTE_16[0], "red": PALETTE_16[1], "green": PALETTE_16[2], "brown": PALETTE_16[3],
    "yellow": PALETTE_16[3], "blue": PALETTE_16[4], "magenta": PALETTE_16[5], "cyan": PALETTE_16[6],
    "white": PALETTE_16[7], "brightblack": PALETTE_16[8], "brightred": PALETTE_16[9],
    "brightgreen": PALETTE_16[10], "brightbrown": PALETTE_16[11], "brightyellow": PALETTE_16[11],
    "brightblue": PALETTE_16[12], "brightmagenta": PALETTE_16[13], "brightcyan": PALETTE_16[14],
    "brightwhite": PALETTE_16[15],
}

_KEYMAP = {
    Qt.Key.Key_Return: b"\r", Qt.Key.Key_Enter: b"\r", Qt.Key.Key_Backspace: b"\x7f",
    Qt.Key.Key_Tab: b"\t", Qt.Key.Key_Backtab: b"\x1b[Z", Qt.Key.Key_Escape: b"\x1b",
    Qt.Key.Key_Insert: b"\x1b[2~",
    Qt.Key.Key_Delete: b"\x1b[3~", Qt.Key.Key_PageUp: b"\x1b[5~", Qt.Key.Key_PageDown: b"\x1b[6~",
    Qt.Key.Key_F1: b"\x1bOP", Qt.Key.Key_F2: b"\x1bOQ", Qt.Key.Key_F3: b"\x1bOR", Qt.Key.Key_F4: b"\x1bOS",
    Qt.Key.Key_F5: b"\x1b[15~", Qt.Key.Key_F6: b"\x1b[17~", Qt.Key.Key_F7: b"\x1b[18~",
    Qt.Key.Key_F8: b"\x1b[19~", Qt.Key.Key_F9: b"\x1b[20~", Qt.Key.Key_F10: b"\x1b[21~",
    Qt.Key.Key_F11: b"\x1b[23~", Qt.Key.Key_F12: b"\x1b[24~",
}
# Cursor keys: final byte of ``ESC [ x`` (normal) / ``ESC O x`` (application mode).
_CURSOR_KEYS = {
    Qt.Key.Key_Up: b"A", Qt.Key.Key_Down: b"B", Qt.Key.Key_Right: b"C", Qt.Key.Key_Left: b"D",
    Qt.Key.Key_Home: b"H", Qt.Key.Key_End: b"F",
}


def _color(value: str, default: str) -> str:
    if not value or value == "default":
        return default
    if value in _PYTE_COLORS:
        return _PYTE_COLORS[value]
    if len(value) == 6:
        try:
            int(value, 16)
            return "#" + value
        except ValueError:
            pass
    return default


class RawView(QTextEdit):
    """Keyboard-interactive terminal surface for full-screen programs."""

    key_bytes = Signal(bytes)
    size_changed = Signal(int, int)  # rows, cols

    def __init__(self, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.setObjectName("RawView")
        self.setReadOnly(True)
        self.setUndoRedoEnabled(False)
        self.setFont(mono_font())
        self.setLineWrapMode(QTextEdit.LineWrapMode.NoWrap)
        self.setVerticalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self.setFocusPolicy(Qt.FocusPolicy.StrongFocus)
        self.setStyleSheet(
            f"QTextEdit#RawView {{ background-color:{COLORS['bg']}; color:{COLORS['text']};"
            f" border:2px solid {COLORS['warn']}; border-radius:6px; padding:4px; }}"
        )
        self.rows, self.cols = 24, 80
        self._screen = pyte.Screen(self.cols, self.rows) if pyte else None
        self._stream = pyte.ByteStream(self._screen) if pyte else None
        self._dirty = False
        self._timer = QTimer(self)
        self._timer.setInterval(16)
        self._timer.timeout.connect(self._render)
        self._timer.start()

    @property
    def emulated(self) -> bool:
        return self._screen is not None

    # -- data ---------------------------------------------------------------
    def reset_screen(self) -> None:
        if self._screen is not None:
            self._screen.reset()
        self.clear()
        self._dirty = True

    def feed_bytes(self, data: bytes) -> None:
        if self._stream is not None:
            self._stream.feed(bytes(data))
            self._dirty = True
            return
        text = strip_ansi(data)
        if text:
            cur = self.textCursor()
            cur.movePosition(cur.MoveOperation.End)
            cur.insertText(text)
            self.setTextCursor(cur)
            self.ensureCursorVisible()

    def screen_text(self) -> str:
        if self._screen is None:
            return self.toPlainText()
        return "\n".join(line.rstrip() for line in self._screen.display)

    def _render(self) -> None:
        if not self._dirty or self._screen is None or not self.isVisible():
            return
        self._dirty = False
        scr = self._screen
        cx, cy = scr.cursor.x, scr.cursor.y
        show_cursor = not scr.cursor.hidden
        fg_def, bg_def = COLORS["text"], COLORS["bg"]
        lines = []
        for y in range(scr.lines):
            row = scr.buffer[y]
            parts = []
            run_style, run_text = None, []
            for x in range(scr.columns):
                ch = row[x]
                fg, bg = _color(ch.fg, fg_def), _color(ch.bg, bg_def)
                if ch.reverse:
                    fg, bg = bg, fg
                if show_cursor and x == cx and y == cy:
                    fg, bg = bg_def, COLORS["output"]
                style = (fg, bg, ch.bold, ch.italics, ch.underscore)
                if style != run_style:
                    if run_text:
                        parts.append(self._span(run_style, "".join(run_text)))
                    run_style, run_text = style, []
                run_text.append(ch.data or " ")
            if run_text:
                parts.append(self._span(run_style, "".join(run_text)))
            lines.append("".join(parts))
        self.setHtml(
            f'<pre style="margin:0; white-space:pre; color:{fg_def};">' + "\n".join(lines) + "</pre>"
        )

    @staticmethod
    def _span(style, text: str) -> str:
        fg, bg, bold, italic, underline = style
        css = f"color:{fg};"
        if bg != COLORS["bg"]:
            css += f"background-color:{bg};"
        if bold:
            css += "font-weight:bold;"
        if italic:
            css += "font-style:italic;"
        if underline:
            css += "text-decoration:underline;"
        return f'<span style="{css}">{html.escape(text)}</span>'

    # -- geometry -------------------------------------------------------------
    def grid_size(self) -> tuple[int, int]:
        fm = self.fontMetrics()
        cw = max(1, fm.horizontalAdvance("M"))
        ch = max(1, fm.lineSpacing())
        vp = self.viewport().size()
        return max(2, (vp.height() - 12) // ch), max(10, (vp.width() - 12) // cw)

    def resizeEvent(self, event) -> None:  # noqa: N802
        super().resizeEvent(event)
        rows, cols = self.grid_size()
        if (rows, cols) != (self.rows, self.cols):
            self.rows, self.cols = rows, cols
            if self._screen is not None:
                self._screen.resize(rows, cols)
                self._dirty = True
            self.size_changed.emit(rows, cols)

    # -- keyboard -------------------------------------------------------------
    def focusNextPrevChild(self, _next: bool) -> bool:  # noqa: N802 - keep Tab
        return False

    def keyPressEvent(self, event: QKeyEvent) -> None:  # noqa: N802
        data = self.encode_key(event)
        if data:
            self.key_bytes.emit(data)

    @property
    def application_cursor_keys(self) -> bool:
        return self._screen is not None and DECCKM in self._screen.mode

    def encode_key(self, event: QKeyEvent) -> bytes:
        key, mods = event.key(), event.modifiers()
        ctrl = bool(mods & Qt.KeyboardModifier.ControlModifier)
        alt = bool(mods & Qt.KeyboardModifier.AltModifier)
        shift = bool(mods & Qt.KeyboardModifier.ShiftModifier)
        out = b""
        if key in _CURSOR_KEYS:
            final = _CURSOR_KEYS[key]
            xterm_mod = 1 + shift + 2 * alt + 4 * ctrl
            if xterm_mod > 1:  # e.g. Ctrl+Left -> ESC [ 1 ; 5 D
                return b"\x1b[1;%d" % xterm_mod + final
            return (b"\x1bO" if self.application_cursor_keys else b"\x1b[") + final
        elif ctrl and Qt.Key.Key_A <= key <= Qt.Key.Key_Z:
            out = bytes([key - Qt.Key.Key_A + 1])
        elif ctrl and key == Qt.Key.Key_Space:
            out = b"\x00"
        elif ctrl and key in (Qt.Key.Key_BracketLeft, Qt.Key.Key_Backslash, Qt.Key.Key_BracketRight):
            out = {Qt.Key.Key_BracketLeft: b"\x1b", Qt.Key.Key_Backslash: b"\x1c",
                   Qt.Key.Key_BracketRight: b"\x1d"}[key]
        elif key in _KEYMAP:
            out = _KEYMAP[key]
        elif event.text():
            out = event.text().encode("utf-8")
        if out and alt and not out.startswith(b"\x1b"):
            out = b"\x1b" + out
        return out
