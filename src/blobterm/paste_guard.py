"""Safely deliver large / multi-line command blobs to the shell.

Typing a 300-line script into a PTY is fragile: readline echoes every line,
the tty input buffer (~4 KiB) can truncate it, and each line would become a
separate prompt.  Instead, blobs that are multi-line or larger than
``SAFE_PTY_BYTES`` are written to a private temp script and a single short
command is sent:

* ``source <script>`` – default, so ``cd``/``export`` keep affecting the
  interactive shell exactly as if the text had been typed;
* ``bash <script>`` / ``zsh <script>`` – if the blob would otherwise kill
  or hijack the interactive shell (``exit``, ``logout``, ``exec``,
  ``set -e`` / ``set -o errexit``, ``kill $$``).

:func:`sanitize` removes control and bidirectional-override characters from
text that came from outside (clipboard, browser), which could otherwise act
as keystrokes for readline (``^D`` exits, ``^X^E`` runs an editor …) or make
the input box display something different from what runs ("Trojan Source").
"""

from __future__ import annotations

import os
import re
import shlex
import tempfile
from dataclasses import dataclass
from typing import Optional

SAFE_PTY_BYTES = 1024

# Commands at "command position" (line start or after ; & | ( { then do else ...).
_CMD_POS = r"(?:^|[;&|({]|\b(?:then|do|else|elif)\b)\s*"
_DANGEROUS_RE = re.compile(
    _CMD_POS + r"(?:"
    r"(?:exit|logout|exec)\b"
    r"|set\s+(?:-[a-zA-Z]*e[a-zA-Z]*\b|-o\s+errexit\b|.*\s-o\s+errexit\b)"
    r"|shopt\s+-s?o\s+errexit\b"
    r"|kill\b[^\n;&|]*\$\$"
    r")",
    re.MULTILINE,
)
_COMMENT_RE = re.compile(r"(?:^|(?<=\s))#.*$", re.MULTILINE)

# C0 controls except TAB/LF, DEL, C1 controls, bidi embeddings/overrides/isolates.
_UNSAFE_CHARS_RE = re.compile("[\x00-\x08\x0b-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069\u200e\u200f\u061c]")


def sanitize(text: str) -> tuple[str, int]:
    """Return ``(clean_text, removed_count)``; CR/CRLF become LF first."""
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    clean, n = _UNSAFE_CHARS_RE.subn("", text)
    return clean, n


def visible_controls(text: str) -> str:
    """Make control / bidi characters visible, e.g. for a confirmation dialog."""
    def show(m: re.Match) -> str:
        c = ord(m.group(0))
        if c < 0x20:
            return chr(0x2400 + c)  # ␀ ␁ … control pictures
        return f"⟦U+{c:04X}⟧"
    return _UNSAFE_CHARS_RE.sub(show, text)


def is_dangerous(text: str) -> bool:
    return bool(_DANGEROUS_RE.search(_COMMENT_RE.sub("", text)))


@dataclass
class PreparedCommand:
    pty_bytes: bytes
    temp_script_path: Optional[str] = None
    is_staged: bool = False
    runner: str = ""


class PasteGuard:
    def __init__(self, shell_path: str = "/bin/bash") -> None:
        self.shell_name = os.path.basename(shell_path or "/bin/bash")
        self._active: set[str] = set()
        self._dir: Optional[str] = None

    def staging_dir(self) -> str:
        """Directory holding staged scripts (bind it into a sandbox read-only)."""
        return self._workdir()

    def _workdir(self) -> str:
        if self._dir is None or not os.path.isdir(self._dir):
            self._dir = tempfile.mkdtemp(prefix="blobterm_exec_")
            os.chmod(self._dir, 0o700)
        return self._dir

    def needs_staging(self, text: str) -> bool:
        # Anything that isn't plain single-line text never goes through readline.
        return ("\n" in text or "\r" in text or len(text.encode("utf-8")) > SAFE_PTY_BYTES
                or bool(_UNSAFE_CHARS_RE.search(text)))

    def prepare(self, raw: str) -> PreparedCommand:
        cleaned = raw.replace("\r\n", "\n").replace("\r", "\n").strip("\n")
        if not cleaned.strip():
            return PreparedCommand(pty_bytes=b"\n")
        if not self.needs_staging(cleaned):
            return PreparedCommand(pty_bytes=cleaned.encode("utf-8") + b"\n")

        fd, path = tempfile.mkstemp(prefix="blob_", suffix=".sh", dir=self._workdir())
        with os.fdopen(fd, "wb") as f:
            f.write(cleaned.encode("utf-8") + b"\n")
        os.chmod(path, 0o600)
        self._active.add(path)
        if is_dangerous(cleaned):
            runner = "zsh" if "zsh" in self.shell_name else "bash"
        else:
            runner = "source"
        # Leading space keeps the helper line out of shell history.
        line = f" {runner} {shlex.quote(path)}\n"
        return PreparedCommand(pty_bytes=line.encode("utf-8"), temp_script_path=path,
                               is_staged=True, runner=runner)

    def cleanup_script(self, path: Optional[str]) -> None:
        if not path:
            return
        self._active.discard(path)
        try:
            os.remove(path)
        except FileNotFoundError:
            pass

    def cleanup_all(self) -> None:
        for p in list(self._active):
            self.cleanup_script(p)
        if self._dir is not None:
            try:
                os.rmdir(self._dir)
            except OSError:
                pass
            self._dir = None
