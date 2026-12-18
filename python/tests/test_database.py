"""The schema, the retention setting, loading a file and the explorer's queries, against a real
PostgreSQL with TimescaleDB. MARKETS_TEST_DATABASE_URL names a database these tests may fill and
empty. Unset, they are skipped; set, a database that cannot be reached is a failure, so a wrong
URL in CI cannot pass for a green run.
"""

import hashlib
import json
import os
import sys
import threading
import time
from base64 import b64encode
from contextlib import nullcontext
from dataclasses import replace
from datetime import date
from pathlib import Path
from unittest.mock import Mock
from uuid import uuid4

import httpx
import psycopg
import pytest
from botocore.exceptions import ClientError
from fixtures import POST_UK, PRE
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from psycopg.rows import dict_row

from markets_core import collect, dmd, ingest, migrate, names, queries, sizes, uploads
from markets_core.feeds import BY_ID
from markets_core.settings import ROOT, S3Settings, load

URL = os.environ.get("MARKETS_TEST_DATABASE_URL")

PRE_FILE = "XLON-pre-2026-01-05T10_00.csv"
POST_FILE = "XLON-post-2026-01-05T10_01.csv"
WHOLE = queries.window(date(2026, 1, 5), None, None)


def connect() -> psycopg.Connection:
    return psycopg.connect(URL, autocommit=True, row_factory=dict_row, connect_timeout=10)


# A job that holds a lock on quotes (when there is one) for two minutes.
SLOW_JOB = (
    "CREATE OR REPLACE PROCEDURE slow_test_job(job int, config jsonb) LANGUAGE plpgsql AS $$ BEGIN"
    " IF to_regclass('quotes') IS NOT NULL THEN LOCK TABLE quotes IN ACCESS SHARE MODE; END IF;"
    " PERFORM pg_sleep(120); END $$"
)


def empty(c: psycopg.Connection) -> None:
    c.execute("SET client_min_messages = warning")
    # Jobs registered by the previous test's schema may still be running; a drop under one fails.
    if c.execute("SELECT 1 FROM pg_extension WHERE extname = 'timescaledb'").fetchone():
        jobs = c.execute("SELECT job_id FROM timescaledb_information.jobs WHERE job_id >= 1000")
        migrate.stop_jobs(c, [r["job_id"] for r in jobs])
    for name in ("quotes_1m", "trades_1m"):
        # A refresh running during teardown can race the drop of its catalog rows.
        if c.execute("SELECT to_regclass(%s) IS NOT NULL AS present", [name]).fetchone()["present"]:
            c.execute("SELECT remove_continuous_aggregate_policy(%s, if_exists => true)", [name])
            c.execute(f"DROP MATERIALIZED VIEW {name} CASCADE")
    c.execute(
        "DROP TABLE IF EXISTS unloaded_originals, file_versions, files, quotes, trades, instruments, name_queue, name_lookups,"
        " schema_version, aggregate_definitions CASCADE"
    )


@pytest.fixture
def bare():
    """A connection to an emptied database: no schema at all."""
    if URL is None:
        pytest.skip("MARKETS_TEST_DATABASE_URL is not set")
    if not URL:
        pytest.fail("MARKETS_TEST_DATABASE_URL is empty")
    with connect() as c:
        empty(c)
        yield c


@pytest.fixture
def conn(bare):
    """A database at the current schema."""
    migrate.migrate(bare, None)
    migrate.migrate(bare, None)  # a second run changes nothing
    return bare


@pytest.fixture
def store(tmp_path):
    """Land the synthetic minute file through the same path as a fetched file."""

    def insert(conn, feed, name, text):
        match = ingest.NAME.fullmatch(name)
        ref = dmd.FileRef(name, "key", match[2], f"{match[3]}:{match[4]}")
        return ingest.store(conn, ingest.land(tmp_path, feed, ref, text.encode()))

    return insert


def refresh(conn) -> None:
    for view in ("quotes_1m", "trades_1m"):
        conn.execute(f"CALL refresh_continuous_aggregate('{view}', '2026-01-05', '2026-01-06')")


def count(conn, sql: str, *params) -> int:
    return conn.execute(sql, params).fetchone()["n"]


def _retention(conn) -> dict[str, str]:
    return {
        r["hypertable_name"]: r["config"]["drop_after"]
        for r in conn.execute(
            "SELECT hypertable_name, config FROM timescaledb_information.jobs"
            " WHERE proc_name = 'policy_retention'"
        )
    }


def test_emptying_stops_a_running_job_before_dropping(conn):
    """The fixtures' own guarantee: a TimescaleDB job still running from the previous test's
    schema is stopped first, so the drop neither fails nor waits for it. The job here holds a
    lock on quotes for two minutes, which a drop would otherwise wait for."""
    conn.execute(SLOW_JOB)
    job = conn.execute("SELECT add_job('slow_test_job', '1 hour', initial_start => now()) AS id").fetchone()[
        "id"
    ]
    name = conn.execute(
        "SELECT application_name FROM timescaledb_information.jobs WHERE job_id = %s", [job]
    ).fetchone()["application_name"]
    running = "SELECT count(*) AS n FROM pg_stat_activity WHERE application_name = %s"
    deadline = time.monotonic() + 60
    while not count(conn, running, name):
        assert time.monotonic() < deadline, "the scheduler never started the job"
        time.sleep(0.1)

    started = time.monotonic()
    empty(conn)
    assert time.monotonic() - started < 30
    assert count(conn, running, name) == 0
    assert count(conn, "SELECT count(*) AS n FROM timescaledb_information.jobs WHERE job_id >= 1000") == 0
    assert count(conn, "SELECT count(*) AS n FROM pg_tables WHERE tablename = 'quotes'") == 0
    conn.execute("DROP PROCEDURE slow_test_job")


