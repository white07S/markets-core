"""The archive against the store's own schema (the Rust migrations of market-store) in a
database of its own, a fake S3 store on 127.0.0.1 that returns no SHA-256 on HEAD, and DuckDB.

MARKETS_TEST_DATABASE_URL names a TimescaleDB server where these tests may create and drop the
database `markets_archive_test` and the store's four roles. Unset, they are skipped; set, a
server that cannot be reached is a failure. DuckDB's extensions must be installed beforehand
(`markets-archive --install-extensions`); the tests never download them.
"""

import hashlib
import os
import resource
import traceback
from datetime import UTC, datetime, timedelta

import duckdb
import psycopg
import pytest
from botocore.exceptions import ClientError
from fake_s3 import FakeS3, Object
from psycopg.conninfo import conninfo_to_dict, make_conninfo

from markets_core import archive, lake
from markets_core.settings import ROOT, ArchiveSettings, S3Settings, load

URL = os.environ.get("MARKETS_TEST_DATABASE_URL")

DATABASE = "markets_archive_test"
ROLES = ("markets_ingest", "markets_read", "markets_publish", "markets_evict")
MIGRATIONS = ROOT / "rust" / "crates" / "market-store" / "migrations"
# The order of `MIGRATIONS` in rust/crates/market-store/src/lib.rs.
ORDER = (
    "002_ledger.sql",
    "002_events.sql",
    "002_serving.sql",
    "002_roles.sql",
    "003_ledger_writer.sql",
    "004_projector.sql",
    "005_schema_version_read.sql",
    "006_query.sql",
    "007_releases.sql",
    "008_projector_increments.sql",
    "009_eviction.sql",
    "010_eviction_preconditions.sql",
    "011_projector_revision.sql",
    "012_series_without_currency.sql",
    "013_original_uploads.sql",
    "014_names.sql",
)
BUCKET = "example-archive"
SECRETS = {"S3_ACCESS_KEY_ID": "example-access", "S3_SECRET_ACCESS_KEY": "example-secret"}

DAY_NS = 86_400 * 10**9
JAN_5 = int(datetime(2026, 1, 5, tzinfo=UTC).timestamp()) * 10**9
# Batches 1 and 2 are committed on 5 and 6 January, batch 3 on the 7th, the run's day.
NOW = datetime(2026, 1, 7, 12, tzinfo=UTC)


def store_sql() -> str:
    """The store's schema as market_store::migrate applies it, without its version records: the
    reference-data schema first, then the migrations."""
    return (
        "CREATE SCHEMA IF NOT EXISTS ingestion;\n"
        "CREATE TABLE ingestion.schema_version (version integer PRIMARY KEY, checksum bytea NOT NULL);\n"
        "CREATE TABLE ingestion.reference_schema (only_row boolean PRIMARY KEY, checksum bytea NOT NULL);\n"
        + (ROOT / "sql" / "reference_data.sql").read_text()
        + "".join((MIGRATIONS / n).read_text() for n in ORDER)
    )


def test_the_migration_order_names_every_migration():
    assert sorted(ORDER) == sorted(p.name for p in MIGRATIONS.glob("*.sql"))


def admin() -> psycopg.Connection:
    return psycopg.connect(URL, autocommit=True, connect_timeout=10)


def drop(c: psycopg.Connection) -> None:
    c.execute(f"DROP DATABASE IF EXISTS {DATABASE} WITH (FORCE)")
    for role in ROLES:
        c.execute(f"DROP ROLE IF EXISTS {role}")


@pytest.fixture
def store_url():
    if not URL:
        pytest.skip("MARKETS_TEST_DATABASE_URL is not set")
    parts = conninfo_to_dict(URL) | {"dbname": DATABASE}
    with admin() as c:
        drop(c)
        c.execute(f"CREATE DATABASE {DATABASE}")
    url = make_conninfo(**parts)
    with psycopg.connect(url) as c:
        c.execute(store_sql())
    yield url
    with admin() as c:
        drop(c)


@pytest.fixture
def s3():
    fake = FakeS3(BUCKET)
    yield fake
    fake.close()


