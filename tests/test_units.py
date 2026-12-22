import os
import subprocess

from blobterm.ansi import AnsiDecoder, ansi_to_html, strip_ansi
from blobterm.blob_model import BlockModel
from blobterm.osc_parser import StreamParser
from blobterm.paste_guard import PasteGuard
from blobterm.shell_init import write_shell_init

A, B, C = b"\x1b]133;A\x07", b"\x1b]133;B\x07", b"\x1b]133;C\x07"


def D(rc):
    return b"\x1b]133;D;%d\x07" % rc


def collect(parser, *chunks):
    out = []
    for ch in chunks:
        out.extend(parser.feed(ch))
    return out


# -- parser -------------------------------------------------------------------
def test_parser_full_cycle_drops_prompt_and_echo():
    p = StreamParser()
    ev = p.feed(b"motd\r\n" + A + b"$ " + B + b"ls\r\n" + C + b"a  b\r\n" + D(0)
                + b"\x1b]7;file://host/tmp/x%20y\x07" + A + b"$ " + B)
    kinds = [e[0] for e in ev]
    assert ev[0] == ("unframed", b"motd\r\n")
    assert ("output", b"a  b\r\n") in ev
    assert ("finished", 0, True) in ev
    assert ("cwd", "/tmp/x y") in ev
    assert kinds.count("prompt_end") == 2
    assert not any(e[0] == "output" and b"ls" in e[1] for e in ev)


def test_parser_handles_split_sequences_byte_by_byte():
    p = StreamParser()
    stream = A + b"$ " + B + b"echo hi\r\n" + C + b"hi\r\n" + D(3)
    ev = collect(p, *[bytes([b]) for b in stream])
    output = b"".join(e[1] for e in ev if e[0] == "output")
    assert output == b"hi\r\n"
    assert ("finished", 3, True) in ev


def test_parser_alt_screen():
    p = StreamParser()
    ev = collect(p, A + B + C + b"before\x1b[?10", b"49hVIM\x1b[?1049lafter" + D(0))
    assert ("alt", True) in ev and ("alt", False) in ev
    assert ("alt_data", b"VIM") in ev
    assert [e[1] for e in ev if e[0] == "output"] == [b"before", b"after"]


def test_parser_keeps_colour_sequences_in_output():
    p = StreamParser()
    ev = p.feed(C + b"\x1b[31mred\x1b[0m" + D(1))
    assert ev[1] == ("output", b"\x1b[31mred\x1b[0m")
    assert ev[2] == ("finished", 1, True)


def test_parser_st_terminator_and_clear():
    p = StreamParser()
    ev = p.feed(b"\x1b]133;C\x1b\\x\x1b[H\x1b[2J")
    assert ev[0] == ("output_start",)
    assert ("clear",) in ev


# -- ansi -----------------------------------------------------------------------
def test_strip_ansi_progress_and_backspace():
    assert strip_ansi(b"\x1b[1;32mok\x1b[0m") == "ok"
    assert strip_ansi("10%\r50%\r100%\ndone") == "100%\ndone"
    assert strip_ansi("abc\b\bX") == "aX"
    assert strip_ansi("\x1b]0;title\x07text") == "text"


def test_decoder_styles_and_split_utf8():
    d = AnsiDecoder()
    ops = d.feed(b"\x1b[38;5;196mR\xc3") + d.feed(b"\xa9\x1b[0m")
    texts = [o for o in ops if o[0] == "text"]
    assert "".join(t[1] for t in texts) == "R\u00e9"
    assert texts[0][2].fg == "#ff0000"


def test_ansi_to_html_escapes():
    out = ansi_to_html(b"\x1b[31m<b>\x1b[0m")
    assert "&lt;b&gt;" in out and "color:#e05263" in out


# -- model / paste guard ------------------------------------------------------------
def test_block_model():
    m = BlockModel.for_command("echo \x1b[31mhi", "/tmp")
    assert m.is_input and m.clean_text == "echo hi" and m.is_active
    m.finish(0)
    assert not m.is_active and m.exit_code == 0


def test_paste_guard_staging():
    g = PasteGuard("/bin/bash")
    assert g.prepare("ls -la").pty_bytes == b"ls -la\n"
    multi = g.prepare("cd /tmp\necho hi\r\n")
    assert multi.is_staged and multi.runner == "source"
    with open(multi.temp_script_path) as f:
        assert f.read() == "cd /tmp\necho hi\n"
    assert g.prepare("set -euo pipefail\necho x").runner == "bash"
    assert g.prepare("echo a\nexit 3").runner == "bash"
    assert g.prepare("x" * 5000).is_staged
    g.cleanup_all()
    assert not os.path.exists(multi.temp_script_path)


# -- shell init ------------------------------------------------------------------------
def test_bash_init_emits_marks():
    launch = write_shell_init("/bin/bash", base_env={"HOME": "/nonexistent", "PATH": os.environ["PATH"]})
    try:
        script = (f". {launch.files[0]} 2>/dev/null; false; "
                  "__blobterm_rc=$?; __blobterm_precmd; printf '%s' \"$PS1\"")
        out = subprocess.run(["bash", "--norc", "-c", script], capture_output=True, cwd="/tmp").stdout
        assert b"\x1b]133;D;1\x07" in out
        assert b"\x1b]7;file://" in out and b"/tmp\x07" in out
        assert b"133;A" in out and b"133;B" in out
    finally:
        launch.cleanup()
    assert not os.path.exists(launch.init_dir)


def test_parser_reports_rejected_line_without_c_mark():
    p = StreamParser()
    ev = p.feed(A + b"$ " + B + b"if then fi\r\nbash: syntax error near `then'\r\n" + D(2) + A)
    assert ("output", b"bash: syntax error near `then'\r\n") in ev
    assert ("finished", 2, True) in ev
