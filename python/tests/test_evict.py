"""Eviction against the store's own schema, the fake S3 store and the archive as `markets-archive`
publishes it, with the store and fixtures of test_archive.py. `markets-evict` logs in as the
`markets_evict` role. MARKETS_TEST_DATABASE_URL as there: unset, these tests are skipped; set, a
server that cannot be reached is a failure.
"""

import hashlib
import json
import logging
import sys
import threading
import time
from datetime import UTC, date, datetime, timedelta

import psycopg
import pytest
import test_archive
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


def configured(
    tmp_path, store_url, s3, lock_timeout_seconds=5, role="markets_evict", retain="retain_days = 30\n"
):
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
        + retain
        +
        # The eviction role, and nothing more.
        f"[evict]\nurl = {json.dumps(make_conninfo(url, options=f'-c role={role}') if role else url)}\n"
        + ("password_env = 'ARCHIVE_TEST_PASSWORD'\n" if password else "")
        + f"keep_days = 1\noverlap_days = 1\nlock_timeout_seconds = {lock_timeout_seconds}\n"
    )
    return load(path, env)


@pytest.fixture
def settings(tmp_path, store_url, s3, monkeypatch):
    monkeypatch.setattr("time.sleep", lambda seconds: None)
    return configured(tmp_path, store_url, s3)


def publish(settings, now, **kwargs):
    """markets-archive's run, after which every release recorded is made older than the overlap
    period (`evict.overlap_days`, a day here) by the store's clock."""
    release = archive.run(settings, now, **kwargs)
    with store(settings) as c:
        c.execute("UPDATE ingestion.releases SET recorded_ns = recorded_ns - 2 * %s", [DAY_NS])
    return release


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
    publish(settings, NOW)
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

    publish(settings, NOW)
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
    assert publish(settings, LATER) == archive.Release(3, 3)
    assert [(o.day, o.action) for o in evict.run(settings, LATER + timedelta(days=1))] == [
        (JAN[7], "evicted")
    ]
    assert rows(settings) == {"quote_events": [], "trade_reports": [], "late_events": []}
    with store(settings) as c:
        c.execute("DROP SCHEMA lake CASCADE")
    archive.restore_catalog(settings, "000000000003-000000000003")
    # Rows that land on an evicted day again, once a release holds them, go too. (The projector
    # stops on a correction to an evicted day until the day is restored, as tested below: these
    # are written straight into the store, Q included.)
    with store(settings) as c:
        series = c.execute("SELECT min(series_id) FROM ref.event_series").fetchone()[0]
        add_batch(c, 4, JAN_5 + 4 * DAY_NS, trades=[(series, JAN_5 + 9, "98", [], None)])
    assert publish(settings, LATER + timedelta(days=2)) == archive.Release(4, 4)
    [again] = evict.run(settings, LATER + timedelta(days=2))
    assert (again.day, again.action, again.rows["trade_reports"]) == (JAN[5], "evicted", 1)
    assert (JAN[5], 4, 0, 1, 0) in evictions(settings)


def test_a_release_whose_verification_fails_later_blocks_eviction(settings, s3):
    three_batches(settings)
    publish(settings, NOW)
    before = rows(settings)
    [key] = [k for k in s3.store.objects if k.startswith("archive/data/quote_events/2026-01-05/")]
    recorded = s3.store.objects[key]
    original = recorded.body

    # The retained version's bytes change (its metadata still claims the old digest).
    recorded.body = original[:-1] + bytes([original[-1] ^ 1])
    for dry_run in (True, False):
        with pytest.raises(archive.Refused, match="2026-01-05: .*SHA-256"):
            evict.run(settings, LATER, dry_run=dry_run)
    # The object is gone.
    del s3.store.versions[recorded.version_id]
    with pytest.raises(archive.Refused, match="could not be verified"):
        evict.run(settings, LATER)
    recorded.body = original
    s3.store.versions[recorded.version_id] = (key, recorded)
    # The store's rows no longer match the release (as after restoring another history).
    with store(settings) as c:
        c.execute("UPDATE market.quote_events SET bid = '1' WHERE batch_id = 2")
    with pytest.raises(archive.Refused, match="differs from the store's rows"):
        evict.run(settings, LATER)
    assert rows(settings) == before and evictions(settings) == []


