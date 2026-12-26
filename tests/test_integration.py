"""End-to-end tests: a real shell in a PTY driving the real window (offscreen)."""

import os
import shutil

import pytest

from conftest import wait_until


@pytest.fixture
def window(qapp, tmp_path, monkeypatch):
    from blobterm.main_window import BlobTermWindow

    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))  # don't load the developer's rc files
    w = BlobTermWindow(shell="/bin/bash", cwd=str(tmp_path))
    w.resize(1000, 700)
    w.show()
    assert wait_until(qapp, lambda: w._shell_ready, 10), "shell never reached a prompt"
    yield w
    w.close()


def cards(w):
    return w.feed.cards()


def run(qapp, w, text, timeout=10):
    before = len(cards(w))
    w.run_command(text)
    assert wait_until(qapp, lambda: not w._busy and len(cards(w)) > before, timeout), "command did not finish"
    qapp.processEvents()
    return cards(w)[before:]


def test_simple_command(qapp, window):
    new = run(qapp, window, "echo hello-blob")
    assert new[0].is_input and new[0].model.exit_code == 0
    assert new[1].text().strip() == "hello-blob"
    assert "echo hello-blob" not in new[1].text()  # echo was dropped


def test_exit_code_and_colour(qapp, window):
    new = run(qapp, window, "printf '\\033[31mred\\033[0m\\n'; false")
    assert new[0].model.exit_code == 1
    assert new[1].text().strip() == "red"


def test_multiline_blob_keeps_state(qapp, window, tmp_path):
    sub = tmp_path / "sub dir"
    sub.mkdir()
    blob = f"cd '{sub}'\nexport BLOB_VAR=42\nfor i in 1 2 3; do\n  echo line$i\ndone"
    new = run(qapp, window, blob)
    assert new[1].text().split() == ["line1", "line2", "line3"]
    assert wait_until(qapp, lambda: window.cwd == str(sub))
    assert window.input_bar.cwd_label.text().endswith(str(sub))
    new = run(qapp, window, "echo $BLOB_VAR")
    assert new[1].text().strip() == "42"
    assert not os.listdir(window.paste_guard._workdir())  # temp script cleaned up


def test_blob_with_exit_does_not_kill_shell(qapp, window):
    new = run(qapp, window, "echo before\nexit 7")
    assert new[0].model.exit_code == 7
    new = run(qapp, window, "echo still-alive")
    assert new[1].text().strip() == "still-alive"


def test_no_output_command(qapp, window):
    new = run(qapp, window, "true")
    assert len(new) == 1 and new[0].model.exit_code == 0


def test_ctrl_c_interrupts(qapp, window):
    window.run_command("sleep 30")
    assert wait_until(qapp, lambda: window.parser.state == "output", 5)
    window.pty.send_interrupt()
    assert wait_until(qapp, lambda: not window._busy, 5)
    assert cards(window)[-1].model.exit_code == 130


def test_stdin_to_running_program(qapp, window):
    window.run_command("read -r v; echo got:$v")
    assert wait_until(qapp, lambda: window.parser.state == "output", 5)
    window.submit("banana")
    assert wait_until(qapp, lambda: not window._busy, 5)
    assert "got:banana" in cards(window)[-1].text()


def test_alt_screen_switches_to_raw_view(qapp, window):
    window.run_command("printf '\\033[?1049hFULLSCREEN'; read -r x; printf '\\033[?1049l'; echo done")
    assert wait_until(qapp, lambda: window.stack.currentWidget() is window.raw_view, 5)
    assert wait_until(qapp, lambda: "FULLSCREEN" in window.raw_view.screen_text(), 5)
    window.pty.write(b"\r")
    assert wait_until(qapp, lambda: not window._busy, 5)
    assert window.stack.currentWidget() is window.feed
    assert cards(window)[-1].text().strip() == "done"


