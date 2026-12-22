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