def test_releases_not_yet_recorded_in_the_store_block_eviction_until_back_filled(settings):
    three_batches(settings)
    publish(settings, NOW)
    with store(settings) as c:
        c.execute("DELETE FROM ingestion.catalog_backups")
        c.execute("DELETE FROM ingestion.release_files")
        c.execute("DELETE FROM ingestion.releases")
    before = rows(settings)
    with pytest.raises(archive.Refused, match="back-fill"):
        evict.run(settings, LATER, day=date(2026, 1, 5))
    assert rows(settings) == before
    # markets-archive records them, verified against the rows still in the store.
    publish(settings, NOW)
    assert [o.action for o in evict.run(settings, LATER)] == ["evicted", "evicted"]


def backend_waiting(settings, relation: str) -> int | None:
    """The eviction's backend, if it waits for a lock on `relation`."""
    with store(settings) as c:
        row = c.execute(
            "SELECT a.pid FROM pg_stat_activity a JOIN pg_locks l ON l.pid = a.pid AND NOT l.granted"
            " WHERE a.application_name = %s AND l.relation = %s::regclass",
            [evict.APPLICATION_NAME, relation],
        ).fetchone()
    return row[0] if row else None


def wait_for(settings, relation: str) -> int:
    for _ in range(300):
        pid = backend_waiting(settings, relation)
        if pid:
            return pid
        time.sleep(0.1)
    raise AssertionError(f"the eviction never waited for {relation}")


def test_a_crash_mid_eviction_leaves_the_day_whole(tmp_path, store_url, s3):
    """The eviction's session is ended after the day's chunks are dropped, before the eviction is
    recorded and committed: the day is whole again, and the next run evicts it."""
    settings = configured(tmp_path, store_url, s3, lock_timeout_seconds=60)
    three_batches(settings)
    publish(settings, NOW)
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
        # Only that INSERT waits for this table: the day's chunks are dropped by then.
        pid = wait_for(settings, "ingestion.evictions")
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
    publish(settings, NOW)
    before = rows(settings)
    with store(settings) as reader, reader.transaction():
        reader.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        reader.execute("LOCK TABLE ingestion.heads IN ACCESS SHARE MODE")
        [kept] = evict.run(settings, LATER, day=date(2026, 1, 5))
        # A dry run meets the same lock, and says the same.
        [dry] = evict.run(settings, LATER, day=date(2026, 1, 5), dry_run=True)
    assert kept.action == "kept" and "evict.lock_timeout_seconds (1s)" in kept.reason
    assert (dry.action, dry.reason) == (kept.action, kept.reason)
    assert rows(settings) == before
    assert evict.run(settings, LATER, day=date(2026, 1, 5))[0].action == "evicted"


def test_the_day_bounds_are_utc_days():
    assert evict._iso(JAN[5]) == "2026-01-05"
    assert evict._day_number(date(2026, 1, 5)) == JAN[5]
    assert lake.day_bounds(JAN[5])[0] == datetime(2026, 1, 5, tzinfo=UTC)


# Review of the first version: each case below failed before its fix.


def series_of(settings) -> int:
    with store(settings) as c:
        return c.execute("SELECT min(series_id) FROM ref.event_series").fetchone()[0]


