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
