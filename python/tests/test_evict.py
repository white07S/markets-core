"""Eviction against the store's own schema, the fake S3 store and the archive as `markets-archive`
publishes it, with the store and fixtures of test_archive.py. `markets-evict` logs in as the
`markets_evict` role. MARKETS_TEST_DATABASE_URL as there: unset, these tests are skipped; set, a
server that cannot be reached is a failure.
"""

import json
import threading
import time
from datetime import UTC, date, datetime, timedelta

import psycopg
import pytest
import test_archive
from fake_s3 import Object
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from test_archive import BUCKET, DAY_NS, JAN_5, NOW, SECRETS, add_batch, admin, store, three_batches

from markets_core import archive, evict, lake
from markets_core.settings import load

# The store and the fake S3 store of the archive's tests.
store_url = test_archive.store_url
s3 = test_archive.s3

# Batch 3 (7 January) is released by the run of the 8th.
LATER = NOW + timedelta(days=1)
JAN = {n: (date(2026, 1, n) - date(1970, 1, 1)).days for n in (4, 5, 6, 7, 8)}


def configured(tmp_path, store_url, s3, lock_timeout_seconds=5):
    parts = conninfo_to_dict(store_url)
    password = parts.pop("password", None)
    env = SECRETS | ({"ARCHIVE_TEST_PASSWORD": password} if password else {})
    url = make_conninfo(**parts)
    path = tmp_path / "markets.toml"
    path.write_text(
        f"[database]\nurl = '{url}'\n"
        + ("password_env = 'ARCHIVE_TEST_PASSWORD'\n" if password else "")
        + f"[s3]\nbucket = '{BUCKET}'\nendpoint = '{s3.endpoint}'\nregion = 'us-east-1'\n"
        "access_key_id_env = 'S3_ACCESS_KEY_ID'\nsecret_access_key_env = 'S3_SECRET_ACCESS_KEY'\n"
        "[archive]\nwork_dir = 'work'\nduckdb_threads = 1\nduckdb_memory_mib = 256\n"
        # The eviction role, and nothing more.
        f"[evict]\nurl = {json.dumps(make_conninfo(url, options='-c role=markets_evict'))}\n"
        + ("password_env = 'ARCHIVE_TEST_PASSWORD'\n" if password else "")
        + f"keep_days = 1\nlock_timeout_seconds = {lock_timeout_seconds}\n"
    )
    return load(path, env)


@pytest.fixture
def settings(tmp_path, store_url, s3, monkeypatch):
    monkeypatch.setattr("time.sleep", lambda seconds: None)
    return configured(tmp_path, store_url, s3)


def rows(settings) -> dict[str, list[tuple[int, int]]]:
    """Every event row left in the store: (batch, line) per table."""
    with store(settings) as c:
        return {
            t.name: c.execute(f"SELECT batch_id, line FROM market.{t.name} ORDER BY 1, 2").fetchall()
            for t in lake.TABLES
        }


def evictions(settings) -> list[tuple]:
    with store(settings) as c:
        return c.execute(
            "SELECT day, through_batch, quote_rows, trade_rows, late_rows FROM ingestion.evictions ORDER BY 1, 2"
        ).fetchall()


def test_the_dry_run_lists_what_would_go_and_why_and_drops_nothing(settings):
    three_batches(settings)
    archive.run(settings, NOW)
    before = rows(settings)
    said = []
    outcomes = evict.run(settings, LATER, dry_run=True, report=lambda o: said.extend(o.lines()))
    assert [(o.day, o.action) for o in outcomes] == [(JAN[5], "would evict"), (JAN[6], "would evict")]
    assert [o.rows for o in outcomes] == [
        {"quote_events": 3, "trade_reports": 1, "late_events": 0},
        {"quote_events": 0, "trade_reports": 2, "late_events": 1},
    ]
    assert rows(settings) == before and evictions(settings) == []
    text = "\n".join(said)
    assert "2026-01-05: would evict 3 quote_events, 1 trade_reports, 0 late_events rows" in text
    assert "safe: B is batch 2" in text
    assert "late_events: 1 rows of batches 1-2 in release 000000000001-000000000002, archive/data/" in text


def test_only_released_and_verified_days_are_evicted(settings):
    three_batches(settings)
    # Nothing is released: no day is a candidate, and a day asked for is kept.
    assert evict.run(settings, LATER) == []
    [kept] = evict.run(settings, LATER, day=date(2026, 1, 5))
    assert (kept.action, kept.reason) == ("kept", "no release is verified yet (B is empty)")
    # Today and the days kept are refused outright.
    with pytest.raises(archive.Refused, match="within evict.keep_days"):
        evict.run(settings, LATER, day=date(2026, 1, 8))

    archive.run(settings, NOW)
    before = rows(settings)
    outcomes = evict.run(settings, LATER)
    assert [(o.day, o.action) for o in outcomes] == [(JAN[5], "evicted"), (JAN[6], "evicted")]
    assert evictions(settings) == [(JAN[5], 2, 3, 1, 0), (JAN[6], 2, 0, 2, 1)]
    # Only batch 3's quote of 7 January is left: it is in no release yet.
    assert rows(settings) == {"quote_events": [(3, 1)], "trade_reports": [], "late_events": []}
    assert sum(len(v) for v in before.values()) == 8
    [kept] = evict.run(settings, LATER, day=date(2026, 1, 7))
    assert kept.action == "kept" and "rows of batch 3, after B (batch 2)" in kept.reason
    assert rows(settings)["quote_events"] == [(3, 1)]

    # Once released, it goes too; the releases' catalog can still be restored and verified.
    assert archive.run(settings, LATER) == archive.Release(3, 3)
    assert [(o.day, o.action) for o in evict.run(settings, LATER + timedelta(days=1))] == [
        (JAN[7], "evicted")
    ]
    assert rows(settings) == {"quote_events": [], "trade_reports": [], "late_events": []}
    with store(settings) as c:
        c.execute("DROP SCHEMA lake CASCADE")
    archive.restore_catalog(settings, "000000000003-000000000003")
    # A correction to an evicted day comes back to the store and is archived as usual.
    with store(settings) as c:
        series = c.execute("SELECT min(series_id) FROM ref.event_series").fetchone()[0]
        add_batch(c, 4, JAN_5 + 4 * DAY_NS, trades=[(series, JAN_5 + 9, "98", [], None)])
    assert archive.run(settings, LATER + timedelta(days=2)) == archive.Release(4, 4)
    [again] = evict.run(settings, LATER + timedelta(days=2))
    assert (again.day, again.action, again.rows["trade_reports"]) == (JAN[5], "evicted", 1)
    assert (JAN[5], 4, 0, 1, 0) in evictions(settings)