def test_a_correction_committed_while_the_drop_waits_for_its_lock_is_kept(tmp_path, store_url, s3):
    """A writer takes in a correction to the day and holds the release head; the eviction waits
    for it. Once it commits, the eviction must see the correction, even when the login's default
    isolation is REPEATABLE READ (whose snapshot would predate the lock)."""
    settings = configured(tmp_path, store_url, s3, lock_timeout_seconds=60)
    three_batches(settings)
    publish(settings, NOW)
    with store(settings) as c:
        c.execute(
            f"ALTER DATABASE {test_archive.DATABASE} SET default_transaction_isolation = 'repeatable read'"
        )
    series = series_of(settings)
    outcomes = []
    with store(settings) as writer:
        with writer.transaction():
            add_batch(writer, 4, JAN_5 + 3 * DAY_NS, quotes=[(series, JAN_5 + 3, "5", "1")])
            thread = threading.Thread(
                target=lambda: outcomes.extend(evict.run(settings, LATER, day=date(2026, 1, 5)))
            )
            thread.start()
            wait_for(settings, "ingestion.heads")
        thread.join(60)
    [kept] = outcomes
    assert kept.action == "kept" and "rows of batch 4, after B (batch 2)" in kept.reason, kept
    assert (4, 1) in rows(settings)["quote_events"] and evictions(settings) == []


def recorded_versions(settings) -> dict[str, tuple[str, str, int]]:
    with store(settings) as c:
        rows = c.execute(
            "SELECT object_key, version_id, lock_mode, retained_until_ns FROM ingestion.release_files"
        ).fetchall()
    return {key: (version, mode, until) for key, version, mode, until in rows}


def test_without_a_retained_version_a_day_is_kept_dry_run_or_not(settings, s3):
    """A bucket without Object Lock: the archive cannot retain its files, so no day is evicted,
    and a dry run says the same as a real run rather than invent a retention."""
    three_batches(settings)
    s3.store.object_lock = False
    with pytest.raises(archive.Refused, match="Object Lock"):
        publish(settings, NOW)
    before = rows(settings)
    assert set(recorded_versions(settings).values()) == {(None, None, None)}
    real = [(o.day, o.action, o.reason) for o in evict.run(settings, LATER)]
    dry = [(o.day, o.action, o.reason) for o in evict.run(settings, LATER, dry_run=True)]
    assert real == dry and [action for _, action, _ in real] == ["kept", "kept"]
    assert "no version recorded under Object Lock retention" in real[0][2]
    assert rows(settings) == before and evictions(settings) == []


def test_the_archive_retains_the_version_it_verified_and_eviction_reads_that_one(settings, s3):
    three_batches(settings)
    publish(settings, NOW)
    versions = recorded_versions(settings)
    soon = datetime.now(UTC) + timedelta(days=29)
    for key, (version, mode, until) in versions.items():
        obj = s3.store.get(key, version)
        assert obj is not None and obj.lock_mode == mode == "GOVERNANCE" and obj.retain_until > soon
        assert until == int(obj.retain_until.timestamp()) * 1_000_000_000
        # The retained version cannot be deleted; deleting the key only hides it.
        assert not s3.store.delete(key, version)
    # A newer, damaged version is put above the retained one: eviction reads the retained one.
    [quotes] = [k for k in versions if k.startswith("archive/data/quote_events/2026-01-05/")]
    bucket = evict.Bucket(settings.s3)
    bucket.client.put_object(
        Bucket=BUCKET, Key=quotes, Body=b"not the release", Metadata={"sha256": "0" * 64}
    )
    assert [o.action for o in evict.run(settings, LATER)] == ["evicted", "evicted"]
    # Had the retained version itself been damaged, nothing would have gone.
    assert s3.store.get(quotes, versions[quotes][0]).body != b"not the release"


def test_a_retained_version_whose_bytes_changed_blocks_eviction(settings, s3):
    """Verification and retention are of the same version: when the retained version is not the
    release's bytes, a correct newer version above it does not let the day go."""
    three_batches(settings)
    publish(settings, NOW)
    versions = recorded_versions(settings)
    [quotes] = [k for k in versions if k.startswith("archive/data/quote_events/2026-01-05/")]
    retained = s3.store.get(quotes, versions[quotes][0])
    good = retained.body
    retained.body = good[:-1] + bytes([good[-1] ^ 1])
    bucket = evict.Bucket(settings.s3)
    bucket.client.put_object(Bucket=BUCKET, Key=quotes, Body=good, Metadata=retained.metadata)
    before = rows(settings)
    with pytest.raises(archive.Refused, match="SHA-256"):
        evict.run(settings, LATER)
    assert rows(settings) == before and evictions(settings) == []


