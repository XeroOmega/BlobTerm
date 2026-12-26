import os
import sys

import tempfile  # noqa: E402

os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
os.environ["BLOBTERM_HISTFILE"] = os.path.join(tempfile.mkdtemp(prefix="blobterm_test_hist_"), "history.jsonl.gz")
os.environ["BLOBTERM_AI_HISTFILE"] = os.path.join(os.path.dirname(os.environ["BLOBTERM_HISTFILE"]), "ai.jsonl.gz")
# Never read or create the real pairing token / config from tests.
os.environ["XDG_CONFIG_HOME"] = tempfile.mkdtemp(prefix="blobterm_test_cfg_")
sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "src"))

import pytest  # noqa: E402


@pytest.fixture(scope="session")
def qapp():
    from PySide6.QtWidgets import QApplication

    from blobterm.theme import apply_theme

    app = QApplication.instance() or QApplication([])
    apply_theme(app)
    yield app


def wait_until(app, predicate, timeout=10.0):
    """Spin the Qt event loop until *predicate()* is true or time runs out."""
    import time

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        app.processEvents()
        if predicate():
            return True
        time.sleep(0.01)
    app.processEvents()
    return predicate()
