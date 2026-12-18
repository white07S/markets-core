import pytest

from markets_core import originals
from markets_core.originals import UnsafePath, keep


def test_a_file_is_kept_once_and_a_changed_one_beside_it(tmp_path):
    path, digest = keep(tmp_path, "lse-pre", "2026-01-05", "XLON-pre-2026-01-05T10_00.csv", b"a;b\n")
    assert path == tmp_path / "lse-pre" / "2026-01-05" / "XLON-pre-2026-01-05T10_00.csv"
    assert path.read_bytes() == b"a;b\n" and len(digest) == 64

    again, same = keep(tmp_path, "lse-pre", "2026-01-05", "XLON-pre-2026-01-05T10_00.csv", b"a;b\n")
    assert (again, same) == (path, digest)

    other, changed = keep(tmp_path, "lse-pre", "2026-01-05", "XLON-pre-2026-01-05T10_00.csv", b"a;c\n")
    assert other.name == f"XLON-pre-2026-01-05T10_00.csv.{changed}" and changed != digest
    assert path.read_bytes() == b"a;b\n"  # the first version is never overwritten
    assert sorted(p.name for p in path.parent.iterdir()) == sorted([path.name, other.name])  # no temp left


@pytest.mark.parametrize(
    "feed, date, name",
    [
        ("lse-pre", "../../escape", "x.csv"),
        ("lse-pre", "/tmp", "x.csv"),
        ("lse-pre", "2026-01-05", "../x.csv"),
        ("lse-pre", "2026-01-05", "/etc/x.csv"),
        ("lse-pre", "2026-01-05", "a/b.csv"),
        ("lse-pre", "2026-01-05", ".."),
        ("..", "2026-01-05", "x.csv"),
        ("lse-pre", "2026-1-5", "x.csv"),
    ],
)
def test_a_catalogue_field_cannot_lead_outside_the_directory(tmp_path, feed, date, name):
    root = tmp_path / "originals"
    with pytest.raises(UnsafePath):
        keep(root, feed, date, name, b"x")
    assert [p for p in tmp_path.rglob("*") if p.is_file()] == []


def test_a_racing_writer_never_replaces_another_version(tmp_path, monkeypatch):
    """Another writer lands different bytes under the same new name while this one is writing:
    both versions survive."""
    folder = tmp_path / "lse-pre" / "2026-01-05"
    name = "XLON-pre-2026-01-05T10_00.csv"
    real_mkstemp = originals.tempfile.mkstemp

    def mkstemp_while_another_writer_lands(**kwargs):
        (folder / name).write_bytes(b"theirs\n")
        return real_mkstemp(**kwargs)

    monkeypatch.setattr(originals.tempfile, "mkstemp", mkstemp_while_another_writer_lands)
    path, digest = keep(tmp_path, "lse-pre", "2026-01-05", name, b"ours\n")
    assert (folder / name).read_bytes() == b"theirs\n"
    assert path == folder / f"{name}.{digest}" and path.read_bytes() == b"ours\n"


def test_a_failed_sync_never_exposes_a_partial_original(tmp_path, monkeypatch):
    def fail(fd):
        raise OSError("sync failed")

    monkeypatch.setattr(originals.os, "fsync", fail)
    with pytest.raises(OSError, match="sync failed"):
        keep(tmp_path, "lse-pre", "2026-01-05", "minute.csv", b"a;b\n")
    assert list((tmp_path / "lse-pre" / "2026-01-05").iterdir()) == []


def test_replaying_any_kept_version_needs_no_write(tmp_path, monkeypatch):
    args = (tmp_path, "lse-pre", "2026-01-05", "minute.csv")
    first = keep(*args, b"one")
    second = keep(*args, b"two")

    def unexpected_write(**kwargs):
        pytest.fail("rewrote a kept version")

    monkeypatch.setattr(originals.tempfile, "mkstemp", unexpected_write)
    assert keep(*args, b"one") == first
    assert keep(*args, b"two") == second
    second[0].write_bytes(b"damaged")
    with pytest.raises(OSError, match="does not match"):
        keep(*args, b"two")
