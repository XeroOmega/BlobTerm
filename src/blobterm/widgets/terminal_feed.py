"""Scrolling feed of blob cards."""

from __future__ import annotations

from typing import Iterator, List, Optional

from PySide6.QtCore import Qt
from PySide6.QtWidgets import QFrame, QLabel, QScrollArea, QVBoxLayout, QWidget

MAX_CARDS = 2000


class TerminalFeed(QFrame):
    """Vertical list of :class:`~blobterm.widgets.blob_card.BlobCard` widgets.

    New cards are appended at the bottom.  The view follows new output only
    while the user is scrolled to the bottom, so reading history is never
    interrupted.
    """

    def __init__(self, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.setObjectName("TerminalFeed")
        self._cards: List[QFrame] = []
        self._follow = True

        self._scroll = QScrollArea(self)
        self._scroll.setObjectName("FeedScroll")
        self._scroll.setWidgetResizable(True)
        self._scroll.setFrameShape(QFrame.Shape.NoFrame)
        self._scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self._scroll.setVerticalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAsNeeded)

        self._container = QWidget()
        self._container.setObjectName("FeedContainer")
        self._layout = QVBoxLayout(self._container)
        self._layout.setContentsMargins(8, 8, 8, 8)
        self._layout.setSpacing(8)
        self._layout.addStretch(1)

        self._placeholder = QLabel(
            "Type a command below (Enter runs, Shift+Enter adds a newline).\n"
            "Paste whole multi-line scripts from your AI – they run as one blob.\n"
            "Ctrl+B saves the clipboard to a file.  Ctrl+C interrupts.  Ctrl+L clears."
        )
        self._placeholder.setObjectName("Hint")
        self._placeholder.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self._layout.addWidget(self._placeholder)

        self._scroll.setWidget(self._container)
        lay = QVBoxLayout(self)
        lay.setContentsMargins(0, 0, 0, 0)
        lay.addWidget(self._scroll)

        bar = self._scroll.verticalScrollBar()
        bar.valueChanged.connect(self._on_user_scroll)
        bar.rangeChanged.connect(self._on_range_changed)

    # -- scrolling ---------------------------------------------------------
    def _on_user_scroll(self, value: int) -> None:
        bar = self._scroll.verticalScrollBar()
        self._follow = value >= bar.maximum() - 4

    def _on_range_changed(self, _min: int, maximum: int) -> None:
        if self._follow:
            self._scroll.verticalScrollBar().setValue(maximum)

    def scroll_to_bottom(self) -> None:
        self._follow = True
        bar = self._scroll.verticalScrollBar()
        bar.setValue(bar.maximum())

    # -- cards ---------------------------------------------------------------
    def add_card(self, card: QFrame) -> None:
        self._placeholder.hide()
        self._cards.append(card)
        self._layout.addWidget(card)
        while len(self._cards) > MAX_CARDS:
            self.remove_card(self._cards[0])
        self.scroll_to_bottom()

    def remove_card(self, card: QFrame) -> None:
        if card in self._cards:
            self._cards.remove(card)
        self._layout.removeWidget(card)
        card.setParent(None)
        card.deleteLater()

    def clear(self) -> None:
        for card in list(self._cards):
            self.remove_card(card)
        self._placeholder.show()

    def cards(self) -> List[QFrame]:
        return list(self._cards)

    def __len__(self) -> int:
        return len(self._cards)

    def __iter__(self) -> Iterator[QFrame]:
        return iter(list(self._cards))

    def render_text(self) -> str:
        """Plain-text snapshot of the feed (debugging / tests)."""
        return "\n".join(c.text() if hasattr(c, "text") else str(c) for c in self._cards)
