"""Safely deliver large / multi-line command blobs to the shell.

Typing a 300-line script into a PTY is fragile: readline echoes every line,
the tty input buffer (~4 KiB) can truncate it, and each line would become a
separate prompt.  Instead, blobs that are multi-line or larger than
``SAFE_PTY_BYTES`` are written to a private temp script and a single short
command is sent:

* ``source <script>`` – default, so ``cd``/``export`` keep affecting the
  interactive shell exactly as if the text had been typed;
* ``bash <script>`` / ``zsh <script>`` – if the blob calls ``exit`` or
  ``set -e``, which would otherwise kill the interactive shell.
"""

from __future__ import annotations

import os
import re
import shlex
import tempfile
from dataclasses import dataclass
from typing import Optional

SAFE_PTY_BYTES = 1024
_DANGEROUS_RE = re.compile(r"(^|[\s;&|(])(exit|set\s+-[a-zA-Z]*e[a-zA-Z]*)\b", re.MULTILINE)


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

    def _workdir(self) -> str:
        if self._dir is None or not os.path.isdir(self._dir):
            self._dir = tempfile.mkdtemp(prefix="blobterm_exec_")
            os.chmod(self._dir, 0o700)
        return self._dir

    def needs_staging(self, text: str) -> bool:
        return "\n" in text or "\r" in text or len(text.encode("utf-8")) > SAFE_PTY_BYTES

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
        if _DANGEROUS_RE.search(cleaned):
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