def test_compliance_is_applied_over_an_existing_governance_retention(tmp_path, store_url, s3):
    """Files already under governance for longer than asked: with compliance configured, the
    archive turns them to compliance, keeping the longer end, and eviction requires it."""
    longer = configured(tmp_path, store_url, s3, retain="retain_days = 60\n")
    three_batches(longer)
    publish(longer, NOW)
    first = recorded_versions(longer)
    with store(longer) as c:
        c.execute(
            "UPDATE ingestion.release_files SET version_id = NULL, lock_mode = NULL, retained_until_ns = NULL"
        )
    strict = configured(tmp_path, store_url, s3, retain="retain_days = 30\nretention_mode = 'compliance'\n")
    publish(strict, NOW)
    second = recorded_versions(strict)
    for key, (version, mode, until) in second.items():
        assert (version, mode) == (first[key][0], "COMPLIANCE") and until >= first[key][2], key
        assert s3.store.get(key, version).lock_mode == "COMPLIANCE"
    # A version that S3 says is under another mode than recorded is not relied on.
    [quotes] = [k for k in second if k.startswith("archive/data/quote_events/2026-01-05/")]
    s3.store.get(quotes, second[quotes][0]).lock_mode = "GOVERNANCE"
    with pytest.raises(archive.Refused, match="COMPLIANCE retention"):
        evict.run(strict, LATER)
    assert evictions(strict) == []


def test_only_the_eviction_role_may_evict(tmp_path, store_url, s3):
    settings = configured(tmp_path, store_url, s3, role=None)  # the store's owner, a superuser
    three_batches(settings)
    publish(settings, NOW)
    before = rows(settings)
    with pytest.raises(archive.Refused, match="markets_evict role only"):
        evict.run(settings, LATER)
    assert rows(settings) == before and evictions(settings) == []


def test_a_dry_run_sees_what_the_drop_would(settings, monkeypatch):
    """A correction to the day is committed while the files are verified: the dry run says the
    day is kept, as the real run would."""
    three_batches(settings)
    publish(settings, NOW)
    series = series_of(settings)
    verify = evict._verify

    def verify_then_correct(*args):
        verified = verify(*args)
        with store(settings) as c:
            add_batch(c, 4, JAN_5 + 3 * DAY_NS, quotes=[(series, JAN_5 + 3, "5", "1")])
        return verified

    monkeypatch.setattr(evict, "_verify", verify_then_correct)
    [dry] = evict.run(settings, LATER, day=date(2026, 1, 5), dry_run=True)
    assert dry.action == "kept" and "rows of batch 4, after B (batch 2)" in dry.reason, dry
    assert evictions(settings) == []


def test_the_report_never_shows_a_credential(tmp_path, monkeypatch, capsys):
    path = tmp_path / "markets.toml"
    path.write_text(
        "[database]\nurl = 'postgresql:///m'\n"
        f"[s3]\nbucket = '{BUCKET}'\nendpoint = 'https://storage.example.com'\nregion = 'us-east-1'\n"
        "access_key_id_env = 'S3_ACCESS_KEY_ID'\nsecret_access_key_env = 'S3_SECRET_ACCESS_KEY'\n"
        "[archive]\n[evict]\nkeep_days = 1\n"
    )
    monkeypatch.setenv("MARKETS_CONFIG", str(path))
    for name, value in SECRETS.items():
        monkeypatch.setenv(name, value)
    monkeypatch.setattr(evict, "limit_memory", lambda archive: None)
    access_key = SECRETS["S3_ACCESS_KEY_ID"]

    def failing_run(settings, now, *, dry_run, day, report):
        # An S3 error that quotes the access key, as some stores do.
        report(evict.Outcome(JAN[5], "failed", f"InvalidAccessKeyId: {access_key} is not known"))
        raise archive.Refused(f"2026-01-05: InvalidAccessKeyId: {access_key} is not known")

    monkeypatch.setattr(evict, "run", failing_run)
    monkeypatch.setattr("sys.argv", ["markets-evict"])
    # main() sets up logging for the process: leave it as it was.
    monkeypatch.setattr("sys.excepthook", sys.excepthook)
    monkeypatch.setattr("threading.excepthook", threading.excepthook)
    root = logging.getLogger()
    handlers, level = root.handlers[:], root.level
    try:
        with pytest.raises(SystemExit):
            evict.main()
    finally:
        root.handlers[:] = handlers
        root.setLevel(level)
    out, err = capsys.readouterr()
    assert "InvalidAccessKeyId" in out and access_key not in out + err