@pytest.fixture
def settings(tmp_path, store_url, s3, monkeypatch):
    # botocore backs off between retries; the tests need not wait.
    monkeypatch.setattr("time.sleep", lambda seconds: None)
    parts = conninfo_to_dict(store_url)
    password = parts.pop("password", None)
    env = SECRETS | ({"ARCHIVE_TEST_PASSWORD": password} if password else {})
    path = tmp_path / "markets.toml"
    path.write_text(
        f"[database]\nurl = '{make_conninfo(**parts)}'\n"
        + ("password_env = 'ARCHIVE_TEST_PASSWORD'\n" if password else "")
        + f"[s3]\nbucket = '{BUCKET}'\nendpoint = '{s3.endpoint}'\nregion = 'us-east-1'\n"
        "access_key_id_env = 'S3_ACCESS_KEY_ID'\nsecret_access_key_env = 'S3_SECRET_ACCESS_KEY'\n"
        "[archive]\nwork_dir = 'work'\nduckdb_threads = 1\nduckdb_memory_mib = 256\n"
    )
    return load(path, env)


def store(settings) -> psycopg.Connection:
    return psycopg.connect(settings.database_url, autocommit=True)


def add_batch(
    c: psycopg.Connection,
    batch: int,
    committed_ns: int,
    quotes=(),
    trades=(),
    late=(),
    name: str | None = None,
) -> int:
    """One file version and its batch, returning the version. A quote is (series, distributed_ns,
    bid, bid size); a trade (series, published_ns, price, flags, digest); a late row (series,
    distributed_ns). `name` is the logical file (default: one of the batch's own)."""
    received = committed_ns - 10**9
    version = c.execute(
        "INSERT INTO ingestion.file_versions (feed_id, logical_name, sha256, header, received_ns,"
        " available_ns, availability) VALUES ('example-feed', %s, sha256(%s::bytea), '{a,b}', %s, %s,"
        " 'observed') RETURNING file_version_id",
        [name or f"file-{batch}.csv", str(batch).encode(), received, received],
    ).fetchone()[0]
    c.execute(
        "INSERT INTO ingestion.batches (batch_id, file_version_id, committed_ns, accepted, rejected, late)"
        " VALUES (%s, %s, %s, %s, 0, %s)",
        [batch, version, committed_ns, len(quotes) + len(trades) + len(late), len(late)],
    )
    line = 0
    ranges = {}
    for series, ns, bid, size in quotes:
        line += 1
        c.execute(
            "INSERT INTO market.quote_events (chunk_time, batch_id, feed_id, series_id, file_version_id,"
            " line, raw_line, source_sequence, received_ns, distributed_ns, bid, bid_unit, bid_notation,"
            " bid_size) VALUES (market.floor_micros(%s), %s, 'example-feed', %s, %s, %s, %s,"
            " 18446744073709551615, %s, %s, %s, 'EUR', 'MONE', %s)",
            [ns, batch, series, version, line, f"Zürich;{bid};{line}", received, ns, bid, size],
        )
        ranges.setdefault((series, "quote"), []).append(ns)
    for series, ns, price, flags, digest in trades:
        line += 1
        c.execute(
            "INSERT INTO market.trade_reports (chunk_time, batch_id, feed_id, series_id, file_version_id,"
            " line, raw_line, received_ns, published_ns, lifecycle, flags, price, price_unit, quantity,"
            " line_digest) VALUES (market.floor_micros(%s), %s, 'example-feed', %s, %s, %s, %s, %s, %s,"
            " 'new', %s, %s, 'GBX', 100, %s)",
            [ns, batch, series, version, line, f"trade;{price}", received, ns, flags, price, digest],
        )
        ranges.setdefault((series, "trade"), []).append(ns)
    for series, ns in late:
        line += 1
        c.execute(
            "INSERT INTO market.late_events (chunk_time, batch_id, feed_id, series_id, file_version_id, line,"
            " raw_line, received_ns, distributed_ns, stream) VALUES (market.floor_micros(%s), %s,"
            " 'example-feed', %s, %s, %s, 'late;quote', %s, %s, 'quote')",
            [received, batch, series, version, line, received, ns],
        )
        ranges.setdefault((series, "quote"), []).append(ns)
    for (series, stream), times in ranges.items():
        c.execute(
            "INSERT INTO ingestion.affected_ranges (batch_id, series_id, stream, first_ns, last_ns)"
            " VALUES (%s, %s, %s, %s, %s)",
            [batch, series, stream, min(times), max(times)],
        )
    c.execute("UPDATE ingestion.heads SET ingested = %s, projected = %s", [batch, batch])
    return version