def test_shell_exit_and_restart(qapp, window):
    window.pty.write(b"exit 5\n")
    assert wait_until(qapp, lambda: not window.pty.running, 5)
    assert wait_until(qapp, lambda: window.banner.isVisibleTo(window), 2)
    assert "status 5" in window.banner_label.text()
    window.restart_shell()
    assert wait_until(qapp, lambda: window._shell_ready, 10)
    new = run(qapp, window, "echo reborn")
    assert new[1].text().strip() == "reborn"


@pytest.mark.skipif(not shutil.which("zsh"), reason="zsh not installed")
def test_zsh(qapp, tmp_path, monkeypatch):
    from blobterm.main_window import BlobTermWindow

    monkeypatch.setenv("HOME", str(tmp_path))
    w = BlobTermWindow(shell=shutil.which("zsh"), cwd=str(tmp_path))
    w.show()
    try:
        assert wait_until(qapp, lambda: w._shell_ready, 10)
        new = run(qapp, w, "echo zsh-ok; false")
        assert new[1].text().strip() == "zsh-ok" and new[0].model.exit_code == 1
    finally:
        w.close()


def test_bridge_payloads(qapp, window, tmp_path):
    window._on_bridge_payload("echo from-firefox", "run")
    assert wait_until(qapp, lambda: not window._busy and len(cards(window)) >= 2, 10)
    assert cards(window)[-1].text().strip() == "from-firefox"

    window._on_bridge_payload("line1\r\nline2", "load")
    assert window.input_bar.text() == "line1\nline2"
    window.input_bar.clear()

    window._on_bridge_payload("saved data\n", "save_file")
    files = list(tmp_path.glob("blob_*.txt"))
    assert len(files) == 1 and files[0].read_text() == "saved data\n"
    assert window.input_bar.text() == files[0].name


def _key(qapp, widget, key, mods=None):
    from PySide6.QtCore import Qt
    from PySide6.QtTest import QTest

    QTest.keyClick(widget, key, mods or Qt.KeyboardModifier.NoModifier)
    qapp.processEvents()


def test_raw_view_key_encoding(qapp):
    from PySide6.QtCore import Qt

    from blobterm.fallback.raw_view import RawView

    v = RawView()
    got = []
    v.key_bytes.connect(got.append)
    K, M = Qt.Key, Qt.KeyboardModifier
    for k in (K.Key_Up, K.Key_Down, K.Key_Right, K.Key_Left, K.Key_Home, K.Key_End):
        _key(qapp, v, k)
    assert got == [b"\x1b[A", b"\x1b[B", b"\x1b[C", b"\x1b[D", b"\x1b[H", b"\x1b[F"]
    got.clear()
    v.feed_bytes(b"\x1b[?1h")  # application cursor keys (vim, less, htop, nano)
    _key(qapp, v, K.Key_Up)
    _key(qapp, v, K.Key_Left, M.ControlModifier)
    _key(qapp, v, K.Key_Tab)
    _key(qapp, v, K.Key_X, M.ControlModifier)
    assert got == [b"\x1bOA", b"\x1b[1;5D", b"\t", b"\x18"]
    got.clear()
    v.feed_bytes(b"\x1b[?1l")
    _key(qapp, v, K.Key_Down)
    assert got == [b"\x1b[B"]


@pytest.mark.skipif(not shutil.which("less"), reason="less not installed")
def test_arrow_keys_scroll_less(qapp, window, tmp_path):
    from PySide6.QtCore import Qt

    (tmp_path / "lines.txt").write_text("".join(f"line-{i:03d}\n" for i in range(300)))
    window.run_command("LESS= less lines.txt")
    rv = window.raw_view
    assert wait_until(qapp, lambda: window.stack.currentWidget() is rv and "line-000" in rv.screen_text(), 5)
    for _ in range(5):
        _key(qapp, rv, Qt.Key.Key_Down)
    assert wait_until(qapp, lambda: rv.screen_text().startswith("line-005"), 5), rv.screen_text()[:80]
    _key(qapp, rv, Qt.Key.Key_Up)
    assert wait_until(qapp, lambda: rv.screen_text().startswith("line-004"), 5)
    _key(qapp, rv, Qt.Key.Key_Q)
    assert wait_until(qapp, lambda: not window._busy, 5)
    assert window.stack.currentWidget() is window.feed