# Eviction's preconditions (overlap, catalog backup, open defects) and the way back (restore).


def day_rows(settings, day: int) -> dict[str, dict[int, tuple[int, int]]]:
    """Every row of the UTC day in the store, as rows and their digest per series and table, of
    every batch: what a restore must bring back exactly."""
    start, end = lake.day_bounds(day)
    with store(settings) as c:
        return {
            t.name: {
                series: (n, int(digest))
                for series, n, digest in c.execute(
                    lake.postgres_digest_query(t), {"first": 1, "last": 10**9, "start": start, "end": end}
                ).fetchall()
            }
            for t in lake.TABLES
        }


def test_a_day_stays_until_its_releases_have_been_verified_for_the_overlap_period(settings):
    three_batches(settings)
    archive.run(settings, NOW)  # recorded just now, by the store's clock
    before = rows(settings)
    real = [(o.day, o.action, o.reason) for o in evict.run(settings, LATER)]
    dry = [(o.day, o.action, o.reason) for o in evict.run(settings, LATER, dry_run=True)]
    assert real == dry and [a for _, a, _ in real] == ["kept", "kept"]
    assert (
        "release 000000000001-000000000002, which holds rows of the day, was verified less than the"
        in real[0][2]
    )
    assert rows(settings) == before and evictions(settings) == []
    with store(settings) as c:
        c.execute("UPDATE ingestion.releases SET recorded_ns = recorded_ns - 2 * %s", [DAY_NS])
    assert [o.action for o in evict.run(settings, LATER)] == ["evicted", "evicted"]


def test_without_a_catalog_backup_that_checks_out_no_day_goes(settings, s3):
    three_batches(settings)
    publish(settings, NOW)
    with store(settings) as c:
        [(key, sha256)] = c.execute(
            "SELECT manifest_key, manifest_sha256 FROM ingestion.catalog_backups WHERE last_batch = 2"
        ).fetchall()
    # The backup the store records is the one markets-archive uploaded for the release B names.
    assert key.startswith("archive/catalog/000000000001-000000000002/") and key.endswith("/manifest.json")
    assert hashlib.sha256(s3.store.objects[key].body).hexdigest() == sha256
    before = rows(settings)

    # A file the manifest lists is damaged: the run stops.
    table = next(
        k for k in sorted(s3.store.objects) if k.startswith(key.removesuffix("manifest.json")) and k != key
    )
    good = s3.store.objects[table].body
    s3.store.objects[table].body = good + b"x"
    for dry_run in (True, False):
        with pytest.raises(
            archive.Refused, match="catalog backup of release 000000000001-000000000002 .* does not check out"
        ):
            evict.run(settings, LATER, dry_run=dry_run)
    s3.store.objects[table].body = good
    # The store records another manifest than the one in S3.
    with store(settings) as c:
        c.execute("UPDATE ingestion.catalog_backups SET manifest_sha256 = %s", ["0" * 64])
    with pytest.raises(archive.Refused, match="is not the manifest the store recorded"):
        evict.run(settings, LATER)
    # None is recorded: every day stays, and the store refuses the drop itself.
    with store(settings) as c:
        c.execute("DELETE FROM ingestion.catalog_backups")
    kept = evict.run(settings, LATER)
    assert [o.action for o in kept] == ["kept", "kept"]
    assert "no catalog backup of release 000000000001-000000000002, which B names" in kept[0].reason
    monkeypatched = evict._backup_hold
    try:
        evict._backup_hold = lambda pg, bucket: None
        [held] = evict.run(settings, LATER, day=date(2026, 1, 5))
    finally:
        evict._backup_hold = monkeypatched
    assert held.action == "kept" and "no catalog backup of the release B names (batch 2)" in held.reason
    assert rows(settings) == before and evictions(settings) == []
    # The next archive run records the backup it finds in S3 again.
    publish(settings, NOW)
    assert [o.action for o in evict.run(settings, LATER)] == ["evicted", "evicted"]


