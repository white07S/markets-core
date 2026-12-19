import gzip
import threading
from contextlib import nullcontext
from dataclasses import replace
from datetime import UTC, date, datetime
from unittest.mock import MagicMock, Mock

import pytest

from markets_core import collect
from markets_core.dmd import FileRef
from markets_core.feeds import BY_ID
from markets_core.settings import ROOT, load


@pytest.mark.filterwarnings("ignore::pytest.PytestUnhandledThreadExceptionWarning")  # the point of the test
def test_the_collector_exits_with_an_error_when_a_thread_dies(monkeypatch):
    def dies(settings, stop):
        raise RuntimeError("broken")

    def runs(settings, stop: threading.Event):
        stop.wait(30)

    monkeypatch.setattr(collect, "load_or_exit", lambda: load(ROOT / "examples" / "minimal.toml", {}))
    monkeypatch.setattr(collect.logs, "setup", lambda secrets: None)
    monkeypatch.setattr(collect, "files_loop", dies)
    monkeypatch.setattr(collect, "names_loop", runs)
    with pytest.raises(SystemExit) as e:
        collect.main()
    assert e.value.code not in (0, None)


def test_each_catalogue_round_prioritises_new_files_then_rotates_recent_claims():
    feed = BY_ID["lse-pre"]
    settings = replace(load(ROOT / "examples" / "minimal.toml", {}), feeds=(feed,), rechecks_per_round=1)
    old, yesterday, today, new = [
        FileRef(f"XLON-pre-{day}T{minute}.csv", "key", day, minute.replace("_", ":"))
        for day, minute in [
            ("2026-01-01", "10_00"),
            ("2026-01-05", "10_01"),
            ("2026-01-06", "10_02"),
            ("2026-01-06", "10_03"),
        ]
    ]
    archive = FileRef("XLON-pre-2026-01-05.csv.gz", "key", "2026-01-05", None)
    client = Mock()
    client.catalogue.side_effect = [
        {feed.title: [old, yesterday, today, archive]},
        {feed.title: [new, new, old, yesterday, today, archive]},
        {feed.title: [old, yesterday, today]},
    ]
    conn = MagicMock()
    cur = conn.cursor.return_value.__enter__.return_value
    cur.execute.return_value = [(feed.id, ref.name) for ref in (old, yesterday, today)]
    after = ("", "")
    for expected in [[yesterday], [new, today], [yesterday]]:
        todo, after = collect.discover(conn, client, settings, date(2026, 1, 6), after)
        assert todo == [(feed, ref) for ref in expected]


def test_discovery_counts_daily_archives_and_leaves_them_out(caplog):
    feed = BY_ID["lse-pre"]
    settings = replace(load(ROOT / "examples" / "minimal.toml", {}), feeds=(feed,), rechecks_per_round=0)
    minutes = [FileRef(f"XLON-pre-2026-01-06T10_0{m}.csv", "key", "2026-01-06", f"10:0{m}") for m in (0, 1)]
    archives = [FileRef(f"XLON-pre-2026-01-0{d}.csv.gz", "key", f"2026-01-0{d}", None) for d in (5, 6)]
    client = Mock()
    client.catalogue.return_value = {feed.title: [archives[0], *minutes, archives[1]]}
    conn = MagicMock()
    conn.cursor.return_value.__enter__.return_value.execute.return_value = []
    with caplog.at_level("DEBUG", logger="markets_core.collect"):
        todo, _ = collect.discover(conn, client, settings, date(2026, 1, 6), ("", ""))
    assert todo == [(feed, ref) for ref in minutes]
    assert "archives_listed=2" in caplog.text


def test_only_a_daily_archive_name_is_left_out_of_discovery(caplog):
    """A compressed file that is not `<MIC>-<pre|post>-<day>.csv.gz` is taken in (and refused
    visibly) rather than set aside as an archive."""
    feed = BY_ID["lse-pre"]
    settings = replace(load(ROOT / "examples" / "minimal.toml", {}), feeds=(feed,), rechecks_per_round=0)
    archive = FileRef("XLON-pre-2026-01-05.csv.gz", "key", "2026-01-05", None)
    others = [
        FileRef("XLON-pre-2026-01-05T10_01.csv.gz", "key", "2026-01-05", "10:01"),
        FileRef("notes.gz", "key", "2026-01-05", None),
        FileRef("XLON-pre-2026-02-30.csv.gz", "key", "2026-01-05", None),
    ]
    client = Mock()
    client.catalogue.return_value = {feed.title: [archive, *others]}
    conn = MagicMock()
    conn.cursor.return_value.__enter__.return_value.execute.return_value = []
    with caplog.at_level("DEBUG", logger="markets_core.collect"):
        todo, _ = collect.discover(conn, client, settings, date(2026, 1, 6), ("", ""))
    assert {ref.name for _, ref in todo} == {ref.name for ref in others}
    assert "archives_listed=1" in caplog.text


