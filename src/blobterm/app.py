"""Application entry point (``blobterm`` console script)."""

from __future__ import annotations

import argparse
import os
import signal
import sys

from pathlib import Path

from blobterm import __version__


def app_icon():
    """BlobTerm icon from the packaged resources (works in PyInstaller too)."""
    from PySide6.QtGui import QIcon

    icon = QIcon()
    for png in sorted((Path(__file__).parent / "resources").glob("blobterm-*.png")):
        icon.addFile(str(png))
    return icon


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="blobterm", description="Blob-based terminal for AI-sized commands.")
    parser.add_argument("--shell", help="shell to run (bash or zsh; default: $SHELL)")
    parser.add_argument("--cwd", help="starting directory (default: current directory)")
    parser.add_argument("--clear-history", action="store_true",
                        help="delete the saved command history and exit")
    parser.add_argument("--mcp", action="store_true",
                        help="run the MCP server for AI agents on stdin/stdout (started by OpenCode)")
    parser.add_argument("--setup-opencode", action="store_true",
                        help="register BlobTerm's MCP server and a sandbox-only 'blobterm' agent in OpenCode")
    parser.add_argument("--version", action="version", version=f"BlobTerm {__version__}")
    args, qt_args = parser.parse_known_args(argv if argv is not None else sys.argv[1:])

    if args.mcp:
        from blobterm import mcp_server

        return mcp_server.main()
    if args.setup_opencode:
        from blobterm import mcp_server

        for line in mcp_server.setup_opencode():
            print(line)
        print("Restart OpenCode, then pick the 'blobterm' agent (Tab) – BlobTerm must be running.")
        return 0

    # Qt is imported only for the GUI, so ``--mcp`` starts fast and prints nothing extra.
    from PySide6.QtCore import QTimer
    from PySide6.QtWidgets import QApplication

    from blobterm.history import HistoryStore
    from blobterm.main_window import BlobTermWindow
    from blobterm.theme import apply_theme

    if args.clear_history:
        store = HistoryStore()
        store.clear()
        print(f"Cleared {store.path}")
        return 0

    app = QApplication([sys.argv[0], *qt_args])
    app.setApplicationName("BlobTerm")
    app.setApplicationVersion(__version__)
    app.setDesktopFileName("blobterm")
    color_problems = apply_theme(app)
    app.setWindowIcon(app_icon())

    # Quit cleanly (stopping the shell, removing temp files) on Ctrl+C / kill / hangup.
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, lambda *_: app.quit())
    tick = QTimer()
    tick.start(250)
    tick.timeout.connect(lambda: None)

    cwd = args.cwd or os.environ.get("BLOBTERM_CWD") or os.getcwd()
    window = BlobTermWindow(shell=args.shell, cwd=os.path.expanduser(cwd))
    window.show()
    if color_problems:
        QTimer.singleShot(1200, lambda: window.flash("🎨 colors.json: " + "; ".join(color_problems)[:300], 10000))
    return app.exec()


if __name__ == "__main__":
    sys.exit(main())