@pytest.mark.skipif(not shutil.which("nano"), reason="nano not installed")
def test_arrow_keys_move_cursor_in_nano(qapp, window, tmp_path):
    from PySide6.QtCore import Qt

    f = tmp_path / "edit.txt"
    f.write_text("abc\ndef\n")
    window.run_command("nano --ignorercfiles edit.txt")
    rv = window.raw_view
    assert wait_until(qapp, lambda: window.stack.currentWidget() is rv and "def" in rv.screen_text(), 5)
    _key(qapp, rv, Qt.Key.Key_Down)
    _key(qapp, rv, Qt.Key.Key_Right)
    _key(qapp, rv, Qt.Key.Key_X)  # typed after "d"
    assert wait_until(qapp, lambda: "dXef" in rv.screen_text() or "dxef" in rv.screen_text(), 5)
    _key(qapp, rv, Qt.Key.Key_O, Qt.KeyboardModifier.ControlModifier)  # write out
    _key(qapp, rv, Qt.Key.Key_Return)
    _key(qapp, rv, Qt.Key.Key_X, Qt.KeyboardModifier.ControlModifier)  # exit
    assert wait_until(qapp, lambda: not window._busy, 5)
    assert f.read_text().lower() == "abc\ndxef\n"


def test_input_bar_paste_button(qapp):
    from PySide6.QtWidgets import QApplication

    from blobterm.widgets.input_bar import InputBar

    bar = InputBar()
    cb = QApplication.clipboard()
    cb.setText("")
    qapp.processEvents()
    assert not bar.paste_btn.isEnabled()
    cb.setText("echo one\r\necho\u00a0two")
    qapp.processEvents()
    assert bar.paste_btn.isEnabled()
    bar.set_text("# ")
    bar.paste_btn.click()
    assert bar.text() == "# echo one\necho two"


def test_output_card_not_clipped(qapp, window):
    new = run(qapp, window, "echo hello")
    card = new[1]
    qapp.processEvents()
    assert wait_until(qapp, lambda: card.body.height() >= card.body.fontMetrics().lineSpacing(), 2)
    sb = card.body.verticalScrollBar()
    assert sb.maximum() == 0, f"one-line output scrolls (max={sb.maximum()}, h={card.body.height()})"


def test_card_rendering_newlines_and_cr(qapp):
    from blobterm.blob_model import BlockModel
    from blobterm.widgets.blob_card import BlobCard

    c = BlobCard(BlockModel.for_output("/"))
    for chunk in (b"a\r\n", b"b\n", b"\n", b"10%\r50%\r100%\r\n", b"x\b", b"y\n"):
        c.append_bytes(chunk)
    assert c.body.toPlainText() == "a\nb\n\n100%\ny"
    assert c.text() == "a\nb\n\n100%\ny\n"  # copy keeps the real bytes


def test_history_persists_across_windows(qapp, tmp_path, monkeypatch):
    from blobterm.history import HistoryStore
    from blobterm.main_window import BlobTermWindow

    monkeypatch.setenv("HOME", str(tmp_path))
    store = HistoryStore(str(tmp_path / "hist.gz"))
    w = BlobTermWindow(shell="/bin/bash", cwd=str(tmp_path), history=store)
    w.show()
    try:
        assert wait_until(qapp, lambda: w._shell_ready, 10)
        run(qapp, w, "echo first")
        run(qapp, w, " echo private")
        w._on_bridge_payload("echo from-bridge", "run")
        assert wait_until(qapp, lambda: not w._busy, 10)
    finally:
        w.close()
    w2 = BlobTermWindow(shell="/bin/bash", cwd=str(tmp_path), history=store, autostart=False)
    try:
        assert w2.input_bar.history() == ["echo first", "echo from-bridge"]
        w2.input_bar._history_prev()
        assert w2.input_bar.text() == "echo from-bridge"
    finally:
        w2.close()