@pytest.mark.parametrize(
    "defect, says, resolve, both",
    [
        (
            (
                "INSERT INTO ingestion.unresolved_identifiers (file_version_id, line, reason)"
                " SELECT file_version_id, 1, 'no_candidate' FROM ingestion.batches WHERE batch_id = 1"
            ),
            "has an unresolved identifier on a row of the day",
            "UPDATE ingestion.unresolved_identifiers SET resolved_ns = 1",
            False,
        ),
        (
            # A newer version of batch 1's logical file waits for its review.
            (
                "INSERT INTO ingestion.file_versions (feed_id, logical_name, sha256, header, received_ns,"
                " available_ns, availability) SELECT feed_id, logical_name, sha256('newer'), header, received_ns + 1,"
                " available_ns, availability FROM ingestion.file_versions WHERE file_version_id ="
                " (SELECT file_version_id FROM ingestion.batches WHERE batch_id = 1);"
                " INSERT INTO market.uncounted_versions SELECT max(file_version_id), 'held', 2 FROM ingestion.file_versions"
            ),
            "is held for review, and its logical file has rows on the day",
            "DELETE FROM market.uncounted_versions",
            True,  # batch 1's file has a trade on 6 January too
        ),
        (
            (
                "INSERT INTO ingestion.feed_coverage (feed_id, starts_at, ends_at, status)"
                " VALUES ('example-feed', '2026-01-05 09:00 UTC', '2026-01-05 10:00 UTC', 'gap')"
            ),
            "the coverage of feed example-feed from 2026-01-05 09:00:00 is gap",
            "UPDATE ingestion.feed_coverage SET status = 'seen'",
            False,
        ),
    ],
)
def test_an_open_reconciliation_defect_keeps_its_day(settings, defect, says, resolve, both):
    three_batches(settings)
    publish(settings, NOW)
    with store(settings) as c:
        c.execute(defect)
    before = rows(settings)
    real = evict.run(settings, LATER, day=date(2026, 1, 5))
    dry = evict.run(settings, LATER, day=date(2026, 1, 5), dry_run=True)
    assert [(o.action, o.reason) for o in real] == [(o.action, o.reason) for o in dry]
    assert real[0].action == "kept" and says in real[0].reason, real[0].reason
    assert rows(settings) == before
    # A day it does not touch goes.
    other = "kept" if both else "evicted"
    assert [(o.day, o.action) for o in evict.run(settings, LATER)] == [(JAN[5], "kept"), (JAN[6], other)]
    with store(settings) as c:
        c.execute(resolve)
    resolved = [(JAN[5], "evicted")] + ([(JAN[6], "evicted")] if both else [])
    assert [(o.day, o.action) for o in evict.run(settings, LATER)] == resolved