def test_retention_is_off_unless_set_and_follows_the_setting(conn):
    migrate.apply_retention(conn, None)
    assert _retention(conn) == {}
    migrate.apply_retention(conn, 30)
    migrate.apply_retention(conn, 45)
    kept = _retention(conn)
    assert len(kept) == 4 and set(kept.values()) == {"45 days"}
    migrate.apply_retention(conn, None)
    assert _retention(conn) == {}


def test_a_retention_change_that_fails_halfway_changes_nothing(conn, monkeypatch):
    migrate.apply_retention(conn, 30)
    monkeypatch.setattr(migrate, "RETAINED", ("quotes", "trades", "no_such_table"))
    with pytest.raises(psycopg.Error):
        migrate.apply_retention(conn, 90)
    assert set(_retention(conn).values()) == {"30 days"} and len(_retention(conn)) == 4


def test_a_file_is_taken_in_once_and_read_back_through_the_aggregates(conn, store):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    assert len(store(conn, pre, PRE_FILE, PRE).rows) == 3
    assert store(conn, pre, PRE_FILE, PRE) is None
    assert len(store(conn, post, POST_FILE, POST_UK).rows) == 5
    refresh(conn)
    conn.execute(
        "INSERT INTO instruments (isin, status, name, ticker) VALUES ('ZZ0000000001', 'ok', 'EXAMPLE PLC', 'EXM')"
    )

    days = queries.days(conn)
    assert days["lse-pre"][0]["files"] == 1 and days["lse-pre"][0]["rows"] == 3

    s = queries.summary(conn, pre, *WHOLE)
    assert (s["rows"], s["instruments"]) == (3, 2) and s["columns"][0] == "distributionTime"
    assert [a["n"] for a in s["activity"]] == [3]

    t = queries.summary(conn, post, *WHOLE)
    assert t["rows"] == 5
    assert {c["currency"]: c["notional"] for c in t["by_currency"]} == pytest.approx(
        {"GBP": 10 * 100 + 12 * 50 + 99.5 / 100 * 2000, "EUR": 11 * 30}
    )

    page = queries.rows(conn, pre, *WHOLE, "ZZ0000000001", 10, 0)
    assert page["total"] == 2 and len(page["rows"]) == 2 and page["rows"][0][-1] == "ZZ0000000001"


def test_upgrade_preserves_existing_names_and_retry_dates(bare):
    migrate.apply_schema(bare, (Path(__file__).parent / "sql" / "schema_before_versions.sql").read_text())
    bare.execute(
        "INSERT INTO instruments (isin, status, name) VALUES"
        " ('ZZ0000000001', 'ok', 'EXAMPLE PLC'), ('ZZ0000000002', 'unknown', NULL)"
    )
    migrate.migrate(bare, None)
    names.enqueue(bare, {"ZZ0000000001", "ZZ0000000002"})
    assert count(bare, "SELECT count(*) AS n FROM name_lookups") == 0
    known, missed = bare.execute(
        "SELECT next_attempt, resolved_at + INTERVAL '7 days' AS retry"
        " FROM name_queue JOIN instruments USING (isin) ORDER BY isin"
    ).fetchall()
    assert known["next_attempt"] is None and missed["next_attempt"] == missed["retry"]


def test_first_sight_queues_once_in_the_file_transaction(conn, store):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    conn.execute("ALTER TABLE name_queue ADD CONSTRAINT refuse CHECK (isin <> 'ZZ0000000002')")
    with pytest.raises(psycopg.errors.CheckViolation):
        store(conn, pre, PRE_FILE, PRE)
    for table in ("files", "quotes", "name_queue"):
        assert count(conn, f"SELECT count(*) AS n FROM {table}") == 0
    conn.execute("ALTER TABLE name_queue DROP CONSTRAINT refuse")
    store(conn, pre, PRE_FILE, PRE)
    store(conn, post, POST_FILE, POST_UK)
    store(conn, pre, PRE_FILE, PRE.replace("ZZ0000000002", "ZZ0000000003"))  # unpublished resend
    queued = conn.execute("SELECT isin FROM name_queue WHERE next_attempt <= now() ORDER BY isin")
    assert [r["isin"] for r in queued] == ["ZZ0000000001", "ZZ0000000002", "ZZ0000000009"]


def test_namer_retries_failures_and_keeps_each_observation(conn, store, monkeypatch):
    monkeypatch.setattr(names.time, "sleep", lambda _: None)
    store(conn, BY_ID["lse-pre"], PRE_FILE, PRE)
    listing = {"name": "EXAMPLE PLC", "ticker": "EXM", "figi": "ZZG000000001", "exchCode": "LN"}
    unknown = {"warning": "No identifier found."}
    calls = []

    def answer(request):
        isins = [job["idValue"] for job in json.loads(request.content)]
        calls.append(sorted(isins))
        if len(calls) == 1:
            return httpx.Response(503)
        return httpx.Response(
            200,
            json=[
                unknown if isin == "ZZ0000000002" and len(calls) == 2 else {"data": [listing]}
                for isin in isins
            ],
        )

    with httpx.Client(transport=httpx.MockTransport(answer)) as http:
        with pytest.raises(httpx.HTTPStatusError):
            names.resolve_some(conn, http)
        assert names.resolve_some(conn, http) == 0
        assert len(calls) == 1 and count(conn, "SELECT count(*) AS n FROM name_lookups") == 0
        conn.execute("UPDATE name_queue SET next_attempt = now()")
        assert names.resolve_some(conn, http) == 1
        assert calls[0] == calls[1] == ["ZZ0000000001", "ZZ0000000002"]
        known, missed = conn.execute(
            """SELECT i.*, l.*, q.next_attempt, i.resolved_at + INTERVAL '7 days' AS retry
               FROM instruments i JOIN name_queue q USING (isin)
               JOIN name_lookups l ON (l.isin, l.retrieved_at) = (i.isin, i.resolved_at)
               ORDER BY i.isin"""
        ).fetchall()
        assert (known["status"], known["name"], known["ticker"]) == ("ok", "EXAMPLE PLC", "EXM")
        assert known["next_attempt"] is None
        assert (known["source"], known["evidence"]) == ("openfigi", listing)
        assert (known["method"], known["rule_name"], known["rule_version"]) == (
            "rule",
            "openfigi-isin-name",
            "1",
        )
        assert (missed["status"], missed["method"], missed["evidence"]) == ("unknown", None, unknown)
        assert missed["next_attempt"] == missed["retry"]

        store(conn, BY_ID["lse-pre"], PRE_FILE.replace("10_00", "10_02"), PRE)
        assert names.resolve_some(conn, http) == 0 and len(calls) == 2
        conn.execute("UPDATE name_queue SET next_attempt = now() WHERE next_attempt IS NOT NULL")
        assert names.resolve_some(conn, http) == 1
        assert calls[2:] == [["ZZ0000000002"]]
        assert count(conn, "SELECT count(*) AS n FROM name_lookups") == 3
        assert count(conn, "SELECT count(*) AS n FROM instruments WHERE status = 'ok'") == 2


