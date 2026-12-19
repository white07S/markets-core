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


@pytest.mark.parametrize("alternate", [False, True])
@pytest.mark.parametrize("dangling", [False, True])
def test_neither_original_name_can_be_a_symlink(tmp_path, alternate, dangling):
    args = (tmp_path, "lse-pre", "2026-01-05", "minute.csv")
    if alternate:
        keep(*args, b"first")
    path, digest = keep(*args, b"same bytes")
    target = path.with_name("other.csv")
    path.rename(target)
    if dangling:
        target.unlink()
    path.symlink_to(target)
    with pytest.raises(OSError, match="symbolic link"):
        keep(*args, b"same bytes")
    with pytest.raises(OSError, match="symbolic link"):
        originals.locate(*args, digest)
    assert path.is_symlink()


@pytest.mark.parametrize("level", ["root", "feed", "day"])
def test_original_directories_cannot_redirect_to_another_folder(tmp_path, level):
    root = tmp_path / "originals"
    args = (root, "lse-pre", "2026-01-05", "minute.csv")
    path, digest = keep(*args, b"first")
    directory = {"root": root, "feed": path.parent.parent, "day": path.parent}[level]
    target = directory.rename(directory.with_name("other"))
    directory.symlink_to(target, target_is_directory=True)
    with pytest.raises(UnsafePath, match="symbolic link"):
        keep(*args, b"changed")
    with pytest.raises(UnsafePath, match="symbolic link"):
        originals.locate(*args, digest)


def test_a_symlink_that_wins_the_link_race_is_never_read(tmp_path, monkeypatch):
    target = tmp_path / "other.csv"
    target.write_bytes(b"same bytes")

    def race(source, path):
        path.symlink_to(target)
        raise FileExistsError

    monkeypatch.setattr(originals.os, "link", race)
    with pytest.raises(OSError):
        keep(tmp_path, "lse-pre", "2026-01-05", "minute.csv", b"same bytes")
    assert not list(tmp_path.rglob("*.part"))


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


def test_a_first_version_gets_a_record_of_its_digest_for_the_rust_engine(tmp_path):
    # rust/crates/market-ingest/src/landing.rs reads it to refuse a file damaged after keeping.
    path, digest = originals.keep(tmp_path, "lse-pre", "2026-01-05", "a.csv", b"abc")
    record = tmp_path / ".sha256" / "lse-pre" / "2026-01-05" / "a.csv"
    assert record.read_text() == digest + "\n"
    assert sorted(p.name for p in path.parent.iterdir()) == ["a.csv"]
    # A changed resend is an alternate, whose digest is in its name: the record stays.
    originals.keep(tmp_path, "lse-pre", "2026-01-05", "a.csv", b"abd")
    assert record.read_text() == digest + "\n"
    # A first version kept before records existed gets one when it is resent.
    record.unlink()
    originals.keep(tmp_path, "lse-pre", "2026-01-05", "a.csv", b"abc")
    assert record.read_text() == digest + "\n"


def test_a_digest_record_that_cannot_be_written_leaves_no_file_behind(tmp_path):
    # The record comes before the file: no first version is ever visible without one.
    (tmp_path / ".sha256").write_bytes(b"")
    with pytest.raises(OSError):
        originals.keep(tmp_path, "lse-pre", "2026-01-05", "a.csv", b"abc")
    assert not (tmp_path / "lse-pre" / "2026-01-05" / "a.csv").exists()