def test_a_restored_day_is_the_day_it_was_and_can_be_evicted_again(settings):
    three_batches(settings)
    publish(settings, NOW)
    before = {day: day_rows(settings, JAN[day]) for day in (5, 6)}
    evict.run(settings, LATER)
    assert day_rows(settings, JAN[5]) != before[5]

    # A dry run checks everything and puts nothing back.
    said = []
    dry = evict.restore(settings, date(2026, 1, 5), dry_run=True, report=lambda o: said.extend(o.lines()))
    assert dry.action == "would restore" and dry.rows == {
        "quote_events": 3,
        "trade_reports": 1,
        "late_events": 0,
    }
    assert day_rows(settings, JAN[5]) == {t.name: {} for t in lake.TABLES}
    assert "2026-01-05: would restore 3 quote_events, 1 trade_reports, 0 late_events rows" in said
    assert any(line.startswith("  checked: the day's evictions reach batch 2") for line in said)

    restored = evict.restore(settings, date(2026, 1, 5))
    assert (restored.action, restored.rows) == ("restored", dry.rows)
    assert day_rows(settings, JAN[5]) == before[5]
    assert day_rows(settings, JAN[6]) == {t.name: {} for t in lake.TABLES}
    with store(settings) as c:
        marked = c.execute(
            "SELECT day, through_batch, restored_ns IS NOT NULL, restored_at_batch FROM ingestion.evictions"
            " ORDER BY day"
        ).fetchall()
    assert marked == [(JAN[5], 2, True, 3), (JAN[6], 2, False, None)]
    with pytest.raises(archive.Refused, match="2026-01-05: the day is not evicted"):
        evict.restore(settings, date(2026, 1, 5))
    with pytest.raises(archive.Refused, match="2026-01-07: the day is not evicted"):
        evict.restore(settings, date(2026, 1, 7))

    # Until the projector has passed the batches ingested when it was restored, the day stays.
    with store(settings) as c:
        c.execute("UPDATE ingestion.heads SET projected = 2")
    [kept] = evict.run(settings, LATER)
    assert (kept.day, kept.action) == (JAN[5], "kept")
    assert "restored when batch 3 was the last ingested, and the projector is at batch 2" in kept.reason
    with store(settings) as c:
        c.execute("UPDATE ingestion.heads SET projected = 3")
    [again] = evict.run(settings, LATER)
    assert (again.day, again.action, again.rows) == (JAN[5], "evicted", dry.rows)
    assert sorted(e[:2] for e in evictions(settings)) == [(JAN[5], 2), (JAN[5], 2), (JAN[6], 2)]


def test_a_correction_to_an_evicted_day_is_restored_with_it_and_released_before_it_goes_again(settings):
    a, _ = three_batches(settings)
    publish(settings, NOW)
    evict.run(settings, LATER)
    # A correction to 5 January, after its eviction: the projector would stop on it.
    with store(settings) as c:
        add_batch(c, 4, JAN_5 + 4 * DAY_NS, quotes=[(a, JAN_5 + 3, "101.4", "1")])
    evict.restore(settings, date(2026, 1, 5))
    with_correction = day_rows(settings, JAN[5])
    assert sum(n for n, _ in with_correction["quote_events"].values()) == 4
    [kept] = evict.run(settings, LATER + timedelta(days=2), day=date(2026, 1, 5))
    assert kept.action == "kept" and "rows of batch 4, after B (batch 2)" in kept.reason
    # Once a release holds the correction, the day goes again, and comes back whole: its rows
    # are in the files of two releases.
    assert publish(settings, LATER + timedelta(days=2)) == archive.Release(3, 4)
    evicted = evict.run(settings, LATER + timedelta(days=2))
    assert [(o.day, o.action) for o in evicted] == [(JAN[5], "evicted"), (JAN[7], "evicted")]
    assert evicted[0].head == 4 and {f.release for f in evicted[0].files} == {
        "000000000001-000000000002",
        "000000000003-000000000004",
    }
    restored = evict.restore(settings, date(2026, 1, 5))
    assert {f.release for f in restored.files} == {"000000000001-000000000002", "000000000003-000000000004"}
    assert day_rows(settings, JAN[5]) == with_correction