def three_batches(settings) -> tuple[int, int]:
    with store(settings) as c:
        a, b = (
            c.execute(
                "INSERT INTO ref.event_series (feed_id, source_venue, book_id)"
                " VALUES ('example-feed', 'XOFF', %s) RETURNING series_id",
                [book],
            ).fetchone()[0]
            for book in ("BOOK1", "BOOK2")
        )
        add_batch(
            c,
            1,
            JAN_5 + 20 * 3600 * 10**9,
            quotes=[(a, JAN_5 + 1, "101.250", "0"), (b, JAN_5 + DAY_NS - 1, "0.000000000000000001", "5")],
            trades=[
                (a, JAN_5 + 5, "99.5", [], bytes(range(32))),
                (b, JAN_5 + DAY_NS, "1E+3", ["DUPL"], None),
            ],
        )
        # A correction to the first day, and a late quote.
        add_batch(
            c,
            2,
            JAN_5 + DAY_NS + 3600 * 10**9,
            quotes=[(a, JAN_5 + 2, "101.3", "10")],
            trades=[(a, JAN_5 + DAY_NS + 7, "100", ["RPRI", "TNCP"], None)],
            late=[(b, JAN_5 - DAY_NS)],
        )
        add_batch(c, 3, JAN_5 + 2 * DAY_NS + 3600 * 10**9, quotes=[(b, JAN_5 + 2 * DAY_NS, "7", "1")])
    return a, b


def verified(settings) -> int | None:
    with store(settings) as c:
        return c.execute("SELECT verified FROM ingestion.heads").fetchone()[0]


def recorded(settings) -> tuple[list[tuple], list[tuple]]:
    """The releases and their files as the store records them for readers."""
    with store(settings) as c:
        releases = c.execute(
            "SELECT first_batch, last_batch, release_id FROM ingestion.releases ORDER BY last_batch"
        ).fetchall()
        files = c.execute(
            "SELECT last_batch, table_name, day, object_key, rows, bytes, sha256, quotes_first_ns, quotes_last_ns"
            " FROM ingestion.release_files ORDER BY last_batch, table_name, day"
        ).fetchall()
    return releases, files


def lake_rows(settings, table: str) -> list[tuple]:
    con = lake.connect(settings.archive, settings.s3)
    try:
        return con.execute(
            f"SELECT batch_id, line, raw_line FROM lake.{table} ORDER BY batch_id, line"
        ).fetchall()
    finally:
        con.close()


