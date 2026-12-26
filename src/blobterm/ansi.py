"""ANSI escape-sequence handling (Qt-free).

* :func:`sequence_end` – find the end of an escape sequence in a byte buffer.
* :func:`strip_ansi` – remove all escape sequences / control junk.
* :class:`AnsiDecoder` – incremental decoder turning raw bytes into styled
  text operations, used by blob cards to render coloured output.
* :func:`ansi_to_html` – one-shot HTML conversion (export / tests).
"""

from __future__ import annotations

import codecs
import html
import re
from dataclasses import dataclass, replace
from typing import Optional, Union

ESC = 0x1B
BEL = 0x07

_ANSI_RE = re.compile(
    r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?"  # OSC
    r"|\x1b\[[0-?]*[ -/]*[@-~]"            # CSI
    r"|\x1b[()*+#%]."                       # charset designation
    r"|\x1b[@-_]"                           # other 2-byte escapes
)
_CTRL_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")

DEFAULT_PALETTE_16 = [
    "#1e1e2e", "#f87171", "#86efac", "#fcd34d", "#7aa2f7", "#c4a7e7", "#67e8f9", "#cdd6f4",
    "#5c6370", "#ff6b7d", "#b5e890", "#ffd88a", "#82c4ff", "#dc9cf0", "#7fdbe6", "#ffffff",
]
#: Live palette (user-configurable via colors.json "ansi"); changed in place.
PALETTE_16 = list(DEFAULT_PALETTE_16)