def test_rechecks_resume_across_feeds_after_restart(tmp_path, monkeypatch):
    feeds = (BY_ID["lse-pre"], BY_ID["trq-uk-pre"])
    settings = replace(
        load(ROOT / "examples" / "minimal.toml", {}),
        originals_dir=tmp_path,
        feeds=feeds,
        rechecks_per_round=1,
    )
    day = datetime.now(UTC).date().isoformat()
    refs = [FileRef(f"{mic}-pre-{day}T10_00.csv", "key", day, "10:00") for mic in ("XLON", "TRQX")]
    items = list(zip(feeds, refs, strict=True))
    client = Mock()
    client.catalogue.return_value = {feed.title: [ref] for feed, ref in items}
    monkeypatch.setattr(collect.dmd, "http_client", Mock())
    monkeypatch.setattr(collect, "Client", Mock(return_value=client))
    conn = MagicMock()
    cur = conn.cursor.return_value.__enter__.return_value
    cur.execute.return_value = [(feed.id, ref.name) for feed, ref in items]
    monkeypatch.setattr(collect.db, "connect", lambda url: nullcontext(conn))
    monkeypatch.setattr(collect, "refresh_logged", Mock())
    take = Mock(side_effect=[collect.DownloadError("failed"), False, False])
    monkeypatch.setattr(collect, "take", take)

    for feed, ref in [*items, items[0]]:
        stop = Mock()
        stop.is_set.side_effect = [False, True]
        collect.files_loop(settings, stop)
        take.assert_called_once_with(settings, client, feed, ref)
        take.reset_mock()


def test_invalid_recheck_position_warns_and_starts_over(tmp_path, caplog):
    path = tmp_path / ".recheck.json"
    path.write_text('["lse-pre", 1]')
    assert collect._resume(path) == ("", "")
    assert "cannot resume rechecks" in caplog.text


def test_failed_position_write_preserves_the_previous_round(tmp_path, monkeypatch):
    path = tmp_path / ".recheck.json"
    previous = ("lse-pre", "minute.csv")
    collect._save_position(path, previous)

    def fail(fd):
        raise OSError("sync failed")

    monkeypatch.setattr(collect.os, "fsync", fail)
    with pytest.raises(OSError, match="sync failed"):
        collect._save_position(path, ("lse-post", "minute.csv"))
    assert collect._resume(path) == previous
    assert list(tmp_path.iterdir()) == [path]


def test_recheck_position_never_follows_a_symlink(tmp_path, caplog):
    target = tmp_path / "other"
    target.write_text('["lse-pre", "minute.csv"]')
    path = tmp_path / ".recheck.json"
    path.symlink_to(target)
    assert collect._resume(path) == ("", "")
    assert "cannot resume rechecks" in caplog.text
    with pytest.raises(OSError, match="symbolic link"):
        collect._save_position(path, ("lse-post", "minute.csv"))
    assert path.is_symlink() and target.read_text() == '["lse-pre", "minute.csv"]'


def test_an_archive_lands_compressed_before_any_attempt_to_load_it(tmp_path, monkeypatch):
    settings = replace(load(ROOT / "examples" / "minimal.toml", {}), originals_dir=tmp_path)
    feed = BY_ID["lse-pre"]
    ref = FileRef("XLON-pre-2026-01-05.csv.gz", "key", "2026-01-05", None)
    content = gzip.compress(b"header\n")
    client = Mock()
    client.content.return_value = content

    def unavailable(url):
        assert (tmp_path / feed.id / ref.date / ref.name).read_bytes() == content
        raise RuntimeError("offline")

    monkeypatch.setattr(collect.db, "connect", unavailable)
    with pytest.raises(RuntimeError, match="offline"):
        collect.take(settings, client, feed, ref)
