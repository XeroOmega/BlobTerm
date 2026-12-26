"""Dark theme for BlobTerm: red input blobs, teal output blobs."""

from __future__ import annotations

from PySide6.QtGui import QFont, QFontDatabase
from PySide6.QtWidgets import QApplication

COLORS = {
    "bg": "#11131f",
    "panel": "#181b2b",
    "text": "#e2e8f0",
    "muted": "#7c849c",
    "input": "#e05263",
    "input_bg": "#2a1518",
    "output": "#2dd4bf",
    "output_bg": "#122629",
    "warn": "#e5c07b",
    "ok": "#98c379",
    "button": "#252a40",
    "button_hover": "#323957",
}

_PREFERRED_MONO = ["JetBrains Mono", "Fira Code", "Cascadia Code", "Hack", "DejaVu Sans Mono", "Monospace"]


def mono_font(size: int = 11) -> QFont:
    families = set(QFontDatabase.families())
    for fam in _PREFERRED_MONO:
        if fam in families:
            font = QFont(fam, size)
            break
    else:
        font = QFontDatabase.systemFont(QFontDatabase.SystemFont.FixedFont)
        font.setPointSize(size)
    font.setStyleHint(QFont.StyleHint.Monospace)
    return font


DARK_STYLESHEET = """
QMainWindow, QWidget#Central, QWidget#FeedContainer, QScrollArea#FeedScroll {{
    background-color: {bg};
    color: {text};
}}
QLabel {{ color: {text}; }}
QLabel#CardMeta, QLabel#Hint {{ color: {muted}; }}
QLabel#Title {{ color: {text}; font-weight: bold; }}
QLabel#Status {{ color: {output}; }}

QFrame#InputBlobCard {{
    background-color: {input_bg};
    border: 2px solid {input};
    border-radius: 8px;
}}
QFrame#OutputBlobCard {{
    background-color: {output_bg};
    border: 2px solid {output};
    border-radius: 8px;
}}
QTextEdit#CardBody {{
    background: transparent;
    color: {text};
    border: none;
    selection-background-color: #3d4466;
}}

QFrame#InputBar {{
    background-color: {panel};
    border: 2px solid {input};
    border-radius: 8px;
}}
QPlainTextEdit#InputEditor {{
    background: transparent;
    color: {text};
    border: none;
    selection-background-color: #3d4466;
}}
QLabel#CwdBadge {{
    background-color: {input_bg};
    color: {input};
    border-radius: 6px;
    padding: 2px 8px;
    font-weight: bold;
}}
QLabel#ModeBadge {{ color: {warn}; font-weight: bold; }}

QPushButton {{
    background-color: {button};
    color: {text};
    border: none;
    padding: 4px 10px;
    border-radius: 4px;
}}
QPushButton:hover {{ background-color: {button_hover}; }}
QPushButton:pressed {{ background-color: #1b1f30; }}
QPushButton#CardButton {{ background: transparent; padding: 2px 6px; }}
QPushButton#CardButton:hover {{ background-color: {button_hover}; }}
QPushButton#RunButton {{ background-color: {input}; color: #ffffff; font-weight: bold; }}
QPushButton#PasteButton {{ border: 1px solid {output}; color: {output}; }}
QPushButton#PasteButton:hover {{ background-color: {output_bg}; }}
QPushButton:disabled {{ color: {muted}; border-color: {button}; background-color: {panel}; }}

QFrame#Banner {{
    background-color: #3b1820;
    border: 1px solid {input};
    border-radius: 6px;
}}

QScrollBar:vertical {{ background: {bg}; width: 10px; margin: 0; }}
QScrollBar:horizontal {{ background: {bg}; height: 10px; margin: 0; }}
QScrollBar::handle {{ background: #3a4160; border-radius: 4px; min-height: 24px; min-width: 24px; }}
QScrollBar::add-line, QScrollBar::sub-line {{ width: 0; height: 0; }}
QScrollBar::add-page, QScrollBar::sub-page {{ background: none; }}

QToolTip {{ background-color: {panel}; color: {text}; border: 1px solid {muted}; }}
""".format(**COLORS)


def apply_theme(app: QApplication) -> None:
    app.setStyle("Fusion")
    app.setStyleSheet(DARK_STYLESHEET)
