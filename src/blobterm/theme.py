"""Dark theme for BlobTerm ("Midnight violet/amber"): amber = you, cyan = output, violet = AI."""

from __future__ import annotations

import json
import os
import re
from typing import Optional

from PySide6.QtGui import QFont, QFontDatabase
from PySide6.QtWidgets import QApplication

from blobterm.ansi import DEFAULT_PALETTE_16, PALETTE_16

DEFAULT_COLORS = {
    # "Midnight violet/amber": you = amber, output = soft cyan, AI = violet.
    "bg": "#0e0f1f",
    "panel": "#171933",
    "text": "#e6e6f5",
    "muted": "#8a90b4",
    "input": "#f5a524",       # your commands
    "input_bg": "#2a2010",
    "output": "#67e8f9",      # command output
    "output_bg": "#0d2430",
    "ai": "#a78bfa",          # AI commands
    "ai_bg": "#1d1736",
    "warn": "#fde68a",
    "error": "#fb7185",
    "ok": "#86efac",
    "button": "#23264a",
    "button_hover": "#30345f",
    "selection": "#3b3f75",
}

#: Live colors. Updated *in place* (other modules hold references to it).
COLORS = dict(DEFAULT_COLORS)

#: Shown in the Colors dialog, in this order.
COLOR_LABELS = {
    "input": "Your commands (border / title)",
    "input_bg": "Your commands (background)",
    "output": "Output (border / title)",
    "output_bg": "Output (background)",
    "ai": "AI commands (border / title)",
    "ai_bg": "AI commands (background)",
    "text": "Text",
    "muted": "Dim text (paths, times, hints)",
    "bg": "Window background",
    "panel": "Input box / panels",
    "button": "Buttons",
    "button_hover": "Buttons (hover)",
    "selection": "Selection",
    "ok": "Success badge (✓ 0)",
    "error": "Failure badge (✗) / warnings",
    "warn": "Running / notices",
}
ANSI_NAMES = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
              "bright black", "bright red", "bright green", "bright yellow",
              "bright blue", "bright magenta", "bright cyan", "bright white"]

_HEX = re.compile(r"^#[0-9a-fA-F]{6}$")


def colors_path() -> str:
    explicit = os.environ.get("BLOBTERM_COLORS")
    if explicit:
        return os.path.expanduser(explicit)
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.join(os.path.expanduser("~"), ".config")
    return os.path.join(config, "blobterm", "colors.json")


def parse_colors(data) -> tuple[dict[str, str], list[str], list[str]]:
    """Validate a colors.json object -> (ui overrides, 16 ANSI colors, problems)."""
    ui: dict[str, str] = {}
    ansi = list(DEFAULT_PALETTE_16)
    problems: list[str] = []
    if not isinstance(data, dict):
        return ui, ansi, ["colors.json must contain a JSON object"]
    for key, value in data.items():
        if key == "ansi":
            if not isinstance(value, list) or len(value) > 16:
                problems.append("'ansi' must be a list of up to 16 colors")
                continue
            for i, v in enumerate(value):
                if isinstance(v, str) and _HEX.match(v):
                    ansi[i] = v.lower()
                elif v is not None:
                    problems.append(f"ansi[{i}]: {v!r} is not a #rrggbb color")
        elif key.startswith("_") or key == "$comment":
            continue
        elif key not in DEFAULT_COLORS:
            problems.append(f"unknown color {key!r}")
        elif isinstance(value, str) and _HEX.match(value):
            ui[key] = value.lower()
        else:
            problems.append(f"{key}: {value!r} is not a #rrggbb color")
    return ui, ansi, problems


def load_user_colors(path: Optional[str] = None) -> list[str]:
    """Reset to the defaults, then apply ``colors.json``. Returns problems found."""
    path = path or colors_path()
    COLORS.clear()
    COLORS.update(DEFAULT_COLORS)
    PALETTE_16[:] = DEFAULT_PALETTE_16
    try:
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
    except FileNotFoundError:
        return []
    except (OSError, ValueError) as exc:
        return [f"{path}: {exc}"]
    ui, ansi, problems = parse_colors(data)
    COLORS.update(ui)
    PALETTE_16[:] = ansi
    return problems