def test_a_late_answer_cannot_replace_a_newer_claim(conn, monkeypatch):
    monkeypatch.setattr(names.time, "sleep", lambda _: None)
    names.enqueue(conn, {"ZZ0000000001"})

    def late_answer(request):
        with (
            connect() as other,
            httpx.Client(
                transport=httpx.MockTransport(
                    lambda _: httpx.Response(200, json=[{"data": [{"name": "NEW"}]}])
                )
            ) as http,
        ):
            assert names.resolve_some(other, http) == 0  # still claimed
            other.execute("UPDATE name_queue SET next_attempt = now()")
            assert names.resolve_some(other, http) == 1
        return httpx.Response(200, json=[{"data": [{"name": "OLD"}]}])

    with httpx.Client(transport=httpx.MockTransport(late_answer)) as http:
        assert names.resolve_some(conn, http) == 0
    assert conn.execute("SELECT name FROM instruments").fetchall() == [{"name": "NEW"}]
    assert count(conn, "SELECT count(*) AS n FROM name_lookups") == 1


def test_an_instrument_in_two_currencies_is_two_rows_never_one_sum(conn, store):
    post = BY_ID["lse-post"]
    store(conn, post, POST_FILE, POST_UK)
    refresh(conn)
    found = queries.instruments(conn, post, *WHOLE, "ZZ0000000001", "", True, 10, 0)
    by_ccy = {i["currency"]: i for i in found["items"]}
    assert found["total"] == 2 and set(by_ccy) == {"GBP", "EUR"}
    gbp, eur = by_ccy["GBP"], by_ccy["EUR"]
    assert (gbp["trades"], gbp["notional"], eur["trades"], eur["notional"]) == (3, 1600, 1, 330)
    # VWAP counts priced trades only: the GBP trade without a price adds to neither side.
    assert gbp["vwap"] == pytest.approx((10 * 100 + 12 * 50) / 150) and eur["vwap"] == pytest.approx(11)
    # The unpriced GBP trade comes last: the last price is still the last priced one.
    assert (gbp["last_price"], gbp["change_pct"]) == (12, pytest.approx(20))

    bars = queries.candles(conn, post, "ZZ0000000001", "GBP", *WHOLE, "5m")
    assert [(b["open"], b["high"], b["low"], b["close"]) for b in bars] == [(10, 12, 10, 12)]
    bars = queries.candles(conn, post, "ZZ0000000001", "EUR", *WHOLE, "5m")
    assert [(b["open"], b["close"]) for b in bars] == [(11, 11)]

    assert queries.rows(conn, post, *WHOLE, "ZZ0000000001", 10, 0, "EUR")["total"] == 1


def test_problems_and_estimated_publication_times_are_kept(conn, store):
    text = (
        "tradingDateAndTime;instrumentIdentificationCode;mifidPrice;mifidQuantity;publicationDateAndTime\n"
        "2025-07-01T09:00:00Z;ZZ0000000001;x;5;\n"
    )
    store(conn, BY_ID["lse-post"], POST_FILE, text)
    f = conn.execute("SELECT problems FROM files").fetchone()
    assert f["problems"] == {"price: not a number": 1, "no publication time: file minute used": 1}
    t = conn.execute("SELECT published, published_estimated FROM trades").fetchone()
    assert t["published_estimated"] and t["published"].isoformat().startswith("2026-01-05T10:01")


def test_a_file_that_fails_to_load_leaves_nothing_and_loads_on_retry(conn, store, tmp_path):
    pre = BY_ID["lse-pre"]
    broken = PRE.replace("2026-01-05T10:00:30.000000300Z", "not a time")
    with pytest.raises(psycopg.Error):
        store(conn, pre, PRE_FILE, broken)
    with pytest.raises(ValueError, match="empty"):
        store(conn, pre, PRE_FILE, "")
    assert count(conn, "SELECT count(*) AS n FROM files") == 0
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 0
    original = tmp_path / pre.id / "2026-01-05" / PRE_FILE
    assert original.read_bytes() == broken.encode()
    assert len(store(conn, pre, PRE_FILE, PRE).rows) == 3
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 3
    digest = conn.execute("SELECT sha256 FROM files").fetchone()["sha256"]
    assert original.with_name(f"{PRE_FILE}.{digest}").read_bytes() == PRE.encode()
    assert digest == hashlib.sha256(PRE.encode()).hexdigest()