def test_a_release_whose_verification_fails_later_blocks_eviction(settings, s3):
    three_batches(settings)
    archive.run(settings, NOW)
    before = rows(settings)
    [key] = [k for k in s3.store.objects if k.startswith("archive/data/quote_events/2026-01-05/")]
    original = s3.store.objects[key]

    # The object's bytes change (its metadata still claims the old digest).
    s3.store.objects[key] = Object(original.body[:-1] + bytes([original.body[-1] ^ 1]), original.metadata)
    for dry_run in (True, False):
        with pytest.raises(archive.Refused, match="2026-01-05: .*SHA-256"):
            evict.run(settings, LATER, dry_run=dry_run)
    # The object is gone.
    del s3.store.objects[key]
    with pytest.raises(archive.Refused, match="could not be verified"):
        evict.run(settings, LATER)
    s3.store.objects[key] = original
    # The store's rows no longer match the release (as after restoring another history).
    with store(settings) as c:
        c.execute("UPDATE market.quote_events SET bid = '1' WHERE batch_id = 2")
    with pytest.raises(archive.Refused, match="differs from the store's rows"):
        evict.run(settings, LATER)
    assert rows(settings) == before and evictions(settings) == []


def test_releases_not_yet_recorded_in_the_store_block_eviction_until_back_filled(settings):
    three_batches(settings)
    archive.run(settings, NOW)
    with store(settings) as c:
        c.execute("DELETE FROM ingestion.release_files")
        c.execute("DELETE FROM ingestion.releases")
    before = rows(settings)
    with pytest.raises(archive.Refused, match="back-fill"):
        evict.run(settings, LATER, day=date(2026, 1, 5))
    assert rows(settings) == before
    # markets-archive records them, verified against the rows still in the store.
    archive.run(settings, NOW)
    assert [o.action for o in evict.run(settings, LATER)] == ["evicted", "evicted"]


def backend_waiting(application_name: str) -> int | None:
    with admin() as c:
        row = c.execute(
            "SELECT pid FROM pg_stat_activity WHERE application_name = %s AND wait_event_type = 'Lock'",
            [application_name],
        ).fetchone()
    return row[0] if row else None


def test_a_crash_mid_eviction_leaves_the_day_whole(tmp_path, store_url, s3):
    """The eviction's session is ended after the day's chunks are dropped, before the eviction is
    recorded and committed: the day is whole again, and the next run evicts it."""
    settings = configured(tmp_path, store_url, s3, lock_timeout_seconds=60)
    three_batches(settings)
    archive.run(settings, NOW)
    before = rows(settings)
    failed = []

    def evicting():
        try:
            evict.run(settings, LATER, day=date(2026, 1, 5))
        except psycopg.Error as error:  # the session's end, as the run sees it
            failed.append(error)

    with store(settings) as holder, holder.transaction():
        # Recording the eviction waits here, after the drop, in the eviction's transaction.
        holder.execute("LOCK TABLE ingestion.evictions IN EXCLUSIVE MODE")
        thread = threading.Thread(target=evicting)
        thread.start()
        for _ in range(300):
            pid = backend_waiting(evict.APPLICATION_NAME)
            if pid:
                break
            time.sleep(0.1)
        assert pid, "the eviction reached the lock"
        with admin() as c:
            c.execute("SELECT pg_terminate_backend(%s)", [pid])
        thread.join(30)
    assert failed and isinstance(failed[0], psycopg.OperationalError), failed
    assert rows(settings) == before and evictions(settings) == []
    assert [o.action for o in evict.run(settings, LATER)] == ["evicted", "evicted"]


def test_an_open_reader_holds_the_drop_back(tmp_path, store_url, s3):
    """A reader of the recent store locks the release head first (market_store::recent): until it
    ends, the eviction waits, and gives up after evict.lock_timeout_seconds."""
    settings = configured(tmp_path, store_url, s3, lock_timeout_seconds=1)
    three_batches(settings)
    archive.run(settings, NOW)
    before = rows(settings)
    with store(settings) as reader, reader.transaction():
        reader.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        reader.execute("LOCK TABLE ingestion.heads IN ACCESS SHARE MODE")
        [kept] = evict.run(settings, LATER, day=date(2026, 1, 5))
    assert kept.action == "kept" and "evict.lock_timeout_seconds (1s)" in kept.reason
    assert rows(settings) == before
    assert evict.run(settings, LATER, day=date(2026, 1, 5))[0].action == "evicted"


def test_the_day_bounds_are_utc_days():
    assert evict._iso(JAN[5]) == "2026-01-05"
    assert evict._day_number(date(2026, 1, 5)) == JAN[5]
    assert lake.day_bounds(JAN[5])[0] == datetime(2026, 1, 5, tzinfo=UTC)