def test_a_restore_puts_nothing_back_unless_every_file_checks_out(tmp_path, store_url, s3):
    settings = configured(tmp_path, store_url, s3, lock_timeout_seconds=1)
    three_batches(settings)
    publish(settings, NOW)
    evict.run(settings, LATER)
    versions = recorded_versions(settings)
    [trades] = [k for k in versions if k.startswith("archive/data/trade_reports/2026-01-05/")]
    retained = s3.store.get(trades, versions[trades][0])
    good = retained.body
    empty = {t.name: {} for t in lake.TABLES}

    # The retained version's bytes changed; a newer, correct version above it does not help.
    retained.body = good[:-1] + bytes([good[-1] ^ 1])
    evict.Bucket(settings.s3).client.put_object(
        Bucket=BUCKET, Key=trades, Body=good, Metadata=retained.metadata
    )
    with pytest.raises(archive.Refused, match="SHA-256"):
        evict.restore(settings, date(2026, 1, 5))
    retained.body = good
    assert day_rows(settings, JAN[5]) == empty
    # A reader holds the store: nothing is restored, and saying so is a failure to retry.
    with store(settings) as reader, reader.transaction():
        reader.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        reader.execute("LOCK TABLE ingestion.heads IN ACCESS SHARE MODE")
        with pytest.raises(archive.Refused, match="nothing was restored, run it again"):
            evict.restore(settings, date(2026, 1, 5))
    assert day_rows(settings, JAN[5]) == empty
    # A row of the evicted batches that the store holds on the day (none should be) is not
    # restored over.
    stray = (
        "INSERT INTO market.quote_events (chunk_time, batch_id, feed_id, series_id, file_version_id, line,"
        " raw_line, received_ns, distributed_ns) SELECT market.floor_micros(%(at)s), 1, v.feed_id,"
        " (SELECT min(series_id) FROM ref.event_series), v.file_version_id, 99, 'stray', v.received_ns, %(at)s"
        " FROM ingestion.batches b JOIN ingestion.file_versions v ON v.file_version_id = b.file_version_id"
        " WHERE b.batch_id = 1"
    )
    with store(settings) as c:
        c.execute(stray, {"at": JAN_5 + 50})
    with pytest.raises(archive.Refused, match="the store refused: market.quote_events holds rows of batch 1"):
        evict.restore(settings, date(2026, 1, 5))
    with store(settings) as c:
        c.execute("DELETE FROM market.quote_events WHERE line = 99")
    assert day_rows(settings, JAN[5]) == empty
    assert evict.restore(settings, date(2026, 1, 5)).action == "restored"
    # Only the eviction role restores.
    owner = configured(tmp_path, store_url, s3, role=None)
    with pytest.raises(archive.Refused, match="markets_evict role only"):
        evict.restore(owner, date(2026, 1, 5))


def test_the_archive_extends_retention_before_half_of_it_is_left(settings, s3):
    """A release is kept for good: each run extends the retained version's retention to
    archive.retain_days (30 here) from now once less than half of it is left, never another
    version's."""
    three_batches(settings)
    start = datetime.now(UTC)
    publish(settings, NOW, clock=lambda: start)
    first = recorded_versions(settings)
    publish(settings, NOW, clock=lambda: start + timedelta(days=10))
    assert recorded_versions(settings) == first
    # A newer version above a retained one is never what gets retained.
    [quotes] = [k for k in first if k.startswith("archive/data/quote_events/2026-01-05/")]
    evict.Bucket(settings.s3).client.put_object(Bucket=BUCKET, Key=quotes, Body=b"newer", Metadata={})
    later = start + timedelta(days=16)
    publish(settings, NOW, clock=lambda: later)
    extended = recorded_versions(settings)
    for key, (version, mode, until) in extended.items():
        assert (version, mode) == first[key][:2], key
        assert until == int((later + timedelta(days=30)).timestamp()) * 1_000_000_000, key
        assert int(s3.store.get(key, version).retain_until.timestamp()) * 10**9 == until
    assert s3.store.objects[quotes].retain_until is None


def test_retained_files_need_archive_retain_days(tmp_path, store_url, s3):
    settings = configured(tmp_path, store_url, s3)
    three_batches(settings)
    publish(settings, NOW)
    unset = configured(tmp_path, store_url, s3, retain="")
    with pytest.raises(archive.Refused, match="only archive.retain_days extends"):
        archive.run(unset, NOW)