def save_user_colors(ui: dict[str, str], ansi: list[str], path: Optional[str] = None) -> str:
    """Write only the colors that differ from the defaults (empty file = defaults)."""
    path = path or colors_path()
    data: dict = {k: v for k, v in ui.items() if DEFAULT_COLORS.get(k) != v.lower()}
    if [c.lower() for c in ansi] != DEFAULT_PALETTE_16:
        data["ansi"] = [c.lower() for c in ansi]
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(data, f, indent=2)
        f.write("\n")
    os.replace(tmp, path)
    return path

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


_STYLESHEET = """
QMainWindow, QWidget#Central, QWidget#FeedContainer, QScrollArea#FeedScroll {{
    background-color: {bg};
    color: {text};
}}
QDialog {{ background-color: {bg}; color: {text}; }}
QGroupBox {{ color: {text}; border: 1px solid {button}; border-radius: 6px; margin-top: 14px; padding-top: 6px; }}
QGroupBox::title {{ subcontrol-origin: margin; left: 10px; padding: 0 4px; color: {output}; font-weight: bold; }}
QCheckBox {{ color: {text}; }}
QLineEdit {{ background-color: {panel}; color: {text}; border: 1px solid {button}; border-radius: 4px; padding: 3px; }}
QTreeWidget {{ background-color: {panel}; color: {text}; alternate-background-color: {bg}; }}
QHeaderView::section {{ background-color: {button}; color: {text}; border: none; padding: 4px; }}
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
QFrame#AIBlobCard {{
    background-color: {ai_bg};
    border: 2px solid {ai};
    border-radius: 8px;
}}
QFrame#AIOutputBlobCard {{
    background-color: {output_bg};
    border: 2px solid {ai};
    border-left: 6px solid {ai};
    border-radius: 8px;
}}
QFrame#ModeBar {{ background: transparent; }}
QPushButton#ModeButton {{
    background-color: {panel}; color: {muted}; border: 1px solid {button};
    border-radius: 14px; padding: 4px 12px;
}}
QPushButton#ModeButton:checked {{ color: {input}; border: 2px solid {input}; background-color: {input_bg}; }}
QPushButton#AIModeButton {{
    background-color: {panel}; color: {muted}; border: 1px solid {button};
    border-radius: 14px; padding: 4px 12px;
}}
QPushButton#AIModeButton:checked {{ color: {ai}; border: 2px solid {ai}; background-color: {ai_bg}; }}
QFrame#AIHeader {{ background-color: {ai_bg}; border: 1px solid {ai}; border-radius: 8px; }}
QLabel#AIBadge {{ color: {ai}; font-weight: bold; }}
QFrame#AIHeader QCheckBox {{ color: {text}; spacing: 6px; }}
QFrame#AIHeader QCheckBox:checked {{ color: {warn}; font-weight: bold; }}
QTextEdit#CardBody {{
    background: transparent;
    color: {text};
    border: none;
    selection-background-color: {selection};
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
    selection-background-color: {selection};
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
QPushButton:pressed {{ background-color: #15172e; }}
QPushButton#CardButton {{ background: transparent; padding: 2px 6px; }}
QPushButton#CardButton:hover {{ background-color: {button_hover}; }}
QPushButton#RunButton {{ background-color: {input}; color: #1a1200; font-weight: bold; }}
QPushButton#PasteButton {{ border: 1px solid {output}; color: {output}; }}
QPushButton#PasteButton:hover {{ background-color: {output_bg}; }}
QPushButton:disabled {{ color: {muted}; border-color: {button}; background-color: {panel}; }}

QFrame#Banner {{
    background-color: #2b1426;
    border: 1px solid {error};
    border-radius: 6px;
}}

QScrollBar:vertical {{ background: {bg}; width: 10px; margin: 0; }}
QScrollBar:horizontal {{ background: {bg}; height: 10px; margin: 0; }}
QScrollBar::handle {{ background: #3a3f70; border-radius: 4px; min-height: 24px; min-width: 24px; }}
QScrollBar::add-line, QScrollBar::sub-line {{ width: 0; height: 0; }}
QScrollBar::add-page, QScrollBar::sub-page {{ background: none; }}

QToolTip {{ background-color: {panel}; color: {text}; border: 1px solid {muted}; }}
"""


def stylesheet() -> str:
    return _STYLESHEET.format(**COLORS)


def apply_theme(app: QApplication, load_user: bool = True) -> list[str]:
    """Apply the theme (with the user's ``colors.json`` unless *load_user* is False)."""
    problems = load_user_colors() if load_user else []
    app.setStyle("Fusion")
    app.setStyleSheet(stylesheet())
    return problems