def claim_together(store, other, connect_db):
    """Neither worker can hang the run: the barrier and the joins time out, the threads are
    daemons, and a worker's exception or a worker still running fails the test."""
    pre = BY_ID["lse-pre"]
    start = threading.Barrier(2, timeout=20)
    results: list = []
    errors: list[Exception] = []

    def load(text) -> None:
        try:
            with connect_db() as c:
                start.wait()
                results.append(store(c, pre, PRE_FILE, text))
        except Exception as e:  # noqa: BLE001 - re-raised on the joining thread
            start.abort()  # release the other worker even if connecting failed
            errors.append(e)

    threads = [threading.Thread(target=load, args=(text,), daemon=True) for text in (PRE, other)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(30)
    assert not any(t.is_alive() for t in threads), "a worker did not finish"
    if errors:
        raise ExceptionGroup("claim workers failed", errors)
    return results


def test_a_failed_claim_worker_releases_its_peer_and_reports_the_error():
    connect_db = Mock(side_effect=[RuntimeError("connection failed"), nullcontext()])
    with pytest.RaisesGroup(
        pytest.RaisesExc(RuntimeError, match="connection failed"), threading.BrokenBarrierError
    ):
        claim_together(None, PRE, connect_db)


@pytest.mark.parametrize("other", [PRE, PRE.replace("100.00", "101.00")], ids=["same", "changed"])
def test_two_collectors_claiming_one_file_load_it_once(conn, store, other):
    results = claim_together(store, other, connect)
    assert sorted(r is None for r in results) == [False, True]
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 3
    assert count(conn, "SELECT count(*) AS n FROM files") == 1
    published = conn.execute("SELECT sha256 FROM files").fetchone()["sha256"]
    pending = conn.execute("SELECT sha256, replaces_sha256 FROM file_versions").fetchall()
    assert [v["replaces_sha256"] for v in pending] == ([] if other == PRE else [published])
    assert {published, *(v["sha256"] for v in pending)} == {
        hashlib.sha256(text.encode()).hexdigest() for text in (PRE, other)
    }


def _rebuild(conn, name: str) -> None:
    """Forgets the definition `name` was built from, so the next migrate rebuilds it."""
    conn.execute("DELETE FROM aggregate_definitions WHERE name = %s", [name])
    migrate.migrate(conn, None)


def test_rebuilding_an_aggregate_keeps_the_jobs_of_a_namesake_in_another_schema(conn):
    conn.execute("DROP SCHEMA IF EXISTS archive CASCADE")
    conn.execute("CREATE SCHEMA archive")
    try:
        conn.execute("CREATE TABLE archive.quotes_1m (ts timestamptz NOT NULL)")
        conn.execute("SELECT create_hypertable('archive.quotes_1m', by_range('ts'))")
        conn.execute("SELECT add_retention_policy('archive.quotes_1m', INTERVAL '30 days')")
        jobs = "SELECT count(*) AS n FROM timescaledb_information.jobs WHERE hypertable_schema = %s AND hypertable_name = 'quotes_1m'"
        public = count(conn, jobs, "public")
        _rebuild(conn, "quotes_1m")
        assert count(conn, jobs, "archive") == 1
        assert count(conn, jobs, "public") == public
    finally:
        empty(conn)  # its jobs first: a drop under a running one fails
        conn.execute("DROP SCHEMA archive CASCADE")


def test_stopping_jobs_leaves_another_databases_workers_alone(conn):
    """Job ids are per database, so a job in another database can run under the same
    application name ("<policy> [<id>]") as one stopped here."""
    # A name of its own: never touch a database this test did not create.
    other_db = f"markets_test_{uuid4().hex}"
    conn.execute(f"CREATE DATABASE {other_db}")
    conn.execute(SLOW_JOB)
    try:
        here = conn.execute("SELECT add_job('slow_test_job', '1 hour', scheduled => false) AS id").fetchone()[
            "id"
        ]
        with psycopg.connect(
            make_conninfo(URL, dbname=other_db), autocommit=True, row_factory=dict_row
        ) as other:
            # TimescaleDB's loader wants CREATE EXTENSION as the session's first command.
            other.execute("CREATE EXTENSION IF NOT EXISTS timescaledb")
            other.execute(SLOW_JOB)
            add = "SELECT add_job('slow_test_job', '1 hour', initial_start => now() + INTERVAL '1 day') AS id"
            while (there := other.execute(add).fetchone()["id"]) < here:
                other.execute("SELECT delete_job(%s)", [there])
            assert there == here
            other.execute("SELECT alter_job(%s, next_start => now())", [there])
            name = other.execute(
                "SELECT application_name FROM timescaledb_information.jobs WHERE job_id = %s", [there]
            ).fetchone()["application_name"]
            running = (
                "SELECT count(*) AS n FROM pg_stat_activity WHERE datname = %s AND application_name = %s"
            )
            deadline = time.monotonic() + 60
            while not count(conn, running, other_db, name):
                assert time.monotonic() < deadline, "the scheduler never started the other database's job"
                time.sleep(0.1)

            migrate.stop_jobs(conn, [here], timeout=5)
            assert count(conn, running, other_db, name) == 1
    finally:
        conn.execute(f"DROP DATABASE {other_db} WITH (FORCE)")


def test_an_aggregate_from_an_earlier_schema_is_rebuilt_with_the_data_held(bare, caplog):
    """A database made by the schema as first published: its aggregates lack priced_qty and the
    priced order. Migrating rebuilds them, refreshes them over the rows already there, and
    records the version; migrating again rebuilds nothing."""
    migrate.apply_schema(bare, (Path(__file__).parent / "sql" / "schema_before_versions.sql").read_text())
    columns = "published, ts, feed, isin, price, qty, notional, currency, venue, tid, flags, notation, file, line, raw"
    for line, (at, price, qty) in enumerate(
        [("10:01:10", 10, 100), ("10:01:20", 12, 50), ("10:01:30", None, 100)], 1
    ):
        bare.execute(
            f"INSERT INTO trades ({columns}) VALUES (%s, %s, 'lse-post', 'ZZ0000000001', %s, %s, %s, 'GBP', 'XLON',"
            " NULL, NULL, NULL, %s, %s, 'raw')",
            [f"2026-01-05T{at}Z", f"2026-01-05T{at}Z", price, qty, price and price * qty, POST_FILE, line],
        )
    old = {n: oid(bare, n) for n in migrate.AGGREGATES}

    with caplog.at_level("INFO", logger="markets_core.migrate"):
        migrate.migrate(bare, None)
    assert "rebuilding trades_1m: it predates recorded definitions" in caplog.text
    assert all(oid(bare, n) != old[n] for n in migrate.AGGREGATES)
    assert migrate.schema_version(bare) == migrate.SCHEMA_VERSION

    item = queries.instruments(bare, BY_ID["lse-post"], *WHOLE, "", "", True, 10, 0)["items"][0]
    assert item["vwap"] == pytest.approx(1600 / 150) and item["last_price"] == 12

    built = {n: oid(bare, n) for n in migrate.AGGREGATES}
    migrate.migrate(bare, None)
    assert {n: oid(bare, n) for n in migrate.AGGREGATES} == built


def test_a_changed_definition_is_rebuilt_and_a_newer_schema_refused(conn, caplog):
    before = oid(conn, "trades_1m")
    changed = (migrate.SQL / "aggregates" / "trades_1m.sql").read_text() + "\n-- a comment changes nothing\n"
    assert not migrate.apply_aggregate(conn, "trades_1m", changed)
    edited = changed.replace("count(*)         AS trades", "count(*) AS trades, count(tid) AS with_tid")
    with caplog.at_level("INFO", logger="markets_core.migrate"):
        assert migrate.apply_aggregate(conn, "trades_1m", edited)
    assert "rebuilding trades_1m: its definition changed" in caplog.text and oid(conn, "trades_1m") != before

    conn.execute("UPDATE schema_version SET version = %s", [migrate.SCHEMA_VERSION + 1])
    with pytest.raises(migrate.SchemaTooNew):
        migrate.migrate(conn, None)


def test_rebuild_refuses_and_names_dependent_views(conn):
    before = oid(conn, "trades_1m")
    conn.execute("CREATE VIEW daily_counts AS SELECT trades FROM trades_1m")
    conn.execute("CREATE MATERIALIZED VIEW daily_prices AS SELECT high FROM trades_1m")
    sql = (migrate.SQL / "aggregates" / "trades_1m.sql").read_text()
    with pytest.raises(migrate.AggregateError, match="trades_1m") as failure:
        migrate.apply_aggregate(conn, "trades_1m", sql.replace("AS high", "AS peak"))
    assert "daily_counts" in str(failure.value) and "daily_prices" in str(failure.value)
    assert oid(conn, "trades_1m") == before
    conn.execute("SELECT * FROM daily_counts, daily_prices")
    assert not migrate.apply_aggregate(conn, "trades_1m", sql)


def scheduled(conn, name: str) -> list[tuple[int, bool]]:
    rows = conn.execute(
        "SELECT job_id, scheduled FROM timescaledb_information.jobs WHERE hypertable_name = %s ORDER BY job_id",
        [name],
    )
    return [(r["job_id"], r["scheduled"]) for r in rows]


@pytest.mark.parametrize("failure", ["create", "policy", "refresh", "late_dependency", "record"])
def test_failed_rebuild_keeps_the_original_and_its_hash(conn, store, failure):
    before = oid(conn, "trades_1m")
    jobs = scheduled(conn, "trades_1m")
    assert jobs and all(on for _, on in jobs)
    sql = (migrate.SQL / "aggregates" / "trades_1m.sql").read_text()
    edited = sql.replace("AS high", "AS peak")
    if failure == "create":
        edited = edited.replace("max(price)", "max(missing_column)")
    elif failure == "policy":
        edited = edited.replace("add_continuous_aggregate_policy", "missing_policy")
    elif failure == "refresh":
        store(conn, BY_ID["lse-post"], POST_FILE, POST_UK)
        edited = edited.replace("sum(qty)", "sum(qty / (qty - qty))")
    elif failure == "late_dependency":
        # After the preflight, before the swap, the old name must still be readable.
        edited += "\nCREATE VIEW late_reader AS SELECT high FROM trades_1m;"
    else:
        conn.execute("ALTER TABLE aggregate_definitions ADD CHECK (name <> 'trades_1m') NOT VALID")
    with pytest.raises(migrate.AggregateError, match="trades_1m") as error:
        migrate.apply_aggregate(conn, "trades_1m", edited)
    if failure == "late_dependency":
        assert "late_reader" in str(error.value)
    if failure == "refresh":
        assert "division by zero" in str(error.value)
    assert oid(conn, "trades_1m") == before
    assert scheduled(conn, "trades_1m") == jobs
    conn.execute("SELECT high FROM trades_1m")
    assert not migrate.apply_aggregate(conn, "trades_1m", sql)
    assert count(conn, "SELECT count(*) AS n FROM timescaledb_information.continuous_aggregates") == 2


def test_a_day_counts_its_files_the_aggregates_cover_only_once_they_are_refreshed(conn, store):
    """The explorer keys a day's totals on this count: a file taken in but not yet in the
    per-minute aggregates must not look the same as one that is."""
    pre = BY_ID["lse-pre"]
    store(conn, pre, PRE_FILE, PRE)
    day = lambda: queries.days(conn)["lse-pre"][0]
    assert (day()["files"], day()["aggregated"]) == (1, 0)
    collect.refresh_pending(conn)
    assert (day()["files"], day()["aggregated"]) == (1, 1)


def aggregated(conn) -> dict[str, int]:
    return {feed: days[0]["aggregated"] for feed, days in queries.days(conn).items()}


def test_a_failed_refresh_leaves_its_files_pending_and_is_retried(conn, store):
    """Quotes refreshed, trades failed: the quotes count as covered at once, the trades stay
    pending (their totals may be the old ones) until a later round refreshes them."""
    store(conn, BY_ID["lse-pre"], PRE_FILE, PRE)
    store(conn, BY_ID["lse-post"], POST_FILE, POST_UK)
    conn.execute("ALTER MATERIALIZED VIEW trades_1m RENAME TO trades_1m_away")
    try:
        with pytest.raises(psycopg.Error):
            collect.refresh_pending(conn)
    finally:
        conn.execute("ALTER MATERIALIZED VIEW trades_1m_away RENAME TO trades_1m")
    assert aggregated(conn) == {"lse-pre": 1, "lse-post": 0}
    collect.refresh_pending(conn)
    assert aggregated(conn) == {"lse-pre": 1, "lse-post": 1}
    assert count(conn, "SELECT sum(trades) AS n FROM trades_1m") > 0


def test_rebuilding_one_aggregate_leaves_the_other_kinds_files_pending(conn, store):
    store(conn, BY_ID["lse-post"], POST_FILE, POST_UK)
    _rebuild(conn, "quotes_1m")
    assert aggregated(conn) == {"lse-post": 0}


def test_coverage_counts_seen_empty_and_missing_minutes_of_one_feed_and_day(conn, store):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    header_only = PRE.splitlines()[0] + "\n"
    for minute, text in (("10_00", PRE), ("10_01", header_only), ("10_04", PRE), ("10_07", PRE)):
        store(conn, pre, f"XLON-pre-2026-01-05T{minute}.csv", text)
    # Another feed, and the same feed on another day, fill none of these gaps.
    store(conn, post, "XLON-post-2026-01-05T10_02.csv", POST_UK)
    store(conn, pre, "XLON-pre-2026-01-06T10_02.csv", PRE)

    c = queries.coverage(conn, pre, date(2026, 1, 5))
    assert (c["first"].isoformat(), c["last"].isoformat()) == ("10:00:00", "10:07:00")
    assert (c["expected"], c["seen"], c["empty"], c["missing"]) == (8, 3, 1, 4)
    assert [(g["from"].isoformat(), g["to"].isoformat()) for g in c["gaps"]] == [
        ("10:02:00", "10:03:00"),
        ("10:05:00", "10:06:00"),
    ]
    assert queries.coverage(conn, pre, date(2026, 1, 7))["expected"] == 0


def test_a_file_whose_lines_were_all_rejected_is_seen_not_confirmed_empty(conn, store):
    pre = BY_ID["lse-pre"]
    header, line = PRE.splitlines()[:2]
    no_isin = line.rsplit(";", 1)[0] + ";"  # the line without its ISIN: skipped and counted
    store(conn, pre, "XLON-pre-2026-01-05T10_00.csv", header + "\n")
    assert len(store(conn, pre, "XLON-pre-2026-01-05T10_01.csv", f"{header}\n{no_isin}\n").rows) == 0

    c = queries.coverage(conn, pre, date(2026, 1, 5))
    assert (c["expected"], c["seen"], c["empty"], c["missing"]) == (2, 1, 1, 0)


def test_open_and_close_follow_priced_trades_across_venues(conn, store):
    """Within one minute: venue A trades at 10, venue B at 12, then A reports a trade without a
    price. The close is 12, the last priced trade, not A's 10 because A's last report is later."""
    text = (
        "tradingDateAndTime;instrumentIdentificationCode;mifidPrice;mifidQuantity;priceCurrency;"
        "venueOfExecution;publicationDateAndTime\n"
        "2026-01-05T10:01:10Z;ZZ0000000005;10;100;GBP;XLON;2026-01-05T10:01:10Z\n"
        "2026-01-05T10:01:20Z;ZZ0000000005;12;100;GBP;XOFF;2026-01-05T10:01:20Z\n"
        "2026-01-05T10:01:30Z;ZZ0000000005;;100;GBP;XLON;2026-01-05T10:01:30Z\n"
    )
    post = BY_ID["lse-post"]
    store(conn, post, POST_FILE, text)
    refresh(conn)
    item = queries.instruments(conn, post, *WHOLE, "ZZ0000000005", "", True, 10, 0)["items"][0]
    assert (item["first_price"], item["last_price"], item["change_pct"]) == (10, 12, pytest.approx(20))
    bars = queries.candles(conn, post, "ZZ0000000005", "GBP", *WHOLE, "1m")
    assert [(b["open"], b["close"]) for b in bars] == [(10, 12)]


def oid(conn, name: str) -> int:
    return conn.execute("SELECT %s::regclass::oid AS n", [name]).fetchone()["n"]


def test_sizes_without_data_has_no_daily_average_or_raw_estimate(conn):
    report = sizes.report(conn)
    for name in ("files", *migrate.RETAINED):
        assert report[name]["days_held"] == 0 and report[name]["per_day"] is None
    for name in ("quotes", "trades"):
        assert report[name]["chunks"] == []
        assert report[name]["sample_rows"] == 0 and report[name]["raw_share_estimate"] is None
        assert report[name]["before_bytes"] is report[name]["after_bytes"] is None


def test_sizes_measures_every_segment_each_day(conn):
    conn.execute("CALL remove_columnstore_policy('quotes')")
    # Each day starts with more than 1,000 narrow lines from one segment.
    # The second segment changes width across days, so a table-wide ratio cannot serve both.
    for day, width in [("2026-01-05", 200), ("2026-01-08", 1000)]:
        conn.execute(
            """INSERT INTO quotes (ts, feed, isin, file, line, raw)
               SELECT %s::timestamp AT TIME ZONE 'UTC', 'example', CASE WHEN i <= 1200 THEN 'A' ELSE 'B' END,
                      'quotes.csv', i, repeat('x', CASE WHEN i <= 1200 THEN 10 ELSE %s END)
               FROM generate_series(1, 2000) i""",
            [day, width],
        )
    chunk = conn.execute(
        "SELECT show_chunks('quotes', older_than => '2026-01-06 00:00Z'::timestamptz)::text AS name"
    ).fetchone()["name"]
    conn.execute("CALL convert_to_columnstore(%s::regclass)", [chunk])
    quotes = sizes.report(conn)["quotes"]
    expected = conn.execute(
        """SELECT (ts AT TIME ZONE 'UTC')::date AS day,
                  sum(pg_column_size(raw))::float8 / sum(pg_column_size(q)) AS share
           FROM quotes q GROUP BY ROLLUP (1) ORDER BY day"""
    ).fetchall()
    assert quotes["raw_share_estimate"] == pytest.approx(expected[-1]["share"])
    assert quotes["sample_rows"] == 4000
    for chunk, actual in zip(quotes["chunks"], expected[:-1], strict=True):
        assert chunk["day"] == actual["day"].isoformat()
        assert chunk["sample_rows"] == 2000
        assert chunk["raw_share_estimate"] == pytest.approx(actual["share"])
        assert chunk["raw_share_sampling_error"] == 0
        assert "full scan" in chunk["raw_share_method"]
        assert "logical row bytes" in chunk["raw_share_method"]


def test_sizes_rejects_non_daily_chunks(conn, store):
    conn.execute("SELECT set_chunk_time_interval('quotes', INTERVAL '7 days')")
    store(conn, BY_ID["lse-pre"], PRE_FILE, PRE)
    with pytest.raises(ValueError, match="quotes.*UTC day"):
        sizes.report(conn)


def test_sizes_with_compressed_and_uncompressed_days(conn, store, monkeypatch, capsys, tmp_path):
    conn.execute("CALL remove_columnstore_policy('quotes')")
    conn.execute("CALL remove_columnstore_policy('trades')")
    store(conn, BY_ID["lse-pre"], PRE_FILE, PRE)
    store(conn, BY_ID["lse-post"], POST_FILE, POST_UK)
    refresh(conn)
    chunk = conn.execute("SELECT show_chunks('quotes')::text AS name").fetchone()["name"]
    conn.execute("CALL convert_to_columnstore(%s::regclass)", [chunk])
    # A gap between days must not count towards the average.
    store(conn, BY_ID["lse-pre"], PRE_FILE.replace("01-05", "01-08"), PRE.replace("01-05", "01-08"))
    # A long, poorly compressible value exercises TOAST on an ordinary table.
    conn.execute(
        "INSERT INTO instruments (isin, status, name)"
        " SELECT 'ZZ0000000001', 'ok', string_agg(md5(i::text), '') FROM generate_series(1, 500) i"
    )

    # The program reads the database from the configuration file, its password from a variable.
    parts = conninfo_to_dict(URL)
    password = parts.pop("password", "")
    config = tmp_path / "markets.toml"
    config.write_text(f'[database]\nurl = "{make_conninfo(**parts)}"\npassword_env = "TEST_DB_PASSWORD"\n')
    monkeypatch.setenv("MARKETS_CONFIG", str(config))
    monkeypatch.setenv("TEST_DB_PASSWORD", password)
    monkeypatch.setattr(sys, "argv", ["markets-sizes", "--json"])
    sizes.main()
    report = json.loads(capsys.readouterr().out)
    assert set(report) == {
        "files",
        "file_versions",
        "unloaded_originals",
        "instruments",
        "schema_version",
        "aggregate_definitions",
        *migrate.RETAINED,
    }
    assert report["instruments"]["toast_bytes"] > 0
    quotes = report["quotes"]
    first, last = quotes["chunks"]
    assert quotes["compressed_chunks"] == quotes["uncompressed_chunks"] == 1
    assert first["day"] == "2026-01-05" and first["compressed"]
    assert last["day"] == "2026-01-08" and not last["compressed"]
    for key in ("before_bytes", "after_bytes"):
        assert quotes[key] == first[key] > 0
        assert last[key] is None
    assert first["after_bytes"] < first["before_bytes"]
    for row in [*report.values(), first, last]:
        assert row["total_bytes"] == row["table_bytes"] + row["index_bytes"] + row["toast_bytes"] > 0
        assert row["index_bytes"] > 0 and row["toast_bytes"] >= 0
    for name in ("files", *migrate.RETAINED):
        row = report[name]
        assert row["table_bytes"] > 0
        days = 1 if name.startswith("trades") else 2
        assert row["days_held"] == days
        assert row["per_day"]["total_bytes"] == row["total_bytes"] / days
    assert quotes["sample_rows"] == 6 and report["trades"]["sample_rows"] == 5
    for name in ("quotes", "trades"):
        row = report[name]
        assert sum(c["total_bytes"] for c in row["chunks"]) <= row["total_bytes"]
        share = conn.execute(
            f"SELECT sum(pg_column_size(raw))::float8 / sum(pg_column_size(t)) AS share FROM {name} t"
        ).fetchone()["share"]
        assert row["raw_share_estimate"] == pytest.approx(share)
        assert row["raw_share_sampling_error"] == 0
        if name == "trades":
            assert row["chunks"][0]["raw_share_estimate"] == pytest.approx(share)
    assert report["trades"]["before_bytes"] is report["trades"]["after_bytes"] is None

    monkeypatch.setattr(sys, "argv", ["markets-sizes"])
    sizes.main()
    text = capsys.readouterr().out
    assert "quotes_1m" in text and "1 compressed  1 uncompressed" in text
    assert "aggregates use source days" in text
    assert "compressed chunks only" in text
    assert "full scan" in text and "logical row bytes" in text and "sampling error 0%" in text.lower()
    assert "on-disk" in text.lower()
    lines = text.splitlines()
    index = next(i for i, line in enumerate(lines) if line.startswith("quotes "))
    assert lines[index + 1].split()[:4] == ["average", "per", "day", f"{quotes['total_bytes'] / 2:,.0f}"]
    daily = next(line for line in lines if line.startswith("2026-01-08"))
    assert daily.split()[:3] == ["2026-01-08", "no", f"{last['total_bytes']:,}"]
    assert daily.split()[-1] == f"{last['raw_share_estimate']:.1%}"


def test_discovery_keeps_corrections_for_review_without_publishing_twice(conn, tmp_path):
    feed = BY_ID["lse-pre"]
    settings = replace(
        load(ROOT / "examples" / "minimal.toml", {}),
        database_url=URL,
        originals_dir=tmp_path,
        feeds=(feed,),
    )
    ref = dmd.FileRef(PRE_FILE, "key", "2026-01-05", "10:00")
    first = PRE.encode("utf-8-sig")
    second = first.replace(b"100.00", b"101.00")  # same size, name and key
    third = second + b"\n"

    class Source:
        def catalogue(self):
            return {feed.title: [ref]}

        def content(self, requested):
            assert requested == ref
            return self.body

    client = Source()
    after = ("", "")
    for number, body in enumerate([first, first, second, second, third, first, second]):
        client.body = body
        todo, after = collect.discover(conn, client, settings, date(2026, 1, 6), after)
        assert todo == [(feed, ref)]
        assert collect.take(settings, client, *todo[0]) is (number == 0)
        if number == 0:
            published = conn.execute("SELECT * FROM files").fetchone()
            assert published["kept_at"] <= published["loaded_at"]
        assert conn.execute("SELECT * FROM files").fetchall() == [published]

    versions = conn.execute("SELECT * FROM file_versions ORDER BY version").fetchall()
    assert [v["version"] for v in versions] == [2, 3]
    assert [v["replaces_sha256"] for v in versions] == [published["sha256"], versions[0]["sha256"]]
    for row, content in zip([published, *versions], [first, second, third], strict=True):
        assert (row["feed"], row["name"]) == (feed.id, ref.name)
        assert row["kept_at"] and row["bytes"] == len(content)
        assert row["sha256"] == hashlib.sha256(content).hexdigest()
        filename = ref.name if row == published else f"{ref.name}.{row['sha256']}"
        assert (tmp_path / feed.id / ref.date / filename).read_bytes() == content
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 3
    assert conn.execute("SELECT bid FROM quotes WHERE line = 1").fetchone()["bid"] == 100
    assert collect.discover(conn, client, settings, date(2026, 1, 7), after)[0] == []


def test_upgrading_leaves_unknown_original_metadata_unset(bare, store):
    migrate.apply_schema(bare, (Path(__file__).parent / "sql" / "schema_before_versions.sql").read_text())
    bare.execute(
        "INSERT INTO files (feed, name, day, header, rows) VALUES ('lse-pre', %s, '2026-01-05', '{}', 0)",
        [PRE_FILE],
    )
    migrate.migrate(bare, None)
    assert store(bare, BY_ID["lse-pre"], PRE_FILE, PRE) is None
    migrate.migrate(bare, None)
    assert bare.execute("SELECT sha256, bytes, kept_at FROM files").fetchone() == {
        "sha256": None,
        "bytes": None,
        "kept_at": None,
    }
    version = bare.execute("SELECT * FROM file_versions").fetchone()
    assert (
        version["replaces_sha256"] is None and version["sha256"] == hashlib.sha256(PRE.encode()).hexdigest()
    )
    assert count(bare, "SELECT count(*) AS n FROM quotes") == 0


def test_uploads_and_audits_every_kept_version_even_after_a_failed_load(
    conn, store, tmp_path, monkeypatch, capsys
):
    feed = BY_ID["lse-pre"]
    day = date(2026, 1, 5)
    prefix = f"originals/{feed.id}/{day}/"
    settings = replace(
        load(ROOT / "examples/minimal.toml", {}),
        database_url=URL,
        originals_dir=tmp_path,
        s3=S3Settings("example-originals", "https://storage.example.com", "us-east-1", "id", "secret"),
    )
    bucket = uploads.Bucket(settings.s3)
    broken = "bad header"
    changed = PRE.replace("100.00", "101.00")
    with pytest.raises(ValueError, match="no ISIN"):
        store(conn, feed, PRE_FILE, broken)
    store(conn, feed, PRE_FILE, PRE)
    store(conn, feed, PRE_FILE, changed)
    expected = {prefix + PRE_FILE: broken.encode()}
    for text in (PRE, changed):
        digest = hashlib.sha256(text.encode()).hexdigest()
        expected[f"{prefix}{PRE_FILE}.{digest}"] = text.encode()

    objects = {}
    puts = []
    failed = prefix + PRE_FILE

    def put_object(**params):
        key = params["Key"]
        puts.append(key)
        assert params["Bucket"] == bucket.name and params["IfNoneMatch"] == "*"
        if key in objects:
            raise ClientError({"ResponseMetadata": {"HTTPStatusCode": 412}}, "PutObject")
        objects[key] = params["Body"].read()
        assert params["ChecksumSHA256"] == b64encode(hashlib.sha256(objects[key]).digest()).decode()

    def head_object(**params):
        key = params["Key"]
        assert params["Bucket"] == bucket.name and params["ChecksumMode"] == "ENABLED"
        if key == failed and puts.count(key) == 1:
            return {}
        return {
            "ContentLength": len(objects[key]),
            "ChecksumSHA256": b64encode(hashlib.sha256(objects[key]).digest()).decode(),
        }

    monkeypatch.setattr(bucket.client, "put_object", put_object)
    monkeypatch.setattr(bucket.client, "head_object", head_object)
    monkeypatch.setattr(bucket, "keys", lambda day: set(objects))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert objects == expected
    pending = conn.execute("SELECT * FROM kept_originals WHERE uploaded_at IS NULL").fetchall()
    assert len(pending) == 1 and pending[0]["remote_sha256"] is None
    assert pending[0]["sha256"] == hashlib.sha256(expected[failed]).hexdigest()

    # The object already exists on the next pass. Verify it and do not replace it.
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert puts[3:] == [failed]
    rows = conn.execute("SELECT * FROM kept_originals").fetchall()
    assert {r["source"] for r in rows} == {"files", "file_versions", "unloaded_originals"}
    assert all(r["uploaded_at"] and r["sha256"] == r["remote_sha256"] for r in rows)
    for key, content in expected.items():
        assert (tmp_path / key.removeprefix("originals/")).read_bytes() == content

    monkeypatch.setattr(uploads, "load_or_exit", lambda: settings)
    monkeypatch.setattr(uploads.logs, "setup", lambda _: None)
    monkeypatch.setattr(uploads, "Bucket", lambda _: bucket)
    monkeypatch.setattr(sys, "argv", ["originals-check", str(day)])
    uploads.main()
    assert "agree" in capsys.readouterr().out
    objects[failed] = b"x" * len(objects[failed])
    with pytest.raises(SystemExit) as error:
        uploads.main()
    assert error.value.code == 1
