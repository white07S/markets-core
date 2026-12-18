import gzip
import threading
from dataclasses import replace
from datetime import date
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
