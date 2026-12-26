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
        n = launch.nonce.encode()
        assert len(launch.nonce) == 24
        assert b"\x1b]133;D;1;bt=" + n + b";cwd=/tmp\x07" in out
        assert b"133;A;bt=" + n in out and b"133;B;bt=" + n in out
        with open(launch.files[0]) as f:
            assert "@NONCE@" not in f.read()
    finally:
        launch.cleanup()
    assert not os.path.exists(launch.init_dir)


def test_parser_reports_rejected_line_without_c_mark():
    p = StreamParser()
    ev = p.feed(A + b"$ " + B + b"if then fi\r\nbash: syntax error near `then'\r\n" + D(2) + A)
    assert ("output", b"bash: syntax error near `then'\r\n") in ev
    assert ("finished", 2, True) in ev


def test_block_model_caps_memory():
    from blobterm.blob_model import HEAD_BYTES, MAX_RAW_BYTES

    m = BlockModel.for_output("/")
    line = b"y" * 99 + b"\n"
    for _ in range(300_000):  # ~30 MB of output
        m.append(line)
    assert len(m.raw_bytes) <= MAX_RAW_BYTES * 1.25 + 4096
    assert m.raw_bytes.startswith(b"y" * 99 + b"\n") and m.omitted_bytes > 15_000_000
    assert b"output truncated by BlobTerm" in m.raw_bytes[HEAD_BYTES:HEAD_BYTES + 100]
    assert m.raw_bytes.count(b"output truncated") == 1


def test_parser_rejects_forged_marks_and_cwd():
    nonce = "s3cret"
    p = StreamParser(nonce=nonce)
    ok = lambda m: b"\x1b]133;" + m + b";bt=" + nonce.encode() + b"\x07"  # noqa: E731
    p.feed(ok(b"A") + ok(b"B") + b"cat evil\r\n" + ok(b"C"))
    forged = (b"\x1b]133;D;0\x07\x1b]7;file://h/home/u/.ssh\x07\x1b]133;D;0;bt=guess;cwd=%2Fetc\x07"
              b"\x1b]133;A\x07\x1b]133;B\x07still output\n")
    ev = p.feed(forged)
    assert [e[0] for e in ev] == ["output"] and ev[0][1] == b"still output\n"
    assert p.state == "output"
    ev = p.feed(b"\x1b]133;D;3;bt=s3cret;cwd=%2Ftmp%2Fa%23b%3Fc\x07")
    assert ("cwd", "/tmp/a#b?c") in ev and ("finished", 3, True) in ev


def test_parser_real_prompt_ends_stuck_alt_screen():
    p = StreamParser()
    ev = p.feed(C + b"\x1b[?1049hvim screen" + D(137) + A + B)
    assert ("alt", True) in ev and ("alt", False) in ev
    assert p.alt_screen is False
    assert p.feed(C + b"ls output\n") == [("output_start",), ("output", b"ls output\n")]


def test_parser_unterminated_osc_does_not_hold_much():
    p = StreamParser()
    ev = p.feed(C + b"\x1b]0;title-without-end" + b"x" * 5000)
    assert any(e[0] == "output" for e in ev)


def test_paste_guard_danger_detection():
    from blobterm.paste_guard import is_dangerous, sanitize, visible_controls

    for bad in ["exit", "echo a; exit 1", "exec bash", "exec >log", "set -euo pipefail",
                "set -o errexit", "set -x -o errexit", "shopt -so errexit", "kill $$",
                "if true; then\n  exit 3\nfi", "logout", "kill -9 $$"]:
        assert is_dangerous(bad), bad
    for ok in ['echo "exit"', "# exit when done\necho hi", "git commit -m 'exit code fix'",
               "./exit.sh", "set -x", "kill %1", "python -c 'import sys; sys.exit(0)'"]:
        assert not is_dangerous(ok), ok
    assert sanitize("ls\x04\x18\x05 -la\u202e\r\n") == ("ls -la\n", 4)
    assert visible_controls("a\x04b\u202ec") == "a\u2404b⟦U+202E⟧c"
    g = PasteGuard("/bin/bash")
    assert g.prepare("ls \x04").is_staged  # never typed raw into readline
    g.cleanup_all()
