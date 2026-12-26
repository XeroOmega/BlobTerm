import gzip
import os
import stat

from blobterm.history import MAX_ENTRY_CHARS, HistoryStore


def test_roundtrip_and_permissions(tmp_path):
    path = tmp_path / "state" / "history.jsonl.gz"
    h = HistoryStore(str(path))
    assert h.load() == []
    assert h.add("ls -la", "/tmp")
    assert h.add("echo 'multi'\necho line", "/home")
    assert h.add("echo 'multi'\necho line", "/home")  # adjacent dupes collapse on load
    assert h.commands() == ["ls -la", "echo 'multi'\necho line"]
    assert h.load()[0].cwd == "/tmp"
    assert stat.S_IMODE(os.stat(path).st_mode) == 0o600
    assert stat.S_IMODE(os.stat(path.parent).st_mode) == 0o700
    assert gzip.decompress(path.read_bytes()).count(b"\n") == 3  # valid gzip


def test_skips_private_and_huge(tmp_path):
    h = HistoryStore(str(tmp_path / "h.gz"))
    assert not h.add(" export TOKEN=secret")
    assert not h.add("   ")
    assert not h.add("x" * (MAX_ENTRY_CHARS + 1))
    assert h.commands() == []


def test_limits_and_compaction(tmp_path):
    path = tmp_path / "h.gz"
    h = HistoryStore(str(path), max_entries=50, compact_every=20)
    for i in range(500):
        h.add(f"echo command-number-{i} " + "padding " * 20)
    cmds = h.commands()
    assert len(cmds) == 50 and cmds[-1].startswith("echo command-number-499")
    size_after = path.stat().st_size
    assert size_after < 4000, size_after  # compacted + compressed, not 500 entries
    h.compact()
    assert len(h.commands()) == 50


def test_survives_truncated_file(tmp_path):
    path = tmp_path / "h.gz"
    h = HistoryStore(str(path))
    for i in range(10):
        h.add(f"cmd {i}")
    data = path.read_bytes()
    path.write_bytes(data[:-7])  # torn last write
    assert h.commands()[:9] == [f"cmd {i}" for i in range(9)]
    assert h.add("after-crash")
    h.compact()
    assert h.commands()[-1] == "after-crash"


def test_two_writers_share_file(tmp_path):
    a, b = HistoryStore(str(tmp_path / "h.gz"), compact_every=3), HistoryStore(str(tmp_path / "h.gz"), compact_every=3)
    for i in range(10):
        a.add(f"a{i}")
        b.add(f"b{i}")
    assert len(a.commands()) == 20


def test_ai_entries_record_author(tmp_path):
    h = HistoryStore(str(tmp_path / "ai.gz"), compact_every=2)
    h.add("pytest -q", "/w", by="build · claude-opus-5-5", client="opencode 2.6", session="ai-1")
    h.add("ls", "/w", by="plan · gpt", session="ai-2")
    h.add("make", "/w")
    e = h.load()
    assert [x.by for x in e] == ["build · claude-opus-5-5", "plan · gpt", "you"]
    assert e[0].extra == {"client": "opencode 2.6", "session": "ai-1"}