def test_a_release_holds_the_closed_batches_and_moves_b(settings, s3):
    three_batches(settings)
    release = archive.run(settings, NOW)
    # Batch 3 was committed today: its day is not closed.
    assert release == archive.Release(1, 2) and verified(settings) == 2
    assert [r[:2] for r in lake_rows(settings, "quote_events")] == [(1, 1), (1, 2), (2, 1)]
    assert len(lake_rows(settings, "trade_reports")) == 3 and len(lake_rows(settings, "late_events")) == 1
    con = lake.connect(settings.archive, settings.s3)
    try:
        # Amounts keep their exact text, flags and digests their values.
        bids = con.execute(
            "SELECT bid, source_sequence FROM lake.quote_events ORDER BY batch_id, line"
        ).fetchall()
        assert bids == [
            ("101.250", "18446744073709551615"),
            ("0.000000000000000001", "18446744073709551615"),
            ("101.3", "18446744073709551615"),
        ]
        trades = con.execute(
            "SELECT flags, line_digest FROM lake.trade_reports ORDER BY batch_id, line"
        ).fetchall()
        assert trades == [([], bytes(range(32))), (["DUPL"], None), (["RPRI", "TNCP"], None)]
    finally:
        con.close()
    data = sorted(k for k in s3.store.objects if k.startswith("archive/data/"))
    # One file per table and UTC day, named by release and content.
    assert [k.split("/")[2:4] for k in data] == [
        ["late_events", "2026-01-06"],
        ["quote_events", "2026-01-05"],
        ["trade_reports", "2026-01-05"],
        ["trade_reports", "2026-01-06"],
    ]
    assert all(k.split("/")[-1].startswith("000000000001-000000000002-") for k in data)
    assert any(
        k.startswith(f"archive/catalog/{release.id}/") and k.endswith("/manifest.json")
        for k in s3.store.objects
    )
    # The store records the release and each file for readers: its object, length and digest,
    # and for the late file (received on Jan 6) the distribution time of its quote (Jan 4).
    releases, files = recorded(settings)
    assert releases == [(1, 2, "000000000001-000000000002")]
    jan_5 = (JAN_5 // 10**9) // 86400
    assert [(f[1], f[2]) for f in files] == [
        ("late_events", jan_5 + 1),
        ("quote_events", jan_5),
        ("trade_reports", jan_5),
        ("trade_reports", jan_5 + 1),
    ]
    for _, _, _, key, _, size, sha256, _, _ in files:
        assert size == len(s3.store.objects[key].body)
        assert sha256 == hashlib.sha256(s3.store.objects[key].body).hexdigest()
    assert [f[7:] for f in files] == [(JAN_5 - DAY_NS, JAN_5 - DAY_NS)] + [(None, None)] * 3

    assert archive.run(settings, NOW) is None and verified(settings) == 2
    assert archive.run(settings, NOW + timedelta(days=1)) == archive.Release(3, 3)
    assert verified(settings) == 3
    assert [r[:2] for r in recorded(settings)[0]] == [(1, 2), (3, 3)]
    assert len(lake_rows(settings, "quote_events")) == 4
    # A batch without event rows (every line rejected) is released too.
    with store(settings) as c:
        add_batch(c, 4, JAN_5 + 3 * DAY_NS)
    assert archive.run(settings, NOW + timedelta(days=2)) == archive.Release(4, 4)
    assert verified(settings) == 4
    con = lake.connect(settings.archive, settings.s3)
    try:
        releases = con.execute("SELECT * FROM lake.releases ORDER BY first_batch").fetchall()
    finally:
        con.close()
    assert releases == [("000000000001-000000000002", 1, 2), ("000000000003-000000000003", 3, 3)] + [
        ("000000000004-000000000004", 4, 4)
    ]


def test_a_failed_upload_is_retried(settings, s3):
    three_batches(settings)
    # One refusal: botocore tries again within the run.
    s3.store.fail("PUT", "archive/data/quote_events/", times=1)
    # Every try of the run fails: nothing is committed, and the next run starts again.
    s3.store.fail("PUT", "archive/data/trade_reports/2026-01-06/", times=4)
    with pytest.raises(ClientError):
        archive.run(settings, NOW)
    assert verified(settings) is None
    con = lake.connect(settings.archive, settings.s3)
    try:
        assert lake.latest_release(con) is None
    finally:
        con.close()
    assert archive.run(settings, NOW) == archive.Release(1, 2) and verified(settings) == 2
    # Objects uploaded by the failed run are met again and verified, not written twice.
    puts = [key for method, key in s3.store.requests if method == "PUT" and "/quote_events/" in key]
    assert len(puts) == 3 and len(set(puts)) == 1


def test_a_release_that_fails_verification_is_refused_and_blocks_newer_ones(settings, s3):
    three_batches(settings)

    # The store changes after the day's file was uploaded: the release no longer matches it.
    def after_put(key: str) -> None:
        if "/trade_reports/2026-01-06/" in key:
            with store(settings) as c:
                c.execute("UPDATE market.trade_reports SET raw_line = 'changed' WHERE batch_id = 2")

    s3.store.after_put = after_put
    with pytest.raises(
        archive.Refused, match="trade_reports differs from the store on 2026-01-06 for 1 series"
    ):
        archive.run(settings, NOW)
    s3.store.after_put = None
    assert verified(settings) is None
    # Committed but refused: every later run verifies it again, and publishes nothing newer.
    with pytest.raises(archive.Refused, match="failed verification"):
        archive.run(settings, NOW + timedelta(days=1))
    assert verified(settings) is None
    assert not any(k.startswith("archive/catalog/") for k in s3.store.objects)


def test_a_release_committed_but_not_pointed_to_is_verified_by_the_next_run(settings, s3, monkeypatch):
    three_batches(settings)
    point = archive._point

    def crash(*args):
        raise OSError("lost connection")

    monkeypatch.setattr(archive, "_point", crash)
    with pytest.raises(OSError):
        archive.run(settings, NOW)
    assert verified(settings) is None
    monkeypatch.setattr(archive, "_point", point)
    assert archive.run(settings, NOW) is None and verified(settings) == 2
    assert [r[:2] for r in recorded(settings)[0]] == [(1, 2)]


def test_a_release_is_recorded_for_readers_with_b_or_not_at_all(settings, s3, monkeypatch):
    three_batches(settings)
    record = archive._record

    def record_then_crash(*args):
        record(*args)
        raise OSError("lost connection")

    monkeypatch.setattr(archive, "_record", record_then_crash)
    with pytest.raises(OSError):
        archive.run(settings, NOW)
    # The files were recorded in the transaction that would have moved B: neither stays.
    assert verified(settings) is None and recorded(settings) == ([], [])
    monkeypatch.setattr(archive, "_record", record)
    assert archive.run(settings, NOW) is None and verified(settings) == 2
    assert [r[:2] for r in recorded(settings)[0]] == [(1, 2)]


def published_before_migration_7(settings) -> tuple[list[tuple], list[tuple]]:
    """Two releases (batches 1-2, then 3) whose records the store has lost, as releases published
    before migration 7 are: in the catalog and the bucket only. Returns what was recorded."""
    three_batches(settings)
    archive.run(settings, NOW)
    archive.run(settings, NOW + timedelta(days=1))
    before = recorded(settings)
    assert [r[:2] for r in before[0]] == [(1, 2), (3, 3)]
    with store(settings) as c:
        c.execute("DELETE FROM ingestion.catalog_backups")
        c.execute("DELETE FROM ingestion.release_files")
        c.execute("DELETE FROM ingestion.releases")
    return before


def test_releases_published_before_the_store_recorded_them_are_recorded(settings, s3):
    before = published_before_migration_7(settings)
    assert archive.run(settings, NOW + timedelta(days=1)) is None
    assert recorded(settings) == before


def test_a_changed_object_of_an_unrecorded_release_is_refused(settings, s3, tmp_path):
    """The late file of release 1-2 is replaced by valid Parquet without its quote. Recording it
    would place the late quote nowhere a reader looks; the release is refused until the object
    is restored, and then recorded with the quote's distribution time from the store."""
    before = published_before_migration_7(settings)
    [key] = [k for k in s3.store.objects if k.startswith("archive/data/late_events/")]
    original = s3.store.objects[key]
    (tmp_path / "late.parquet").write_bytes(original.body)
    con = duckdb.connect()
    lake.write_parquet(
        con,
        f"SELECT * FROM read_parquet('{tmp_path / 'late.parquet'}') WHERE stream <> 'quote'",
        tmp_path / "x",
    )
    s3.store.objects[key] = Object((tmp_path / "x").read_bytes(), original.metadata)
    with pytest.raises(archive.Refused, match="000000000001-000000000002 failed verification"):
        archive.run(settings, NOW + timedelta(days=1))
    assert recorded(settings) == ([], [])
    s3.store.objects[key] = original
    assert archive.run(settings, NOW + timedelta(days=1)) is None
    assert recorded(settings) == before
    assert [f[7:] for f in before[1] if f[1] == "late_events"] == [(JAN_5 - DAY_NS, JAN_5 - DAY_NS)]


def test_an_unrecorded_release_that_differs_from_the_store_is_refused(settings, s3):
    """The catalog's release 1-2 holds other quotes than the store's batch 1 (a catalog restored
    from another history), while release 3 still matches: neither is recorded, because 1-2 is
    verified against the store before anything is recorded."""
    published_before_migration_7(settings)
    with store(settings) as c:
        c.execute("UPDATE market.quote_events SET bid = '1' WHERE batch_id = 1")
    with pytest.raises(archive.Refused, match="000000000001-000000000002 failed verification"):
        archive.run(settings, NOW + timedelta(days=1))
    assert recorded(settings) == ([], [])


def test_b_moves_only_to_a_recorded_release(settings):
    three_batches(settings)
    with store(settings) as c, pytest.raises(psycopg.errors.RaiseException, match="no release ending there"):
        c.execute("UPDATE ingestion.heads SET verified = 1")


def test_the_catalog_backup_restores_the_release(settings, s3):
    three_batches(settings)
    release = archive.run(settings, NOW)
    before = lake_rows(settings, "trade_reports")
    with store(settings) as c:
        c.execute("DROP SCHEMA lake CASCADE")
    archive.restore_catalog(settings, release.id)
    assert lake_rows(settings, "trade_reports") == before
    # The restored catalog names the release B names, so the next one follows it.
    assert archive.run(settings, NOW + timedelta(days=1)) == archive.Release(3, 3)
    with pytest.raises(archive.Refused, match="already holds tables"):
        archive.restore_catalog(settings, release.id)


def test_one_heavy_job_at_a_time(settings):
    three_batches(settings)
    with store(settings) as other:
        other.execute("SELECT pg_advisory_lock(hashtextextended(%s, 0))", [archive.HEAVY_JOB_LOCK])
        with pytest.raises(archive.Refused, match="another heavy job"):
            archive.run(settings, NOW)
    assert verified(settings) is None


def test_a_catalog_ahead_of_or_behind_b_is_refused(settings):
    three_batches(settings)
    archive.run(settings, NOW)
    with store(settings) as c, c.transaction():
        # Put B behind the catalog, as restoring an older backup of the store would. Migration 7
        # keeps B on a recorded release, so the trigger is set aside for this update.
        c.execute("SET LOCAL session_replication_role = replica")
        c.execute("UPDATE ingestion.heads SET verified = 1")
    with pytest.raises(archive.Refused, match="does not follow B"):
        archive.run(settings, NOW)


def test_the_process_memory_is_bounded(tmp_path):
    path = tmp_path / "markets.toml"
    path.write_text(
        "[database]\nurl = 'postgresql:///markets'\n[s3]\nbucket = 'example-archive'\n"
        "endpoint = 'https://storage.example.com'\nregion = 'us-east-1'\n"
        "access_key_id_env = 'S3_ACCESS_KEY_ID'\nsecret_access_key_env = 'S3_SECRET_ACCESS_KEY'\n"
        "[archive]\nprocess_memory_mib = 2048\n"
    )
    before = resource.getrlimit(resource.RLIMIT_DATA)
    try:
        archive.limit_memory(load(path, SECRETS).archive)
        assert resource.getrlimit(resource.RLIMIT_DATA) == (2048 * 1024 * 1024, before[1])
    finally:
        resource.setrlimit(resource.RLIMIT_DATA, before)


# Review of the first version: each case below passed before its fix.


def test_a_day_is_whole_in_utc_whatever_the_database_time_zone(settings):
    """'epoch' + n * interval '1 day' follows the session's time zone across daylight saving: in
    New York in July it ends a day at 23:00 UTC, and a quote at 23:30 was neither exported nor
    counted, so the release verified without it."""
    with store(settings) as c:
        c.execute(f"ALTER DATABASE {DATABASE} SET timezone TO 'America/New_York'")
    july = int(datetime(2026, 7, 1, tzinfo=UTC).timestamp()) * 10**9
    with store(settings) as c:
        series = c.execute(
            "INSERT INTO ref.event_series (feed_id, source_venue, book_id)"
            " VALUES ('example-feed', 'XOFF', 'BOOK1') RETURNING series_id"
        ).fetchone()[0]
        noon, late = july + 12 * 3600 * 10**9, july + (23 * 3600 + 1800) * 10**9
        add_batch(c, 1, july + DAY_NS, quotes=[(series, noon, "1", "1"), (series, late, "2", "1")])
    assert archive.run(settings, datetime(2026, 7, 3, tzinfo=UTC)) == archive.Release(1, 1)
    assert [r[1] for r in lake_rows(settings, "quote_events")] == [1, 2]


def test_a_failed_attach_does_not_show_the_password(tmp_path):
    password = "pa's\\word-example"
    url = make_conninfo("host=127.0.0.1 port=1 dbname=m user=u connect_timeout=2", password=password)
    settings = ArchiveSettings(url, "lake", tmp_path, 1, 256, 1024)
    with pytest.raises(Exception) as refused:
        lake.connect(settings, S3Settings(BUCKET, "http://127.0.0.1:1", "us-east-1", "id", "secret"))
    shown = "".join(traceback.format_exception(refused.value))
    for form in (password, password.replace("\\", "\\\\").replace("'", "\\'"), "word-example"):
        assert form not in shown


def test_the_release_b_names_is_backed_up_before_the_next(settings, s3, monkeypatch):
    three_batches(settings)
    backup = archive._backup

    def crash(*args):
        raise OSError("lost connection")

    monkeypatch.setattr(archive, "_backup", crash)
    with pytest.raises(OSError):
        archive.run(settings, NOW)
    assert verified(settings) == 2
    monkeypatch.setattr(archive, "_backup", backup)
    assert archive.run(settings, NOW + timedelta(days=1)) == archive.Release(3, 3)
    for release in ("000000000001-000000000002", "000000000003-000000000003"):
        assert any(
            k.startswith(f"archive/catalog/{release}/") and k.endswith("manifest.json")
            for k in s3.store.objects
        )


def test_a_damaged_backup_is_written_again(settings, s3):
    three_batches(settings)
    damaged = []

    def damage(key: str) -> None:
        if key.endswith("manifest.json") and not damaged:
            damaged.append(key)
            old = s3.store.objects[key]
            s3.store.objects[key] = Object(b"{damaged", old.metadata, modified=old.modified)

    s3.store.after_put = damage
    with pytest.raises(OSError):
        archive.run(settings, NOW)
    assert damaged and verified(settings) == 2
    # The next run finds that backup does not check out, and makes another.
    archive.run(settings, NOW + timedelta(minutes=1))
    before = lake_rows(settings, "trade_reports")
    with store(settings) as c:
        c.execute("DROP SCHEMA lake CASCADE")
    archive.restore_catalog(settings, "000000000001-000000000002")
    assert lake_rows(settings, "trade_reports") == before


def test_a_publisher_that_lost_its_lock_cannot_commit_over_another(settings, s3, monkeypatch):
    """The lock's session dies while a release uploads; another publisher takes the lock and
    publishes batches 1 to 3. The first must not then add batches 1 and 2 again."""
    three_batches(settings)
    commit = lake.commit
    interleaved = []

    def lose_lock_then_commit(*args, **kwargs):
        if not interleaved:
            interleaved.append(True)
            # Only the publisher's own session: the server may be shared with other work.
            with admin() as c:
                ended = c.execute(
                    "SELECT pg_terminate_backend(a.pid) FROM pg_stat_activity a"
                    " WHERE a.datname = %s AND a.application_name = %s AND EXISTS (SELECT 1 FROM pg_locks l"
                    " WHERE l.pid = a.pid AND l.locktype = 'advisory' AND l.granted)",
                    [DATABASE, archive.APPLICATION_NAME],
                ).fetchall()
            assert ended == [(True,)]
            assert archive.run(settings, NOW + timedelta(days=1)) == archive.Release(1, 3)
        return commit(*args, **kwargs)

    monkeypatch.setattr(lake, "commit", lose_lock_then_commit)
    with pytest.raises(archive.Refused, match="another publisher"):
        archive.run(settings, NOW)
    assert verified(settings) == 3
    assert [r[:2] for r in lake_rows(settings, "quote_events")] == [(1, 1), (1, 2), (2, 1), (3, 1)]


# Second review.


def test_a_file_keeps_the_store_replay_order(settings):
    """Two quotes in one microsecond: the later one has the smaller file version. Replay order is
    the original nanoseconds first, so the earlier quote must come first in the file."""
    with store(settings) as c:
        series = c.execute(
            "INSERT INTO ref.event_series (feed_id, source_venue, book_id)"
            " VALUES ('example-feed', 'XOFF', 'BOOK1') RETURNING series_id"
        ).fetchone()[0]
        add_batch(c, 1, JAN_5 + DAY_NS - 10**9, quotes=[(series, JAN_5 + 1_000_999, "2", "1")])
        add_batch(c, 2, JAN_5 + DAY_NS - 10**9, quotes=[(series, JAN_5 + 1_000_001, "1", "1")])
    assert archive.run(settings, NOW) == archive.Release(1, 2)
    con = lake.connect(settings.archive, settings.s3)
    try:
        # One file, read by one thread, in the order it was written.
        rows = con.execute("SELECT distributed_ns FROM lake.quote_events").fetchall()
    finally:
        con.close()
    assert rows == [(JAN_5 + 1_000_001,), (JAN_5 + 1_000_999,)]


def test_a_backup_of_other_contents_neither_counts_nor_restores(settings, s3):
    """The store is restored to before batch 2 and a different batch 2 is taken in; the same
    batch range is released again. The first backup checks out byte for byte but holds the
    other release: it must not stand for the new one, nor be restored over it."""
    three_batches(settings)
    release = archive.run(settings, NOW)
    first = {k for k in s3.store.objects if k.startswith("archive/catalog/")}
    with store(settings) as c:
        c.execute("UPDATE market.trade_reports SET raw_line = 'taken again' WHERE batch_id = 2")
        c.execute("UPDATE ingestion.heads SET verified = NULL")
        c.execute("DELETE FROM ingestion.catalog_backups")
        c.execute("DELETE FROM ingestion.release_files")
        c.execute("DELETE FROM ingestion.releases")
        c.execute("DROP SCHEMA lake CASCADE")
    assert archive.run(settings, NOW + timedelta(minutes=1)) == release
    second = {k for k in s3.store.objects if k.startswith("archive/catalog/")} - first
    assert any(k.endswith("/manifest.json") for k in second)
    with store(settings) as c:
        c.execute("DROP SCHEMA lake CASCADE")
    for key in second:
        del s3.store.objects[key]
    # Only the first backup is left: it checks out, but not against the store.
    with pytest.raises(archive.Refused, match="matches the store"):
        archive.restore_catalog(settings, release.id)
    with store(settings) as c:
        assert c.execute("SELECT count(*) FROM pg_tables WHERE schemaname = 'lake'").fetchone() == (0,)


def test_verification_finds_rows_out_of_replay_order(tmp_path):
    """The row digests ignore order, so verification also reads each file's order. The source
    sequence is text in the file and compared as a number (10 after 9, beyond BIGINT too)."""
    import duckdb

    quotes = next(t for t in lake.TABLES if t.name == "quote_events")
    con = duckdb.connect()
    rows = {
        "in order": "(5, '9', 2, 1), (5, '10', 1, 1), (5, '18446744073709551615', 1, 2), (6, NULL, 1, 3)",
        "out of order": "(5, '10', 1, 1), (5, '9', 2, 1), (6, NULL, 1, 3), (5, NULL, 1, 2)",
    }
    found = {}
    for name, values in rows.items():
        path = tmp_path / f"{name}.parquet"
        con.execute(
            f"COPY (SELECT * FROM (VALUES {values}) t(distributed_ns, source_sequence, file_version_id, line))"
            f" TO '{path}' (FORMAT parquet)"
        )
        found[name] = lake.out_of_order(con, quotes, str(path))
    assert found == {"in order": 0, "out of order": 3}  # all but the row with 9


def test_a_store_with_a_review_chain_is_archived_and_its_review_count_kept(settings):
    """Store migration 6 numbers reviews in ingestion.heads.reviewed and keeps one chain per
    logical file. The archive publishes every version's rows (which one counts is the store's
    view, not the archive's) and moves only B."""
    with store(settings) as c:
        series = c.execute(
            "INSERT INTO ref.event_series (feed_id, source_venue, book_id)"
            " VALUES ('example-feed', 'XOFF', 'BOOK1') RETURNING series_id"
        ).fetchone()[0]
        first = add_batch(c, 1, JAN_5 + 3600 * 10**9, quotes=[(series, JAN_5 + 1, "1", "1")], name="f.csv")
        second = add_batch(c, 2, JAN_5 + 7200 * 10**9, quotes=[(series, JAN_5 + 2, "2", "1")], name="f.csv")
        c.execute(
            "INSERT INTO ingestion.replacements (feed_id, logical_name, previous_id, replacement_id, reviewed_ns)"
            " VALUES ('example-feed', 'f.csv', %s, %s, 0)",
            [first, second],
        )
    assert archive.run(settings, NOW) == archive.Release(1, 2)
    with store(settings) as c:
        assert c.execute("SELECT verified, projected, reviewed FROM ingestion.heads").fetchone() == (2, 2, 1)
    assert [r[:2] for r in lake_rows(settings, "quote_events")] == [(1, 1), (2, 1)]