def color_256(n: int) -> str:
    if n < 16:
        return PALETTE_16[n]
    if n < 232:
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        return "#%02x%02x%02x" % (steps[n // 36], steps[(n // 6) % 6], steps[n % 6])
    v = 8 + (n - 232) * 10
    return "#%02x%02x%02x" % (v, v, v)


def sequence_end(buf: bytes, j: int) -> Optional[int]:
    """Index just past the escape sequence starting at ``buf[j]`` (an ESC),
    or ``None`` if the sequence is incomplete."""
    n = len(buf)
    if j + 1 >= n:
        return None
    kind = buf[j + 1]
    if kind == 0x5D:  # ']' OSC … BEL | ESC \
        k = j + 2
        while k < n:
            c = buf[k]
            if c == BEL:
                return k + 1
            if c == ESC:
                if k + 1 >= n:
                    return None
                return k + 2 if buf[k + 1] == 0x5C else k
            k += 1
        return None
    if kind == 0x5B:  # '[' CSI
        k = j + 2
        while k < n:
            if 0x40 <= buf[k] <= 0x7E:
                return k + 1
            k += 1
        return None
    if kind in b"()*+#%":
        return j + 3 if j + 2 < n else None
    return j + 2


def _to_text(data: Union[bytes, bytearray, str]) -> str:
    if isinstance(data, (bytes, bytearray)):
        return bytes(data).decode("utf-8", errors="replace")
    return data


def strip_ansi(data: Union[bytes, bytearray, str]) -> str:
    """Return *data* as text without escape sequences or stray control chars.

    Carriage returns are resolved like a terminal would for progress bars:
    for each line only the text after the last ``\\r`` is kept.
    """
    text = _ANSI_RE.sub("", _to_text(data)).replace("\r\n", "\n")
    lines = []
    for line in text.split("\n"):
        if "\r" in line:
            line = line.rstrip("\r").rsplit("\r", 1)[-1]
        if "\b" in line:
            chars: list[str] = []
            for ch in line:
                if ch == "\b":
                    if chars:
                        chars.pop()
                else:
                    chars.append(ch)
            line = "".join(chars)
        lines.append(line)
    return _CTRL_RE.sub("", "\n".join(lines))


@dataclass(frozen=True)
class Style:
    fg: Optional[str] = None
    bg: Optional[str] = None
    bold: bool = False
    dim: bool = False
    italic: bool = False
    underline: bool = False
    strike: bool = False
    inverse: bool = False

    def css(self) -> str:
        fg, bg = self.fg, self.bg
        if self.inverse:
            fg, bg = (bg or "#11131f"), (fg or "#e2e8f0")
        parts = []
        if fg:
            parts.append(f"color:{fg}")
        if bg:
            parts.append(f"background-color:{bg}")
        if self.bold:
            parts.append("font-weight:bold")
        if self.italic:
            parts.append("font-style:italic")
        deco = [d for d, on in (("underline", self.underline), ("line-through", self.strike)) if on]
        if deco:
            parts.append("text-decoration:" + " ".join(deco))
        if self.dim:
            parts.append("opacity:0.6")
        return ";".join(parts)


DEFAULT_STYLE = Style()


def apply_sgr(style: Style, params: list[int]) -> Style:
    """Return *style* updated by the SGR parameter list."""
    if not params:
        params = [0]
    i = 0
    s = style
    while i < len(params):
        p = params[i]
        if p == 0:
            s = DEFAULT_STYLE
        elif p == 1:
            s = replace(s, bold=True)
        elif p == 2:
            s = replace(s, dim=True)
        elif p == 3:
            s = replace(s, italic=True)
        elif p == 4:
            s = replace(s, underline=True)
        elif p == 7:
            s = replace(s, inverse=True)
        elif p == 9:
            s = replace(s, strike=True)
        elif p == 22:
            s = replace(s, bold=False, dim=False)
        elif p == 23:
            s = replace(s, italic=False)
        elif p == 24:
            s = replace(s, underline=False)
        elif p == 27:
            s = replace(s, inverse=False)
        elif p == 29:
            s = replace(s, strike=False)
        elif 30 <= p <= 37:
            s = replace(s, fg=PALETTE_16[p - 30])
        elif p == 39:
            s = replace(s, fg=None)
        elif 40 <= p <= 47:
            s = replace(s, bg=PALETTE_16[p - 40])
        elif p == 49:
            s = replace(s, bg=None)
        elif 90 <= p <= 97:
            s = replace(s, fg=PALETTE_16[p - 90 + 8])
        elif 100 <= p <= 107:
            s = replace(s, bg=PALETTE_16[p - 100 + 8])
        elif p in (38, 48) and i + 1 < len(params):
            color = None
            if params[i + 1] == 5 and i + 2 < len(params):
                color = color_256(max(0, min(255, params[i + 2])))
                i += 2
            elif params[i + 1] == 2 and i + 4 < len(params):
                r, g, b = (max(0, min(255, v)) for v in params[i + 2:i + 5])
                color = "#%02x%02x%02x" % (r, g, b)
                i += 4
            if color:
                s = replace(s, fg=color) if p == 38 else replace(s, bg=color)
        i += 1
    return s


class AnsiDecoder:
    """Incremental bytes → operations decoder.

    :meth:`feed` returns a list of operations:

    * ``("text", str, Style)`` – printable text (may contain ``\\n``)
    * ``("cr",)``              – carriage return (rewrite current line)
    * ``("bs",)``              – backspace
    * ``("erase_line",)``      – ``ESC [ K`` style erase
    """

    def __init__(self) -> None:
        self.style = DEFAULT_STYLE
        self._carry = b""
        self._utf8 = codecs.getincrementaldecoder("utf-8")("replace")

    def feed(self, data: bytes) -> list[tuple]:
        buf = self._carry + bytes(data)
        self._carry = b""
        ops: list[tuple] = []
        i, n = 0, len(buf)
        while i < n:
            j = buf.find(b"\x1b", i)
            if j == -1:
                self._emit_text(buf[i:], ops)
                break
            if j > i:
                self._emit_text(buf[i:j], ops)
            end = sequence_end(buf, j)
            if end is None:
                if n - j < 4096:
                    self._carry = buf[j:]
                    break
                end = j + 1
            seq = buf[j:end]
            if seq.startswith(b"\x1b[") and seq.endswith(b"m"):
                body = seq[2:-1].replace(b":", b";").decode("ascii", "replace")
                try:
                    params = [int(p) if p else 0 for p in body.split(";")] if body else []
                    self.style = apply_sgr(self.style, params)
                except ValueError:
                    pass
            elif seq.startswith(b"\x1b[") and seq[-1:] == b"K":
                ops.append(("erase_line",))
            i = end
        return _merge_ops(ops)

    def _emit_text(self, raw: bytes, ops: list[tuple]) -> None:
        text = self._utf8.decode(raw)
        if not text:
            return
        start = 0
        for k, ch in enumerate(text):
            if ch in "\r\b" or (ch < " " and ch not in "\n\t") or ch == "\x7f":
                if k > start:
                    ops.append(("text", text[start:k], self.style))
                if ch == "\r":
                    ops.append(("cr",))
                elif ch == "\b":
                    ops.append(("bs",))
                start = k + 1
        if start < len(text):
            ops.append(("text", text[start:], self.style))


def _merge_ops(ops: list[tuple]) -> list[tuple]:
    out: list[tuple] = []
    for op in ops:
        if out and op[0] == "text" and out[-1][0] == "text" and out[-1][2] == op[2]:
            out[-1] = ("text", out[-1][1] + op[1], op[2])
        else:
            out.append(op)
    return out


def ansi_to_html(data: Union[bytes, bytearray, str]) -> str:
    """Convert ANSI-coloured text to an HTML fragment wrapped in ``<pre>``."""
    raw = data.encode("utf-8") if isinstance(data, str) else bytes(data)
    lines: list[list[tuple[str, Style]]] = [[]]
    for op in AnsiDecoder().feed(raw):
        if op[0] == "text":
            parts = op[1].split("\n")
            for idx, part in enumerate(parts):
                if idx:
                    lines.append([])
                if part:
                    lines[-1].append((part, op[2]))
        elif op[0] in ("cr", "erase_line"):
            lines[-1] = []
        elif op[0] == "bs" and lines[-1]:
            t, st = lines[-1][-1]
            lines[-1][-1] = (t[:-1], st)
    out = []
    for line in lines:
        frag = []
        for text, st in line:
            esc = html.escape(text)
            css = st.css()
            frag.append(f'<span style="{css}">{esc}</span>' if css else esc)
        out.append("".join(frag))
    return "<pre>" + "\n".join(out) + "</pre>"
