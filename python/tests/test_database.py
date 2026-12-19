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
import warnings
from base64 import b64encode
from collections import defaultdict
from contextlib import nullcontext
from dataclasses import replace
from datetime import UTC, date, datetime, timedelta
from pathlib import Path
from unittest.mock import Mock
from uuid import uuid4

import httpx
import psycopg
import pytest
from botocore.exceptions import ClientError
from fastapi.testclient import TestClient
from fixtures import POST_UK, PRE
from psycopg import pq
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from psycopg.rows import dict_row

from markets_core import bench, collect, dmd, ingest, migrate, names, queries, serving, sizes, uploads
from markets_core.api import create_app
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


def quiet(c: psycopg.Connection) -> None:
    """Stops TimescaleDB running this database's jobs on their own schedule, ending any run in
    progress, so no job changes the tables under a test; a test runs a job with run_job."""
    jobs = c.execute("SELECT job_id FROM timescaledb_information.jobs WHERE job_id >= 1000")
    migrate.pause_jobs(c, [r["job_id"] for r in jobs])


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
    c.execute("DROP SCHEMA IF EXISTS serving CASCADE")
    c.execute(
        "DROP TABLE IF EXISTS unloaded_originals, file_versions, file_days, files, quotes, trades, instruments, name_queue, name_lookups,"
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
    """What each retention job drops after: the aggregates' policies, and serving's job for the
    rows of quotes and trades with their summaries."""
    kept = {}
    for r in conn.execute(
        "SELECT proc_name, hypertable_name, config FROM timescaledb_information.jobs"
        " WHERE proc_name IN ('policy_retention', 'drop_old_days')"
    ):
        if r["proc_name"] == "policy_retention":
            kept[r["hypertable_name"]] = r["config"]["drop_after"]
        else:
            assert "quotes" not in kept, "two jobs drop the rows"
            kept |= dict.fromkeys(("quotes", "trades"), f"{r['config']['days']} days")
    return kept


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


def test_a_retention_change_that_fails_schedules_the_old_policies_it_paused_again(conn, monkeypatch):
    """An older version's policies on the rows are paused before the change; when it fails they
    run again as before, not only from the next markets-migrate."""
    for table in ("quotes", "trades"):
        conn.execute("SELECT add_retention_policy(%s, INTERVAL '30 days')", [table])
        conn.execute("CALL add_columnstore_policy(%s, after => INTERVAL '1 day')", [table])
    before = scheduled(conn, "quotes") + scheduled(conn, "trades")
    assert len(before) == 4 and all(on for _, on in before)
    monkeypatch.setattr(migrate, "RETAINED", ("quotes", "trades", "no_such_table"))
    with pytest.raises(psycopg.Error) as failed:
        migrate.apply_retention(conn, 90)
    assert not getattr(failed.value, "__notes__", None)
    assert scheduled(conn, "quotes") + scheduled(conn, "trades") == before


def test_a_retention_change_that_fails_leaves_a_policy_someone_unscheduled_unscheduled(conn, monkeypatch):
    """A retention policy an operator unscheduled, to keep old rows, is not scheduled again by a
    failed change, which would let it drop them; the policies that were running run again."""
    for table in ("quotes", "trades"):
        conn.execute("SELECT add_retention_policy(%s, INTERVAL '30 days')", [table])
    [(held, _)] = scheduled(conn, "quotes")
    conn.execute("SELECT alter_job(%s, scheduled => false)", [held])
    before = scheduled(conn, "quotes") + scheduled(conn, "trades")
    assert [on for _, on in before] == [False, True]
    monkeypatch.setattr(migrate, "RETAINED", ("quotes", "trades", "no_such_table"))
    with pytest.raises(psycopg.Error):
        migrate.apply_retention(conn, 90)
    assert scheduled(conn, "quotes") + scheduled(conn, "trades") == before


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

    page = queries.rows(conn, pre, *WHOLE, "ZZ0000000001", 10)
    [part] = page["parts"]
    assert page["total"] == 2 and len(part["rows"]) == 2 and part["rows"][0][-1] == "ZZ0000000001"
    assert part["columns"][0] == "distributionTime"


def listed(conn) -> dict[str, list[tuple[date, int, int]]]:
    """Per feed, (day, files, rows) as /api/feeds offers them."""
    return {f: [(d["day"], d["files"], d["rows"]) for d in ds] for f, ds in queries.days(conn).items()}


def drop_before(conn, table: str, day: str) -> None:
    """What the retention job runs: drop the daily chunks that end before a horizon, holding the
    lock that keeps files and compression out."""
    with conn.transaction():
        conn.execute("SELECT pg_advisory_xact_lock(%s)", [serving.LOCK])
        conn.execute(f"SELECT drop_chunks('{table}', older_than => '{day}T00:00:00Z'::timestamptz)")


def pre_on(day: str) -> str:
    return PRE.replace("2026-01-05", day)


def test_a_day_dropped_by_retention_is_no_longer_listed(conn, store):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    store(conn, pre, PRE_FILE, PRE)
    store(conn, pre, "XLON-pre-2026-01-06T10_00.csv", pre_on("2026-01-06"))
    store(conn, pre, "XLON-pre-2026-01-06T10_01.csv", PRE.splitlines()[0] + "\n")  # header only: no rows
    store(conn, post, POST_FILE, POST_UK)
    assert listed(conn) == {
        "lse-pre": [(date(2026, 1, 6), 1, 3), (date(2026, 1, 5), 1, 3)],
        "lse-post": [(date(2026, 1, 5), 1, 5)],
    }
    assert queries.days(conn)["lse-pre"][0]["first"].isoformat() == "10:00:00"

    drop_before(conn, "quotes", "2026-01-06")
    assert listed(conn) == {"lse-pre": [(date(2026, 1, 6), 1, 3)], "lse-post": [(date(2026, 1, 5), 1, 5)]}
    drop_before(conn, "quotes", "2026-01-07")
    assert listed(conn) == {"lse-post": [(date(2026, 1, 5), 1, 5)]}


def test_a_file_loaded_after_retention_brings_back_only_its_own_rows(conn, store):
    """A late file for an expired day makes that day's chunk again. Neither the expired files of
    that day, nor other expired days, nor another feed's expired rows come back with it."""
    pre, other = BY_ID["lse-pre"], BY_ID["trq-uk-pre"]
    for feed in (pre, other):
        store(conn, feed, PRE_FILE, PRE)
        store(conn, feed, "XLON-pre-2026-01-06T10_00.csv", pre_on("2026-01-06"))
    drop_before(conn, "quotes", "2026-01-07")
    assert listed(conn) == {}

    late = PRE.replace("10:00:", "10:05:")
    store(conn, pre, "XLON-pre-2026-01-05T10_05.csv", "\n".join(late.splitlines()[:2]) + "\n")
    assert listed(conn) == {"lse-pre": [(date(2026, 1, 5), 1, 1)]}
    assert queries.days(conn)["lse-pre"][0]["first"].isoformat() == "10:05:00"


def test_a_trade_published_after_midnight_is_listed_on_its_own_day(conn, store):
    """Days are those of the partition time, as windows read them: a file of 23:59 with a trade
    published at 00:00:01 holds a row on the next day, which outlives the file's own day."""
    post = BY_ID["lse-post"]
    header, first = POST_UK.splitlines()[:2]
    store(conn, post, POST_FILE, POST_UK)
    late = first.replace("2026-01-05T10:01:00", "2026-01-06T00:00:01")
    store(
        conn,
        post,
        "XLON-post-2026-01-05T23_59.csv",
        f"{header}\n{first.replace('10:01:00', '23:59:59')}\n{late}\n",
    )
    assert listed(conn) == {"lse-post": [(date(2026, 1, 6), 1, 1), (date(2026, 1, 5), 2, 6)]}

    drop_before(conn, "trades", "2026-01-06")
    assert listed(conn) == {"lse-post": [(date(2026, 1, 6), 1, 1)]}
    rows = queries.rows(conn, post, *queries.window(date(2026, 1, 6), None, None), None, 10)
    assert [len(part["rows"]) for part in rows["parts"]] == [1]


def before_file_days(conn) -> None:
    """Back to a database from before file_days: no entries, no files.days_recorded and nothing
    that refuses an older collector."""
    conn.execute("DELETE FROM file_days")
    conn.execute("DROP TRIGGER files_refuse_older_collector ON files")
    conn.execute("ALTER TABLE files DROP COLUMN days_recorded")


def undescribed(conn) -> list[dict]:
    """Back to a database part way through the upgrade to file_days: the column is there and
    nothing is described yet. Returns the entries that were there."""
    entries = conn.execute("SELECT * FROM file_days ORDER BY feed, name, day").fetchall()
    conn.execute("DELETE FROM file_days")
    conn.execute("ALTER TABLE files ALTER COLUMN days_recorded DROP NOT NULL")
    conn.execute("UPDATE files SET days_recorded = NULL")
    return entries


def legacy_store(conn, feed, name: str, text: str) -> None:
    """Take a file in as a collector from before file_days did: a files row without
    days_recorded and the rows, in one transaction, and no file_days entries."""
    parsed = ingest.parse(text, feed, name)
    m = ingest.NAME.fullmatch(name)
    with conn.transaction(), conn.cursor() as cur:
        cur.execute(
            "INSERT INTO files (feed, name, day, minute, header, rows) VALUES (%s, %s, %s, %s, %s, %s)",
            [feed.id, name, m[2], f"{m[3]}:{m[4]}", parsed.header, len(parsed.rows)],
        )
        with cur.copy(f"COPY quotes ({', '.join(ingest.QUOTE_COLUMNS)}) FROM STDIN") as copy:
            for row in parsed.rows:
                copy.write_row(row)


def test_upgrading_describes_the_rows_already_held(conn, store):
    """A database from before file_days: migrating describes the rows it holds, once, also of
    files an earlier collector took in up to the moment the migration runs."""
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    store(conn, pre, PRE_FILE, PRE)
    store(conn, pre, "XLON-pre-2026-01-06T10_00.csv", pre_on("2026-01-06"))
    store(conn, post, POST_FILE, POST_UK)
    before = conn.execute("SELECT * FROM file_days ORDER BY feed, name, day").fetchall()
    assert len(before) == 3

    drop_before(conn, "quotes", "2026-01-06")
    before_file_days(conn)
    legacy_store(conn, pre, "XLON-pre-2026-01-06T10_05.csv", pre_on("2026-01-06").replace("10:00:", "10:05:"))
    migrate.migrate(conn, None)
    after = conn.execute("SELECT * FROM file_days ORDER BY feed, name, day").fetchall()
    assert [r for r in after if r["name"] != "XLON-pre-2026-01-06T10_05.csv"] == [
        r for r in before if r["day"] != date(2026, 1, 5) or r["feed"] != "lse-pre"
    ]
    assert listed(conn) == {"lse-pre": [(date(2026, 1, 6), 2, 6)], "lse-post": [(date(2026, 1, 5), 1, 5)]}
    assert count(conn, "SELECT count(*) AS n FROM files WHERE NOT days_recorded") == 0


def test_a_collector_from_before_file_days_cannot_take_a_file_in_after_the_upgrade(conn, store):
    """Its file would hold rows the listing never counts. Its load fails whole instead, with a
    message that says what to do, and a current collector takes the file in."""
    pre = BY_ID["lse-pre"]
    store(conn, pre, PRE_FILE, PRE)
    before_file_days(conn)
    migrate.migrate(conn, None)

    late = "XLON-pre-2026-01-05T10_05.csv"
    with pytest.raises(psycopg.errors.ObjectNotInPrerequisiteState, match="collector older than") as refused:
        legacy_store(conn, pre, late, PRE.replace("10:00:", "10:05:"))
    assert late in str(refused.value)
    assert "Restart the collector" in refused.value.diag.message_hint
    assert count(conn, "SELECT count(*) AS n FROM quotes WHERE file = %s", late) == 0

    store(conn, pre, late, PRE.replace("10:00:", "10:05:"))
    assert listed(conn) == {"lse-pre": [(date(2026, 1, 5), 2, 6)]}


def test_raw_rows_are_shown_under_the_header_of_their_own_file(conn, store):
    pre = BY_ID["lse-pre"]
    header, *lines = PRE.splitlines()
    store(conn, pre, PRE_FILE, PRE)
    # The next minute the feed adds a column in the middle and moves the ISIN to the front.
    moved = "instrumentIdentificationCode;" + header.replace(
        ";orderBookType;instrumentIdentificationCode", ";extra;orderBookType"
    )
    later = [
        "ZZ0000000001;" + line.replace("10:00:", "10:01:").replace(";3;ZZ0000000001", ";x;3")
        for line in lines
        if line.endswith("ZZ0000000001")
    ]
    store(conn, pre, "XLON-pre-2026-01-05T10_01.csv", "\n".join([moved, *later]) + "\n")
    refresh(conn)

    page = queries.rows(conn, pre, *WHOLE, "ZZ0000000001", 10)
    assert page["total"] == 4
    first, second = page["parts"]
    assert first["columns"] == header.split(";") and len(first["rows"]) == 2
    assert all(
        dict(zip(first["columns"], r, strict=True))["instrumentIdentificationCode"] == "ZZ0000000001"
        for r in first["rows"]
    )
    assert second["columns"] == moved.split(";") and len(second["rows"]) == 2
    for r in second["rows"]:
        cells = dict(zip(second["columns"], r, strict=True))
        assert (cells["instrumentIdentificationCode"], cells["extra"], cells["orderBookType"]) == (
            "ZZ0000000001",
            "x",
            "3",
        )


PRE_HEADER = PRE.splitlines()[0]


def pre_minute(minute: int, lines: list[tuple[str, str]]) -> tuple[str, str]:
    """A quotes file for 10:MM on 2026-01-05 with one line per (time "HH:MM:SS.ffffff", id): the id
    is the line's instrumentId, which these tests use to tell lines apart."""
    body = [
        f"2026-01-05T{at}000Z;{line_id};5;0;100.00;0;500;0;100.50;0;400;3;ZZ{int(line_id) % 97:010d}"
        for at, line_id in lines
    ]
    return f"XLON-pre-2026-01-05T10_{minute:02d}.csv", "\n".join([PRE_HEADER, *body]) + "\n"


def page_ids(page: dict) -> list[str]:
    return [r[1] for part in page["parts"] for r in part["rows"]]


def walk(conn, feed, cursor, between=lambda: None, isin=None, limit=4) -> list[str]:
    """Every page from `cursor` onward in its direction, calling `between` between pages; the
    ids in the order shown, oldest first."""
    pages, backward = [], cursor is not None and cursor.before
    while True:
        page = queries.rows(conn, feed, *WHOLE, isin, limit, cursor)
        pages.append(page_ids(page))
        token = page["prev"] if backward else page["next"]
        if token is None:
            break
        between()
        cursor = queries.parse_cursor(token)
    return [i for p in (reversed(pages) if backward else pages) for i in p]


def arrivals(conn, store, feed, minutes: list[int]):
    """Called between pages: each call takes in the file of the next of `minutes`, with lines
    before, at and after the place paging has reached."""
    todo = iter(minutes)

    def arrive() -> None:
        minute = next(todo, None)
        if minute is not None:
            at = [f"10:{m:02d}:{s:02d}.000001" for m in (0, minute, 8) for s in (10, 30)]
            store(conn, feed, *pre_minute(minute, [(t, str(10_000 * minute + i)) for i, t in enumerate(at)]))

    return arrive


def test_rows_page_by_cursor_without_duplicates_or_gaps_while_rows_arrive(conn, store):
    pre = BY_ID["lse-pre"]
    # Lines of one instant in several files and in one file, so the file and the line break ties.
    for minute, first in ((0, 100), (2, 200), (4, 400)):
        lines = [(f"10:{minute:02d}:{s:02d}.000001", str(first + s)) for s in range(0, 50, 5)]
        lines.append(("10:00:30.000001", str(first + 99)))
        store(conn, pre, *pre_minute(minute, lines))
    held = {r["id"] for r in conn.execute("SELECT split_part(raw, ';', 2) AS id FROM quotes")}

    def in_order() -> list[str]:
        return [
            r["id"]
            for r in conn.execute("SELECT split_part(raw, ';', 2) AS id FROM quotes ORDER BY ts, file, line")
        ]

    for direction in (None, queries.LAST):
        minutes = [1, 3, 5, 6, 7, 8] if direction is None else [9, 11, 13, 15, 17, 19]
        seen = walk(conn, pre, direction, arrivals(conn, store, pre, minutes))
        order = in_order()
        assert len(seen) == len(set(seen)), "a row was shown twice"
        assert seen == sorted(seen, key=order.index), "pages are out of order"
        assert held <= set(seen), "a row held before paging began was skipped"
        held = set(order)

    # Pages either side of one reached by `next` lead back to where they came from.
    first = queries.rows(conn, pre, *WHOLE, None, 5)
    second = queries.rows(conn, pre, *WHOLE, None, 5, queries.parse_cursor(first["next"]))
    back = queries.rows(conn, pre, *WHOLE, None, 5, queries.parse_cursor(second["prev"]))
    assert page_ids(back) == page_ids(first) and back["prev"] is None and first["prev"] is None
    last = queries.rows(conn, pre, *WHOLE, None, 5, queries.parse_cursor(first["last"]))
    assert page_ids(last) == in_order()[-5:] and last["next"] is None and last["prev"] is not None


def test_one_instruments_rows_page_by_cursor(conn, store):
    pre = BY_ID["lse-pre"]
    store(conn, pre, *pre_minute(0, [(f"10:00:{s:02d}.000001", str(97 + s)) for s in range(20)]))
    store(conn, pre, *pre_minute(1, [(f"10:00:{s:02d}.000001", str(194 + s)) for s in range(20)]))
    isin = "ZZ0000000000"  # the ids 97 and 194
    whole = walk(conn, pre, None, isin=isin, limit=1)
    assert whole == ["97", "194"]
    assert walk(conn, pre, queries.LAST, isin=isin, limit=1) == whole


def plan_of(conn, feed, isin, cursor, limit=200) -> list[dict]:
    sql, p = queries._rows_sql(feed, *WHOLE, isin, None, cursor, limit)
    [[plan]] = conn.execute("EXPLAIN (FORMAT JSON) " + sql, p, prepare=False).fetchone().values()
    nodes, todo = [], [plan["Plan"]]
    while todo:
        n = todo.pop()
        nodes.append(n)
        todo.extend(n.get("Plans", []))
    return nodes


def test_a_deep_page_is_read_from_the_index_not_by_counting_rows(conn, store):
    """The feed paged is one of several in the chunk, as when several venues are collected; the
    feed's rows from the cursor on come straight from quotes_rows. The columnstore policy is
    held off: it would compress this past day's chunk under the test."""
    quiet(conn)
    for feed, n in (("lse-pre", 300), ("trq-uk-pre", 4_000)):
        for minute in range(10):
            lines = [
                (f"10:{minute:02d}:{i * 60 // n:02d}.{i:06d}", str(10_000 * minute + i)) for i in range(n)
            ]
            store(conn, BY_ID[feed], *pre_minute(minute, lines))
    conn.execute("ANALYZE quotes")
    pre = BY_ID["lse-pre"]
    deep = queries.RowKey(datetime(2026, 1, 5, 10, 8, 30, tzinfo=UTC), "XLON-pre-2026-01-05T10_08.csv", 150)
    for cursor in (None, queries.Cursor(False, deep), queries.Cursor(True, deep), queries.LAST):
        nodes = plan_of(conn, pre, None, cursor)
        chunks = [n for n in nodes if n.get("Relation Name", "").startswith("_hyper_")]
        assert chunks and all(n.get("Index Name", "").endswith("_quotes_rows") for n in chunks), (
            cursor,
            chunks,
        )
        # The cursor bounds the index scan, so the scan starts at the page; as a filter after the
        # scan it would read every row before the page first.
        if cursor is not None and cursor.key is not None:
            bound = f"(ROW(ts, file, line) {'<' if cursor.before else '>'} ROW("
            assert all(bound in n.get("Index Cond", "") for n in chunks), (cursor, chunks)
            assert not any("ROW(ts" in n.get("Filter", "") for n in chunks), (cursor, chunks)
        assert not [n for n in nodes if "Sort" in n["Node Type"] and n.get("Plan Rows", 0) > 201], cursor
    for cursor in (None, queries.Cursor(False, deep)):
        nodes = plan_of(conn, pre, "ZZ0000000005", cursor)
        assert "Seq Scan" not in {n["Node Type"] for n in nodes}


class _Pool:
    """A new connection per request, as the API's pool hands them out."""

    def connection(self) -> psycopg.Connection:
        return connect()


def test_the_benchmark_generates_days_and_replays_every_call_of_the_explorer(conn, store):
    feeds = [BY_ID["lse-pre"], BY_ID["lse-post"]]
    days = [date(2026, 1, 5), date(2026, 1, 6)]
    # 80 instruments over 3 minutes: 240 rows a day, more than a page of rows, so it pages on.
    loaded = bench.generate(conn, feeds, days, instruments=80, minutes=3)
    assert (loaded.files, loaded.rows) == (12, 12 * 80)
    assert (
        count(conn, "SELECT count(*) AS n FROM quotes")
        == count(conn, "SELECT count(*) AS n FROM trades")
        == 480
    )
    # Refreshed over the generated days: what the per-minute aggregates hold is materialised.
    for view, n in (("quotes_1m", "updates"), ("trades_1m", "trades")):
        table = conn.execute(
            "SELECT format('%%I.%%I', materialization_hypertable_schema, materialization_hypertable_name) AS t"
            " FROM timescaledb_information.continuous_aggregates WHERE view_name = %s",
            [view],
        ).fetchone()["t"]
        assert count(conn, f"SELECT sum({n})::bigint AS n FROM {table}") == 480
    with pytest.raises(bench.NotSynthetic, match="lse-post already holds 2026-01-06"):
        bench.generate(conn, feeds, [date(2026, 1, 6)], instruments=1, minutes=1)
    assert bench.next_days(conn, feeds, 2) == [date(2026, 1, 7), date(2026, 1, 8)]

    settings = replace(load(ROOT / "examples" / "minimal.toml", {}), feeds=tuple(feeds))
    with TestClient(create_app(settings, pool=_Pool())) as client:
        samples = bench.replay(client, rounds=2, warmup=0)
    result = bench.report(samples, fail_over=None)
    assert result["ok"], [c for c in result["calls"] if c["errors"]]
    assert {c["call"]: c["n"] for c in result["calls"]} == {
        n: 2 if n == "feeds" else 4 for n in bench.TARGETS
    }

    # A file it did not make: the database is not one to generate into any more.
    store(conn, BY_ID["trq-uk-pre"], "XLON-pre-2026-01-05T10_00.csv", PRE)
    with pytest.raises(bench.NotSynthetic, match="did not make"):
        bench.generate(conn, feeds, [date(2026, 1, 9)], instruments=1, minutes=1)
    assert count(conn, "SELECT count(*) AS n FROM files WHERE day = '2026-01-09'") == 0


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

    assert queries.rows(conn, post, *WHOLE, "ZZ0000000001", 10, None, "EUR")["total"] == 1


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


def together(*statements: str) -> None:
    """Runs each statement on a connection of its own, all released at once; a statement's error
    (a deadlock, say) fails the test."""
    start = threading.Barrier(len(statements), timeout=20)
    errors: list[Exception] = []

    def run(statement: str) -> None:
        try:
            with connect() as c:
                start.wait()
                c.execute(statement)
        except Exception as e:  # noqa: BLE001 - re-raised on the joining thread
            start.abort()
            errors.append(e)

    threads = [threading.Thread(target=run, args=(s,), daemon=True) for s in statements]
    for t in threads:
        t.start()
    for t in threads:
        t.join(60)
    assert not any(t.is_alive() for t in threads), "a statement did not finish"
    if errors:
        raise ExceptionGroup("concurrent statements failed", errors)


def compression_jobs(conn) -> list[int]:
    """The jobs that convert chunks of quotes and trades to the columnstore."""
    return [
        r["job_id"]
        for r in conn.execute(
            "SELECT job_id FROM timescaledb_information.jobs"
            " WHERE proc_name IN ('policy_compression', 'compress_old_chunks') ORDER BY job_id"
        )
    ]


def test_an_upgrade_replaces_the_columnstore_policies_with_serving_compression(bare):
    migrate.apply_schema(bare, (Path(__file__).parent / "sql" / "schema_before_versions.sql").read_text())
    assert len(compression_jobs(bare)) == 2  # TimescaleDB's policies, one per table
    migrate.migrate(bare, None)
    migrate.migrate(bare, None)
    jobs = bare.execute(
        "SELECT proc_schema, proc_name, config FROM timescaledb_information.jobs"
        " WHERE proc_name IN ('policy_compression', 'compress_old_chunks')"
    ).fetchall()
    assert jobs == [
        {"proc_schema": "serving", "proc_name": "compress_old_chunks", "config": {"after": "1 day"}}
    ]


COMPRESS = 'CALL serving.compress_old_chunks(0, \'{"after": "1 day"}\')'


def chunk_state(conn, chunk: str) -> dict:
    """A chunk's columnstore status bits (1 compressed, 8 partial: rows added since) and its
    compressed table with the transaction ids of that table's rows, which change when it is
    rewritten. Read from TimescaleDB's catalog: no public view tells a partial chunk apart."""
    row = conn.execute(
        "SELECT c.status, s.compress_relid::text AS compressed FROM _timescaledb_catalog.chunk c"
        " JOIN _timescaledb_catalog.compression_settings s ON s.relid = c.relid WHERE c.relid = %s::regclass",
        [chunk],
    ).fetchone()
    xmins = sorted(r["x"] for r in conn.execute(f"SELECT xmin::text AS x FROM {row['compressed']}"))
    return {"status": row["status"], "compressed": row["compressed"], "xmins": xmins}


def test_compression_rewrites_a_chunk_only_when_it_took_rows_since(conn, store):
    """Old chunks go to the columnstore; a later run leaves them as they are, and compresses again
    only a chunk a late file added rows to."""
    quiet(conn)
    pre = BY_ID["lse-pre"]
    store(conn, pre, PRE_FILE, PRE)
    chunk = conn.execute("SELECT show_chunks('quotes')::text AS name").fetchone()["name"]
    conn.execute(COMPRESS)
    first = chunk_state(conn, chunk)
    assert first["status"] & 1 and not first["status"] & 8
    conn.execute(COMPRESS)
    assert chunk_state(conn, chunk) == first, "an unchanged chunk was compressed again"

    store(conn, pre, "XLON-pre-2026-01-05T10_01.csv", PRE.replace("T10:00:", "T10:01:"))
    assert chunk_state(conn, chunk)["status"] & 8
    conn.execute(COMPRESS)
    again = chunk_state(conn, chunk)
    assert again["status"] & 1 and not again["status"] & 8
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 6


def test_retention_and_compression_at_the_same_time_cannot_deadlock(conn, store):
    """The retention job and the jobs that compress chunks, started together over three days of
    rows not yet compressed, twenty rounds: both finish every time and the old rows are gone."""
    quiet(conn)  # only the runs below
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    header, first = POST_UK.splitlines()[:2]
    jobs = compression_jobs(conn)
    assert jobs
    for round in range(20):
        for day in ("2026-01-05", "2026-01-06", "2026-01-07"):
            store(conn, pre, f"XLON-pre-{day}T10_{round:02d}.csv", pre_on(day))
            trade = first.replace("2026-01-05", day)
            store(conn, post, f"XLON-post-{day}T10_{round:02d}.csv", f"{header}\n{trade}\n")
        together(
            "CALL serving.drop_old_days(0, '{\"days\": 1}')",
            *(f"CALL run_job({job})" for job in jobs),
        )
        assert count(conn, "SELECT count(*) AS n FROM quotes") == 0
        assert count(conn, "SELECT count(*) AS n FROM trades") == 0
        assert count(conn, "SELECT count(*) AS n FROM serving.quotes_day") == 0
        assert count(conn, "SELECT count(*) AS n FROM serving.trades_day") == 0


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


def test_a_failed_rebuild_leaves_a_job_someone_unscheduled_unscheduled(conn):
    """Only the aggregate's jobs that were scheduled are scheduled again after a failed rebuild."""
    jobs = scheduled(conn, "trades_1m")
    conn.execute("SELECT alter_job(%s, scheduled => false)", [jobs[0][0]])
    before = scheduled(conn, "trades_1m")
    conn.execute("ALTER TABLE aggregate_definitions ADD CHECK (name <> 'trades_1m') NOT VALID")
    sql = (migrate.SQL / "aggregates" / "trades_1m.sql").read_text()
    with pytest.raises(migrate.AggregateError, match="trades_1m"):
        migrate.apply_aggregate(conn, "trades_1m", sql.replace("AS high", "AS peak"))
    assert scheduled(conn, "trades_1m") == before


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


def test_a_whole_day_in_one_call_answers_what_the_separate_queries_do(conn, store):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    header_only = PRE.splitlines()[0] + "\n"
    for minute, text in (("10_00", PRE), ("10_01", header_only), ("10_04", PRE)):
        store(conn, pre, f"XLON-pre-2026-01-05T{minute}.csv", text)
    store(conn, post, POST_FILE, POST_UK)
    day = date(2026, 1, 5)

    for feed, sort in ((pre, "updates"), (post, "notional")):
        whole = queries.day(conn, feed, day, 1)
        assert whole["summary"] == queries.summary(conn, feed, *WHOLE)
        assert whole["coverage"] == queries.coverage(conn, feed, day)
        ranking = queries.instruments(conn, feed, *WHOLE, "", "", True, 1, 0)
        assert whole["instruments"] == {"sort": sort, "desc": True} | ranking
        assert ranking["total"] > 1 and len(ranking["items"]) == 1  # the first page only
    assert queries.day(conn, pre, day, 1)["coverage"]["missing"] == 2
    # The connection is usable after the pipeline, and a day without data is empty, not an error.
    empty_day = queries.day(conn, post, date(2026, 1, 7), 10)
    assert empty_day["summary"]["rows"] == 0 and empty_day["instruments"]["total"] == 0
    assert empty_day["coverage"]["expected"] == 0


@pytest.mark.parametrize("feed", ["lse-pre", "lse-post"])
def test_a_whole_day_is_one_round_trip_to_the_database(conn, store, tmp_path, feed):
    """From libpq's trace: the client sends every statement and the one Sync before it receives
    anything, so it waits once. (Closing the pipeline also sends a Flush after the Sync, which
    adds no wait; a read inside the pipeline would instead receive results before the Sync.)"""
    store(conn, BY_ID["lse-pre"], PRE_FILE, PRE)
    store(conn, BY_ID["lse-post"], POST_FILE, POST_UK)
    trace = tmp_path / "libpq.trace"
    with trace.open("w") as out:
        conn.pgconn.trace(out.fileno())
        conn.pgconn.set_trace_flags(pq.Trace.SUPPRESS_TIMESTAMPS | pq.Trace.REGRESS_MODE)
        try:
            queries.day(conn, BY_ID[feed], date(2026, 1, 5), 10)
        finally:
            conn.pgconn.untrace()
    # A message is a line "F|B<tab>length<tab>type..."; a statement's own newlines continue it.
    lines = trace.read_text().splitlines()
    messages = [tuple(line.split("\t")[::2][:2]) for line in lines if line[:2] in ("F\t", "B\t")]
    first_received = next(i for i, (side, _) in enumerate(messages) if side == "B")
    before, after = messages[:first_received], messages[first_received:]
    assert [m for _, m in before].count("Execute") >= 5 and ("F", "Sync") in before, messages
    assert {m for side, m in after if side == "F"} <= {"Flush"}, messages
    assert [m for _, m in messages].count("Sync") == 1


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


def test_sizes_without_data_has_no_daily_average_or_raw_share(conn):
    report = sizes.report(conn)
    for name in ("files", "file_days", *migrate.RETAINED):
        assert report[name]["days_held"] == 0 and report[name]["per_day"] is None
    for name in ("quotes", "trades"):
        assert report[name]["chunks"] == []
        assert report[name]["rows_measured"] == 0 and report[name]["raw_share"] is None
        assert report[name]["before_bytes"] is report[name]["after_bytes"] is None


def stored_share(conn, relation: str, rows: str = "count(*)") -> dict:
    return conn.execute(
        f"""SELECT {rows} AS rows, sum(pg_column_size(raw))::float8 / sum(pg_column_size(t)) AS share,
                   sum(pg_column_size(raw)) AS raw_bytes, sum(pg_column_size(t)) AS row_bytes
            FROM {relation} t"""
    ).fetchone()


def compressed_relation(conn, chunk: str) -> str:
    return conn.execute(
        "SELECT compress_relid::text AS name FROM _timescaledb_catalog.compression_settings"
        " WHERE relid = %s::regclass",
        [chunk],
    ).fetchone()["name"]


def fill_quotes(conn) -> list[str]:
    """Two days of quotes in two segments whose `raw` widths differ by day; the first day's chunk
    is compressed. Returns the two chunks, oldest first."""
    quiet(conn)  # no compression but the one below
    for day, width in [("2026-01-05", 200), ("2026-01-08", 1000)]:
        conn.execute(
            """INSERT INTO quotes (ts, feed, isin, file, line, raw)
               SELECT %s::timestamp AT TIME ZONE 'UTC', 'example', CASE WHEN i <= 1200 THEN 'A' ELSE 'B' END,
                      'quotes.csv', i, repeat('x', CASE WHEN i <= 1200 THEN 10 ELSE %s END)
               FROM generate_series(1, 2000) i""",
            [day, width],
        )
    chunks = [r["name"] for r in conn.execute("SELECT show_chunks('quotes')::text AS name ORDER BY 1")]
    old = conn.execute(
        "SELECT show_chunks('quotes', older_than => '2026-01-06 00:00Z'::timestamptz)::text AS name"
    ).fetchone()["name"]
    conn.execute("CALL convert_to_columnstore(%s::regclass)", [old])
    return [old, *(c for c in chunks if c != old)]


def test_sizes_measures_each_chunk_as_stored(conn):
    old, new = fill_quotes(conn)
    quotes = sizes.report(conn)["quotes"]
    first, last = quotes["chunks"]
    # The compressed day is read in its compressed form: batches, `raw` compressed.
    expected = stored_share(conn, compressed_relation(conn, old), "sum(_ts_meta_count)")
    assert first["day"] == "2026-01-05" and first["measured"] == "compressed"
    assert first["rows_measured"] == expected["rows"] == 2000
    assert first["raw_share"] == pytest.approx(expected["share"])
    # Read through TimescaleDB, the same day would be decompressed and larger.
    assert first["row_bytes"] < stored_share(conn, old)["row_bytes"]
    expected = stored_share(conn, new)
    assert last["day"] == "2026-01-08" and last["measured"] == "rows"
    assert last["rows_measured"] == 2000
    assert last["raw_share"] == pytest.approx(expected["share"])

    # The table's figures are the sums of its listed chunks, chosen explicitly.
    assert quotes["rows_measured"] == 4000
    for key in ("raw_bytes", "row_bytes"):
        assert quotes[key] == first[key] + last[key]
    assert quotes["raw_share"] == pytest.approx(quotes["raw_bytes"] / quotes["row_bytes"])


def test_sizes_measures_a_late_row_after_compression_without_decompressing(conn):
    old, _ = fill_quotes(conn)
    conn.execute(
        """INSERT INTO quotes (ts, feed, isin, file, line, raw)
           VALUES ('2026-01-05 12:00Z', 'example', 'A', 'late.csv', 1, repeat('y', 50))"""
    )
    status = conn.execute("SELECT status FROM _timescaledb_catalog.chunk WHERE relid = %s::regclass", [old])
    assert status.fetchone()["status"] & 8  # partially compressed
    first = sizes.report(conn)["quotes"]["chunks"][0]
    batches = stored_share(conn, compressed_relation(conn, old), "sum(_ts_meta_count)")
    late = stored_share(conn, f"ONLY {old}")
    assert late["rows"] == 1
    assert first["measured"] == "compressed"
    assert first["rows_measured"] == batches["rows"] + 1 == 2001
    for key in ("raw_bytes", "row_bytes"):
        assert first[key] == batches[key] + late[key]
    # Read through TimescaleDB, the day would be decompressed and larger.
    assert first["row_bytes"] < stored_share(conn, old)["row_bytes"]


def test_sizes_for_one_day_or_from_a_day(conn):
    fill_quotes(conn)
    whole = sizes.report(conn)["quotes"]
    for since, until, days in [
        (date(2026, 1, 8), date(2026, 1, 8), ["2026-01-08"]),
        (date(2026, 1, 5), date(2026, 1, 5), ["2026-01-05"]),
        (date(2026, 1, 6), None, ["2026-01-08"]),
        (date(2026, 1, 9), None, []),
    ]:
        quotes = sizes.report(conn, since=since, until=until)["quotes"]
        assert [c["day"] for c in quotes["chunks"]] == days
        assert quotes["rows_measured"] == 2000 * len(days)
        for key in ("raw_bytes", "row_bytes"):
            assert quotes[key] == sum(c[key] for c in quotes["chunks"])
        if days:
            assert quotes["raw_share"] == pytest.approx(quotes["chunks"][0]["raw_share"])
        else:
            assert quotes["raw_share"] is None
        # Sizes, days held and compression always describe the whole table.
        for key in ("total_bytes", "days_held", "compressed_chunks", "before_bytes", "per_day"):
            assert quotes[key] == whole[key]
    assert whole["days_held"] == 2 and whole["compressed_chunks"] == 1


def test_sizes_skips_a_chunk_dropped_after_it_was_listed(conn):
    with conn.cursor(row_factory=dict_row) as cur:
        chunk = {"chunk_schema": "_timescaledb_internal", "chunk_name": "_hyper_0_0_chunk"}
        assert sizes._measure(cur, chunk) is None


def test_sizes_rejects_non_daily_chunks(conn, store):
    conn.execute("SELECT set_chunk_time_interval('quotes', INTERVAL '7 days')")
    store(conn, BY_ID["lse-pre"], PRE_FILE, PRE)
    with pytest.raises(ValueError, match="quotes.*UTC day"):
        sizes.report(conn)


def test_sizes_with_compressed_and_uncompressed_days(conn, store, monkeypatch, capsys, tmp_path):
    quiet(conn)  # no compression but the one below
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
        "file_days",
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
    for name in ("files", "file_days", *migrate.RETAINED):
        row = report[name]
        assert row["table_bytes"] > 0
        days = 1 if name.startswith("trades") else 2
        assert row["days_held"] == days
        assert row["per_day"]["total_bytes"] == row["total_bytes"] / days
    assert quotes["rows_measured"] == 6 and report["trades"]["rows_measured"] == 5
    assert first["measured"] == "compressed" and last["measured"] == "rows"
    for name in ("quotes", "trades"):
        row = report[name]
        assert sum(c["total_bytes"] for c in row["chunks"]) <= row["total_bytes"]
        for key in ("rows_measured", "raw_bytes", "row_bytes"):
            assert row[key] == sum(c[key] for c in row["chunks"])
        assert not {"sample_rows", "raw_share_estimate", "raw_share_sampling_error"} & row.keys()
    trades = report["trades"]
    share = stored_share(conn, "trades")["share"]
    assert trades["raw_share"] == trades["chunks"][0]["raw_share"] == pytest.approx(share)
    assert report["trades"]["before_bytes"] is report["trades"]["after_bytes"] is None

    monkeypatch.setattr(sys, "argv", ["markets-sizes"])
    sizes.main()
    text = capsys.readouterr().out
    assert "quotes_1m" in text and "1 compressed  1 uncompressed" in text
    assert "aggregates use source days" in text
    assert "compressed chunks only" in text
    assert "Days listed and measured: every day" in text and "compressed form" in text
    assert "sampling" not in text.lower()
    assert "on-disk" in text.lower()
    lines = text.splitlines()
    index = next(i for i, line in enumerate(lines) if line.startswith("quotes "))
    assert lines[index + 1].split()[:4] == ["average", "per", "day", f"{quotes['total_bytes'] / 2:,.0f}"]
    daily = next(line for line in lines if line.startswith("2026-01-08"))
    assert daily.split()[:3] == ["2026-01-08", "no", f"{last['total_bytes']:,}"]
    assert daily.split()[-2:] == ["rows", f"{last['raw_share']:.1%}"]

    # One day only, and the statement timeout the session runs under.
    monkeypatch.setattr(sys, "argv", ["markets-sizes", "--day", "2026-01-08", "--timeout", "7"])
    timeouts = []
    report = sizes.report

    def watched(conn, **days):
        timeouts.append(conn.execute("SHOW statement_timeout").fetchone()[0])
        return report(conn, **days)

    monkeypatch.setattr(sizes, "report", watched)
    sizes.main()
    text = capsys.readouterr().out
    assert timeouts == ["7s"]
    assert "Days listed and measured: on 2026-01-08" in text
    assert [line.split()[0] for line in text.splitlines() if line.startswith("2026-")] == ["2026-01-08"]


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
    # Corrections awaiting review change no summary either.
    assert summaries(conn) == recomputed(conn)
    assert conn.execute("SELECT sum(updates) AS n FROM serving.quotes_day").fetchone()["n"] == 3
    assert collect.discover(conn, client, settings, date(2026, 1, 7), after)[0] == []


def test_upgrading_leaves_unknown_original_metadata_unset(bare, store, caplog):
    migrate.apply_schema(bare, (Path(__file__).parent / "sql" / "schema_before_versions.sql").read_text())
    bare.execute(
        "INSERT INTO files (feed, name, day, header, rows) VALUES ('lse-pre', %s, '2026-01-05', '{}', 0)",
        [PRE_FILE],
    )
    migrate.migrate(bare, None)
    assert store(bare, BY_ID["lse-pre"], PRE_FILE, PRE) is None
    assert "unknown predecessor digest, version 2 awaits review" in caplog.text
    assert "changed original" not in caplog.text
    caplog.clear()
    assert store(bare, BY_ID["lse-pre"], PRE_FILE, PRE) is None
    assert "awaits review" not in caplog.text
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
    assert store(bare, BY_ID["lse-pre"], PRE_FILE, PRE + "\n") is None
    assert "changed original, version 3 awaits review" in caplog.text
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
    assert len(pending) == 1 and pending[0]["remote_sha256"] is None and pending[0]["put_at"]
    assert pending[0]["sha256"] == hashlib.sha256(expected[failed]).hexdigest()

    # The object already exists on the next pass. Verify it and do not replace it.
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert puts[3:] == [failed]
    rows = conn.execute("SELECT * FROM kept_originals").fetchall()
    assert {r["source"] for r in rows} == {"files", "file_versions", "unloaded_originals"}
    assert all(r["uploaded_at"] and r["sha256"] == r["remote_sha256"] and r["put_at"] for r in rows)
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


def bare_object(bucket, monkeypatch, content: bytes, modified: datetime, puts: list) -> None:
    """A bucket already holding `content` without x-amz-meta-sha256 or a store SHA-256."""

    def put_object(**params):
        puts.append(params["Key"])
        error = {"HTTPStatusCode": 412, "RetryAttempts": 0}
        raise ClientError({"ResponseMetadata": error}, "PutObject")

    def head_object(**params):
        etag = f'"{hashlib.md5(content).hexdigest()}"'
        return {"ContentLength": len(content), "ETag": etag, "LastModified": modified}

    monkeypatch.setattr(bucket.client, "put_object", put_object)
    monkeypatch.setattr(bucket.client, "head_object", head_object)


def test_a_first_put_claimed_by_another_uploader_is_left_to_it(conn, store, tmp_path, monkeypatch):
    """Two uploaders read the row before either claimed its first PUT. The other one's PUT is
    in the bucket and the store kept no metadata; this one must not take the 412 to its own
    first try as proof that the object predates every PUT."""
    feed = BY_ID["lse-pre"]
    store(conn, feed, PRE_FILE, PRE)
    bucket = uploads.Bucket(
        S3Settings("example-originals", "https://storage.example.com", "us-east-1", "i", "s")
    )
    puts = []
    bare_object(bucket, monkeypatch, PRE.encode(), datetime.now(UTC), puts)
    local = uploads.Record.local

    def claimed_meanwhile(record, root):
        conn.execute("UPDATE files SET put_at = now() WHERE put_at IS NULL")
        return local(record, root)

    monkeypatch.setattr(uploads.Record, "local", claimed_meanwhile)
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert conn.execute("SELECT uploaded_at FROM files").fetchone()["uploaded_at"] is None


def test_a_receipt_follows_an_original_loaded_while_it_was_verified(conn, tmp_path, monkeypatch):
    """The original moves from unloaded_originals to files during its upload; the receipt
    must land on the row it moved to, or the next round could never verify it again."""
    feed = BY_ID["lse-pre"]
    ref = dmd.FileRef(PRE_FILE, "key", "2026-01-05", "10:00")
    original = ingest.land(tmp_path, feed, ref, PRE.encode())
    conn.execute(
        "INSERT INTO unloaded_originals (feed, name, day, sha256, bytes) VALUES (%s, %s, %s, %s, %s)",
        (feed.id, PRE_FILE, date(2026, 1, 5), original.sha256, len(original.content)),
    )
    bucket = uploads.Bucket(
        S3Settings("example-originals", "https://storage.example.com", "us-east-1", "i", "s")
    )

    def upload(key, path, digest, size, *, put_at):
        ingest.store(conn, original)
        return digest

    monkeypatch.setattr(bucket, "upload", upload)
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    row = conn.execute("SELECT uploaded_at, remote_sha256, put_at FROM files").fetchone()
    assert row["uploaded_at"] and row["put_at"] and row["remote_sha256"] == original.sha256


@pytest.mark.parametrize("uploaded", [True, False])
@pytest.mark.parametrize("table", ["files", "file_versions"])
def test_a_failed_original_keeps_its_upload_state_when_it_loads(conn, store, tmp_path, table, uploaded):
    """An original that failed to load may be uploaded, or its PUT begun, before a retry loads
    it as the published file or as a correction; what the uploader recorded moves with it."""
    feed = BY_ID["lse-pre"]
    text = PRE if table == "files" else PRE.replace("100.00", "101.00")
    if table == "file_versions":
        store(conn, feed, PRE_FILE, PRE)
    digest = hashlib.sha256(text.encode()).hexdigest()
    put_at = datetime(2026, 1, 6, 12, tzinfo=UTC)
    state = (put_at + timedelta(seconds=1), digest) if uploaded else (None, None)
    conn.execute(
        "INSERT INTO unloaded_originals (feed, name, day, sha256, bytes, uploaded_at, remote_sha256, put_at)"
        " VALUES (%s, %s, %s, %s, %s, %s, %s, %s)",
        (feed.id, PRE_FILE, date(2026, 1, 5), digest, len(text), *state, put_at),
    )
    store(conn, feed, PRE_FILE, text)
    assert count(conn, "SELECT count(*) AS n FROM unloaded_originals") == 0
    row = conn.execute(
        f"SELECT uploaded_at, remote_sha256, put_at FROM {table} WHERE sha256 = %s", [digest]
    ).fetchone()
    assert (row["uploaded_at"], row["remote_sha256"], row["put_at"]) == (*state, put_at)


SERVING = {
    "feed_minute": "feed, minute",
    "quotes_day": "feed, day, isin",
    "trades_day": "feed, day, isin, venue, currency",
}


def rounded(value):
    """Floats rounded, in any nesting: sums taken in another order may differ in the last bits."""
    if isinstance(value, dict):
        return {k: rounded(v) for k, v in value.items()}
    if isinstance(value, list):
        return [rounded(v) for v in value]
    return round(value, 6) if isinstance(value, float) else value


def summaries(conn) -> dict[str, list[dict]]:
    """Every serving row."""
    return {
        table: rounded(conn.execute(f"SELECT * FROM serving.{table} ORDER BY {key}").fetchall())
        for table, key in SERVING.items()
    }


TRADES_HEADER = (
    "tradingDateAndTime;instrumentIdentificationCode;mifidPrice;mifidQuantity;priceCurrency;"
    "venueOfExecution;publicationDateAndTime\n"
)


def trades_file(*lines: str) -> str:
    return TRADES_HEADER + "".join(f"2026-01-05T10:00:00Z;{line}\n" for line in lines)


def test_summaries_equal_a_recomputation_after_inserts_a_retry_and_a_rebuild(conn, store):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    header_only = PRE.splitlines()[0] + "\n"
    store(conn, pre, "XLON-pre-2026-01-05T10_00.csv", PRE)
    store(conn, pre, "XLON-pre-2026-01-05T10_01.csv", header_only)
    store(conn, pre, "XLON-pre-2026-01-05T10_02.csv", PRE.replace("T10:00:", "T10:02:"))
    # Files arrive out of order. 10_03 and 10_04 both publish a trade at 10:03:30: the close is
    # the one from the later file, whichever arrived first. 10_04 also adds another venue and a
    # trade with neither price nor currency.
    store(
        conn,
        post,
        "XLON-post-2026-01-05T10_04.csv",
        trades_file(
            "ZZ0000000001;13;10;GBP;XLON;2026-01-05T10:03:30Z",
            "ZZ0000000001;9;5;GBP;XOFF;2026-01-05T10:04:10Z",
            "ZZ0000000001;;5;;XLON;2026-01-05T10:04:20Z",
        ),
    )
    store(conn, post, POST_FILE, POST_UK)
    # A file that fails to load adds nothing; its retry adds it once.
    broken = trades_file("ZZ0000000001;14;10;GBP;XLON;not a time")
    with pytest.raises(psycopg.Error):
        store(conn, post, "XLON-post-2026-01-05T10_03.csv", broken)
    fixed = trades_file("ZZ0000000001;14;10;GBP;XLON;2026-01-05T10:03:30Z")
    store(conn, post, "XLON-post-2026-01-05T10_03.csv", fixed)
    assert store(conn, post, "XLON-post-2026-01-05T10_03.csv", fixed) is None  # a resend adds nothing

    built = summaries(conn)
    gbp = next(
        r
        for r in built["trades_day"]
        if (r["isin"], r["venue"], r["currency"]) == ("ZZ0000000001", "XLON", "GBP")
    )
    assert (gbp["trades"], gbp["open"], gbp["close"]) == (5, 10, 13)
    assert (gbp["close_file"], gbp["close_line"]) == ("XLON-post-2026-01-05T10_04.csv", 1)
    assert gbp["priced_qty"] == 100 + 50 + 10 + 10 and gbp["qty"] == 100 + 50 + 100 + 10 + 10
    minutes = {r["minute"].astimezone(UTC): r for r in built["feed_minute"] if r["feed"] == pre.id}
    assert {m.strftime("%H:%M"): (r["events"], r["file_lines"]) for m, r in minutes.items()} == {
        "10:00": (3, True),
        "10:01": (0, False),
        "10:02": (3, True),
    }

    assert built == recomputed(conn)
    serving.rebuild(conn, date(2026, 1, 5))
    assert summaries(conn) == built
    for table in SERVING:
        conn.execute(f"DELETE FROM serving.{table}")
    serving.rebuild_all(conn)
    assert summaries(conn) == built

    # The whole day read from the summaries equals the same day read from the per-minute aggregates.
    refresh(conn)
    almost = queries.window(date(2026, 1, 5), "00:00", "23:59")
    for feed in (pre, post):
        day, minutes = queries.summary(conn, feed, *WHOLE), queries.summary(conn, feed, *almost)
        assert rounded(day) == rounded(minutes)
        ranked = [queries.instruments(conn, feed, *w, "", "", True, 100, 0) for w in (WHOLE, almost)]
        assert rounded(ranked[0]) == rounded(ranked[1]) and ranked[0]["total"] > 0


class Recorder:
    """A connection that keeps every statement it runs."""

    def __init__(self, conn):
        self.conn, self.statements = conn, []

    def execute(self, sql, params=None):
        self.statements.append((sql, params))
        return self.conn.execute(sql, params)


def relations(plan) -> set[str]:
    if isinstance(plan, list):
        return set().union(*(relations(p) for p in plan))
    if isinstance(plan, dict):
        found = {plan["Relation Name"]} if "Relation Name" in plan else set()
        return found.union(*(relations(v) for v in plan.values()))
    return set()


def test_whole_day_reads_never_scan_the_rows_or_the_minute_aggregates(conn, store):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    store(conn, pre, PRE_FILE, PRE)
    store(conn, post, POST_FILE, POST_UK)
    refresh(conn)
    recorder = Recorder(conn)
    for feed in (pre, post):
        queries.summary(recorder, feed, *WHOLE)
        queries.instruments(recorder, feed, *WHOLE, "ZZ", "", True, 10, 0)
        queries.coverage(recorder, feed, date(2026, 1, 5))
    read = set()
    for sql, params in recorder.statements:
        plan = conn.execute("EXPLAIN (FORMAT JSON) " + sql, params).fetchone()["QUERY PLAN"]
        read |= relations(plan)
    assert read <= {"feed_minute", "quotes_day", "trades_day", "files", "instruments"}, read


def _key(value) -> tuple:
    return (value is None, value if value is not None else "")


def _sum(values):
    present = [v for v in values if v is not None]
    return sum(present) if present else None


def recomputed(conn) -> dict[str, list[dict]]:
    """The serving rows as they should be, worked out here in Python from the rows and files held,
    without the module's SQL."""

    def utc(t: datetime) -> datetime:
        return t.astimezone(UTC)

    minutes: dict[tuple, dict] = {}

    def minute(feed, at):
        k = (feed, utc(at).replace(second=0, microsecond=0))
        return minutes.setdefault(k, {"feed": k[0], "minute": k[1], "events": 0, "file_lines": None})

    for f in conn.execute("SELECT * FROM files WHERE minute IS NOT NULL"):
        at = minute(f["feed"], datetime.combine(f["day"], f["minute"], UTC))
        at["file_lines"] = bool(at["file_lines"]) or f["rows"] > 0 or f["problems"] is not None

    quotes = defaultdict(list)
    for q in conn.execute("SELECT * FROM quotes"):
        minute(q["feed"], q["ts"])["events"] += 1
        quotes[(q["feed"], utc(q["ts"]).date(), q["isin"])].append(q)
    quotes_day = []
    for (feed, day, isin), rows in quotes.items():
        last = max(rows, key=lambda r: (r["ts"], r["file"], r["line"]))
        quotes_day.append(
            {"feed": feed, "day": day, "isin": isin, "updates": len(rows),
             "first_at": min(r["ts"] for r in rows), "last_at": last["ts"],
             "last_file": last["file"], "last_line": last["line"],
             **{k: last[k] for k in ("bid", "bid_size", "offer", "offer_size")}}
        )  # fmt: skip

    trades = defaultdict(list)
    for t in conn.execute("SELECT * FROM trades"):
        minute(t["feed"], t["published"])["events"] += 1
        trades[(t["feed"], utc(t["published"]).date(), t["isin"], t["venue"], t["currency"])].append(t)
    trades_day = []
    for (feed, day, isin, venue, currency), rows in trades.items():
        priced = sorted(
            (r for r in rows if r["price"] is not None), key=lambda r: (r["published"], r["file"], r["line"])
        )
        first, last = (priced[0], priced[-1]) if priced else ({}, {})
        trades_day.append(
            {"feed": feed, "day": day, "isin": isin, "venue": venue, "currency": currency,
             "trades": len(rows), "qty": _sum(r["qty"] for r in rows),
             "notional": _sum(r["notional"] for r in rows),
             "price_qty": _sum(r["price"] * r["qty"] for r in priced if r["qty"] is not None),
             "priced_qty": _sum(r["qty"] for r in priced),
             "first_at": min(r["published"] for r in rows), "last_at": max(r["published"] for r in rows),
             "high": max((r["price"] for r in priced), default=None),
             "low": min((r["price"] for r in priced), default=None),
             "priced_first_at": first.get("published"), "open_file": first.get("file"),
             "open_line": first.get("line"), "open": first.get("price"),
             "priced_last_at": last.get("published"), "close_file": last.get("file"),
             "close_line": last.get("line"), "close": last.get("price")}
        )  # fmt: skip
    order = {table: [c.strip() for c in key.split(",")] for table, key in SERVING.items()}
    out = {"feed_minute": list(minutes.values()), "quotes_day": quotes_day, "trades_day": trades_day}
    return {
        table: rounded(sorted(rows, key=lambda r, t=table: [_key(r[c]) for c in order[t]]))
        for table, rows in out.items()
    }


def test_a_tie_across_venues_opens_and_closes_in_file_and_line_order(conn, store):
    """Two venues publish at the same moment: the open is the earlier line, the close the later,
    whichever venue sorts first."""
    post = BY_ID["lse-post"]
    text = trades_file(
        "ZZ0000000006;10;100;GBP;XOFF;2026-01-05T10:01:10Z",
        "ZZ0000000006;12;100;GBP;XLON;2026-01-05T10:01:10Z",
        "ZZ0000000007;10;100;GBP;XLON;2026-01-05T10:01:10Z",
        "ZZ0000000007;12;100;GBP;XOFF;2026-01-05T10:01:10Z",
    )
    store(conn, post, POST_FILE, text)
    for isin in ("ZZ0000000006", "ZZ0000000007"):
        item = queries.instruments(conn, post, *WHOLE, isin, "", True, 10, 0)["items"][0]
        assert (item["first_price"], item["last_price"]) == (10, 12), isin


def retention_jobs(conn) -> None:
    """Runs every retention job now, as TimescaleDB would on its schedule."""
    quiet(conn)
    for job in conn.execute(
        "SELECT job_id FROM timescaledb_information.jobs"
        " WHERE proc_name = 'policy_retention' OR proc_schema = 'serving'"
    ).fetchall():
        conn.execute("CALL run_job(%s)", [job["job_id"]])


def test_retention_drops_rows_and_their_summaries_together(conn, store):
    """A day past retention loses its rows and their summaries; a file of that day arriving later
    is summarised on its own. Its coverage stays, as the files table does."""
    post = BY_ID["lse-post"]
    store(conn, post, POST_FILE, POST_UK)  # 2026-01-05, long past 30 days
    migrate.apply_retention(conn, 30)
    retention_jobs(conn)
    assert count(conn, "SELECT count(*) AS n FROM trades") == 0
    assert summaries(conn) == recomputed(conn)
    assert queries.coverage(conn, post, date(2026, 1, 5))["seen"] == 1

    late = trades_file("ZZ0000000001;10;5;GBP;XLON;2026-01-05T10:05:00Z")
    store(conn, post, "XLON-post-2026-01-05T10_05.csv", late)
    assert summaries(conn) == recomputed(conn)
    assert queries.summary(conn, post, *WHOLE)["rows"] == 1


def utc_date(t: datetime) -> date:
    return t.astimezone(UTC).date()


def waiting(conn, pid: int) -> bool:
    row = conn.execute("SELECT wait_event_type FROM pg_stat_activity WHERE pid = %s", [pid]).fetchone()
    return row is not None and row["wait_event_type"] == "Lock"


def in_thread(errors: list):
    """`run(target, connection, *args)` starts target in a daemon thread, keeping its database
    errors in `errors` for the test to assert on."""

    def run(target, c, *args) -> threading.Thread:
        def body():
            try:
                target(c, *args)
            except psycopg.Error as e:  # reported by the test's assertion
                errors.append(e)

        thread = threading.Thread(target=body, daemon=True)
        thread.start()
        return thread

    return run


def wait_for_lock(conn, pid: int, what: str) -> None:
    deadline = time.monotonic() + 20
    while not waiting(conn, pid):
        assert time.monotonic() < deadline, f"{what} did not start"
        time.sleep(0.05)


def test_a_rebuild_holds_back_files_of_its_day_only_and_loses_none(conn, store):
    """While a day is rebuilt, a file of another day loads at once, and a file of that day waits
    and is counted once."""
    post = BY_ID["lse-post"]
    store(conn, post, POST_FILE, POST_UK)
    errors: list[psycopg.Error] = []
    run = in_thread(errors)

    # Closed in reverse order: the blocker first, so a failure here cannot leave the threads stuck.
    with connect() as rebuilder, connect() as loader, connect() as blocker:
        # Hold a row the rebuild must delete, so it stays in progress.
        blocker.execute("BEGIN")
        blocker.execute("SELECT * FROM serving.trades_day WHERE day = '2026-01-05' FOR UPDATE")
        pid = rebuilder.info.backend_pid
        rebuild = run(serving.rebuild, rebuilder, date(2026, 1, 5))
        wait_for_lock(conn, pid, "the rebuild")

        with connect() as other:
            other.execute("SET lock_timeout = '5s'")
            next_day = trades_file("ZZ0000000001;10;5;GBP;XLON;2026-01-06T10:00:10Z")
            store(other, post, "XLON-post-2026-01-06T10_00.csv", next_day)

        same_day = trades_file("ZZ0000000001;11;5;GBP;XLON;2026-01-05T10:05:10Z")
        late = run(store, loader, post, "XLON-post-2026-01-05T10_05.csv", same_day)
        time.sleep(0.5)
        assert late.is_alive(), "a file of the day being rebuilt did not wait"
        blocker.execute("COMMIT")
        rebuild.join(30)
        late.join(30)
        assert not rebuild.is_alive() and not late.is_alive() and errors == []

    assert count(conn, "SELECT count(*) AS n FROM trades") == 5 + 1 + 1
    assert summaries(conn) == recomputed(conn)


def test_a_file_of_an_expired_day_waits_for_retention_and_keeps_its_summaries(conn, store):
    """While the retention job runs, a file of a day it has expired waits; afterwards its rows and
    summaries are both there."""
    post = BY_ID["lse-post"]
    store(conn, post, POST_FILE, POST_UK)  # 2026-01-05, long past 30 days
    migrate.apply_retention(conn, 30)
    quiet(conn)
    job = conn.execute(
        "SELECT job_id FROM timescaledb_information.jobs WHERE proc_schema = 'serving'"
        " AND proc_name = 'drop_old_days'"
    ).fetchone()["job_id"]
    errors: list[psycopg.Error] = []
    run = in_thread(errors)
    with connect() as retention, connect() as loader, connect() as blocker:
        # Hold a summary row of the expired day, so the job stays in progress.
        blocker.execute("BEGIN")
        blocker.execute("SELECT * FROM serving.trades_day WHERE day = '2026-01-05' FOR UPDATE")
        running = run(lambda c: c.execute("CALL run_job(%s)", [job]), retention)
        wait_for_lock(conn, retention.info.backend_pid, "the retention job")

        late = trades_file("ZZ0000000001;10;5;GBP;XLON;2026-01-07T10:00:10Z")
        backfill = run(store, loader, post, "XLON-post-2026-01-07T10_00.csv", late)
        time.sleep(0.5)
        assert backfill.is_alive(), "a file loaded while the retention job ran"
        blocker.execute("COMMIT")
        running.join(30)
        backfill.join(30)
        assert not running.is_alive() and not backfill.is_alive() and errors == []
    assert count(conn, "SELECT count(*) AS n FROM trades") == 1
    assert summaries(conn) == recomputed(conn)


def test_an_upgrade_stops_the_old_policies_on_the_rows_before_it_schedules_compression(conn, monkeypatch):
    """TimescaleDB starts a new job at once. When serving's retention or compression job is
    scheduled, neither an older version's retention policies on the rows nor its columnstore
    policies, which take none of serving.LOCK, may still be there to run beside it."""
    for table in ("quotes", "trades"):
        conn.execute("SELECT add_retention_policy(%s, INTERVAL '30 days')", [table])
        conn.execute("CALL add_columnstore_policy(%s, after => INTERVAL '1 day')", [table])
    policies = (
        "SELECT count(*) AS n FROM timescaledb_information.jobs"
        " WHERE proc_name IN ('policy_retention', 'policy_compression') AND hypertable_name IN ('quotes', 'trades')"
    )
    assert count(conn, policies) == 4
    seen = []
    retention, compression = serving.apply_retention, serving.schedule_compression

    def spy(scheduled):
        def schedule(c, *args):
            seen.append(count(c, policies))
            scheduled(c, *args)

        return schedule

    monkeypatch.setattr(serving, "apply_retention", spy(retention))
    monkeypatch.setattr(serving, "schedule_compression", spy(compression))
    migrate.migrate(conn, 30)
    assert seen == [0, 0]
    assert count(conn, policies) == 0


def test_a_rebuild_and_retention_of_its_day_cannot_deadlock(conn, store):
    """A rebuild takes retention's lock (shared) before its day's, as a file does. A rebuild
    queued for its day while retention drops that day's chunk: both finish."""
    store(conn, BY_ID["lse-post"], POST_FILE, POST_UK)
    quiet(conn)
    day = date(2026, 1, 5)
    errors: list[psycopg.Error] = []
    run = in_thread(errors)
    with connect() as rebuilder, connect() as retention, connect() as blocker:
        # Hold the day, so the rebuild queues for it and retention reaches it with the chunk dropped.
        blocker.execute("BEGIN")
        blocker.execute("SELECT pg_advisory_xact_lock(%s, %s)", [serving.LOCK, (day - serving.EPOCH).days])
        rebuild = run(serving.rebuild, rebuilder, day)
        wait_for_lock(conn, rebuilder.info.backend_pid, "the rebuild")
        dropping = run(lambda c: c.execute("CALL serving.drop_old_days(0, '{\"days\": 30}')"), retention)
        wait_for_lock(conn, retention.info.backend_pid, "the retention job")
        blocker.execute("COMMIT")
        rebuild.join(30)
        dropping.join(30)
        assert not rebuild.is_alive() and not dropping.is_alive() and errors == []
    assert count(conn, "SELECT count(*) AS n FROM trades") == 0
    assert summaries(conn) == recomputed(conn)


def test_an_upgrade_stops_the_old_retention_of_rows_before_it_builds_summaries(conn, monkeypatch):
    """A database from before the summaries drops rows with TimescaleDB's own retention policies.
    They are gone before the upgrade builds the summaries, or one could drop rows already summed."""
    for table in ("quotes", "trades"):
        conn.execute("SELECT add_retention_policy(%s, INTERVAL '30 days')", [table])
    conn.execute("UPDATE schema_version SET version = %s", [migrate.SERVING_SINCE - 1])
    policies = (
        "SELECT count(*) AS n FROM timescaledb_information.jobs"
        " WHERE proc_name = 'policy_retention' AND hypertable_name IN ('quotes', 'trades')"
    )
    seen = []
    build = serving.rebuild_all

    def spy(c):
        seen.append(count(c, policies))
        build(c)

    monkeypatch.setattr(serving, "rebuild_all", spy)
    migrate.migrate(conn, 30)
    assert seen == [0]
    assert _retention(conn) == dict.fromkeys(migrate.RETAINED, "30 days")


def test_retention_keeps_the_summaries_of_rows_a_longer_chunk_still_holds(conn, store):
    """Chunks made under a longer interval stay after the interval is set back to a day; one that
    straddles the cut-off keeps its rows, and so their summaries."""
    post = BY_ID["lse-post"]
    conn.execute("SELECT set_chunk_time_interval('trades', INTERVAL '7 days')")
    today = datetime.now(UTC).date()
    for back in range(60, 68):  # a day that is not the last of its chunk
        held = today - timedelta(days=back)
        text = trades_file(f"ZZ0000000001;10;5;GBP;XLON;{held}T10:00:10Z")
        store(conn, post, f"XLON-post-{held}T10_00.csv", text)
        at = datetime(held.year, held.month, held.day, 10, tzinfo=UTC)
        end = conn.execute(
            "SELECT range_end FROM timescaledb_information.chunks WHERE hypertable_name = 'trades'"
            " AND range_start <= %s AND range_end > %s",
            [at, at],
        ).fetchone()["range_end"]
        if utc_date(end) > held + timedelta(days=1):
            break
    else:
        pytest.fail("every day tried was the last of its chunk")
    conn.execute("SELECT set_chunk_time_interval('trades', INTERVAL '1 day')")
    migrate.apply_retention(conn, (today - held).days - 1)  # the cut-off: the day after `held`
    retention_jobs(conn)
    cut = at.replace(hour=0) + timedelta(days=1)
    assert count(conn, "SELECT count(*) AS n FROM trades WHERE published < %s", cut) >= 1
    assert summaries(conn) == recomputed(conn)


def quotes_text(*lines: tuple[str, str, float]) -> str:
    """A pre-trade file of (time, ISIN, bid) lines, in the layout of PRE."""
    header = PRE.splitlines()[0]
    return (
        header
        + "\n"
        + "".join(f"{t};1;5;0;{bid};0;100;0;{bid + 1};0;100;3;{isin}\n" for t, isin, bid in lines)
    )


def test_files_of_one_feed_with_overlapping_minutes_load_at_the_same_time(conn, store):
    """Pairs of files of one feed whose rows fall in the same minutes, for the same instruments,
    with ties in time, are released together (each pair of quotes and of trades on its own
    connection): none fails or waits on the other for good, and the summaries equal a
    recomputation, the last quote and the close coming from the later file of a tie."""
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    day = date(2026, 1, 5)
    for round in range(10):
        m = 2 * round
        a, b = f"11:{m:02d}", f"11:{m + 1:02d}"
        loads = [
            (pre, f"XLON-pre-2026-01-05T11_{m:02d}.csv",
             quotes_text((f"2026-01-05T{a}:10Z", "ZZ0000000001", 10), (f"2026-01-05T{b}:20Z", "ZZ0000000001", 11),
                         (f"2026-01-05T{b}:30Z", "ZZ0000000002", 20))),
            (pre, f"XLON-pre-2026-01-05T11_{m + 1:02d}.csv",
             quotes_text((f"2026-01-05T{a}:50Z", "ZZ0000000001", 12), (f"2026-01-05T{b}:30Z", "ZZ0000000002", 21),
                         (f"2026-01-05T{b}:40Z", "ZZ0000000001", 13))),
            (post, f"XLON-post-2026-01-05T11_{m:02d}.csv",
             trades_file(f"ZZ0000000001;10;5;GBP;XLON;2026-01-05T{a}:10Z",
                         f"ZZ0000000001;11;5;GBP;XLON;2026-01-05T{b}:30Z")),
            (post, f"XLON-post-2026-01-05T11_{m + 1:02d}.csv",
             trades_file(f"ZZ0000000001;12;5;GBP;XLON;2026-01-05T{a}:50Z",
                         f"ZZ0000000001;13;5;GBP;XLON;2026-01-05T{b}:30Z")),
        ]  # fmt: skip
        errors: list[psycopg.Error] = []
        run = in_thread(errors)
        connections = [connect() for _ in loads]
        try:
            with connect() as blocker:
                # Hold the day, as a rebuild would, so that every load queues and all start at once.
                blocker.execute("BEGIN")
                blocker.execute(
                    "SELECT pg_advisory_xact_lock(%s, %s)", [serving.LOCK, (day - serving.EPOCH).days]
                )
                threads = [run(store, c, *load) for c, load in zip(connections, loads, strict=True)]
                for c in connections:
                    wait_for_lock(conn, c.info.backend_pid, "a load")
                blocker.execute("COMMIT")
            for t in threads:
                t.join(30)
            assert not any(t.is_alive() for t in threads), "a load did not finish"
            assert errors == []
        finally:
            for c in connections:
                c.close()
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 10 * 6
    assert count(conn, "SELECT count(*) AS n FROM trades") == 10 * 4
    built = summaries(conn)
    assert built == recomputed(conn)
    [last] = [r for r in built["quotes_day"] if r["isin"] == "ZZ0000000002"]
    assert (last["last_file"], last["bid"]) == ("XLON-pre-2026-01-05T11_19.csv", 21)
    [traded] = built["trades_day"]
    assert (traded["close_file"], traded["close"]) == ("XLON-post-2026-01-05T11_19.csv", 13)


def test_an_upgrade_describes_a_file_an_older_collector_was_taking_in_as_it_started(conn, store):
    """A load of an earlier release still in progress when markets-migrate starts: the upgrade
    waits for it, then describes its rows with the rest."""
    pre = BY_ID["lse-pre"]
    store(conn, pre, PRE_FILE, PRE)
    before_file_days(conn)
    late = "XLON-pre-2026-01-05T10_05.csv"
    errors: list[psycopg.Error] = []
    run = in_thread(errors)
    with connect() as migrator, connect() as old:
        old.execute("BEGIN")
        legacy_store(old, pre, late, PRE.replace("10:00:", "10:05:"))
        upgrade = run(migrate.migrate, migrator, None)
        wait_for_lock(conn, migrator.info.backend_pid, "the upgrade")
        old.execute("COMMIT")
        upgrade.join(60)
        assert not upgrade.is_alive() and errors == []
    days = conn.execute("SELECT name, day, rows FROM file_days ORDER BY name").fetchall()
    assert [(d["name"], d["day"], d["rows"]) for d in days] == [
        (PRE_FILE, date(2026, 1, 5), 3),
        (late, date(2026, 1, 5), 3),
    ]
    assert listed(conn) == {"lse-pre": [(date(2026, 1, 5), 2, 6)]}


def test_loads_go_on_while_an_upgrade_describes_the_rows_held(conn, store, caplog):
    """The upgrade describes the rows held day by day without holding loads back: a current
    collector's file of a day being described loads at once, an earlier release's is refused,
    and when the upgrade ends every file is described, each once. It logs its progress."""
    caplog.set_level("INFO", logger="markets_core.migrate")
    pre = BY_ID["lse-pre"]
    store(conn, pre, PRE_FILE, PRE)
    store(conn, pre, "XLON-pre-2026-01-06T10_00.csv", pre_on("2026-01-06"))
    entries = undescribed(conn)
    assert [e["day"] for e in entries] == [date(2026, 1, 5), date(2026, 1, 6)]
    errors: list[psycopg.Error] = []
    run = in_thread(errors)
    with connect() as describer, connect() as blocker:
        # The second day's entry, not yet committed: the upgrade describes the first day and waits.
        blocker.execute("BEGIN")
        held = entries[1]
        blocker.execute(
            "INSERT INTO file_days (feed, name, day, rows, first_at, last_at, chunk)"
            " VALUES (%(feed)s, %(name)s, %(day)s, %(rows)s, %(first_at)s, %(last_at)s, %(chunk)s)",
            held,
        )
        upgrade = run(migrate.describe_held_days, describer)
        wait_for_lock(conn, describer.info.backend_pid, "the upgrade")

        current = "XLON-pre-2026-01-06T10_05.csv"
        with connect() as other:
            other.execute("SET lock_timeout = '5s'")
            store(other, pre, current, pre_on("2026-01-06").replace("10:00:", "10:05:"))
            with pytest.raises(psycopg.errors.ObjectNotInPrerequisiteState):
                legacy_store(other, pre, "XLON-pre-2026-01-06T10_06.csv", pre_on("2026-01-06"))
        assert upgrade.is_alive()
        blocker.execute("ROLLBACK")
        upgrade.join(30)
        assert not upgrade.is_alive() and errors == []

    after = conn.execute("SELECT * FROM file_days ORDER BY feed, name, day").fetchall()
    assert [e for e in after if e["name"] != current] == entries
    assert [(e["day"], e["rows"]) for e in after if e["name"] == current] == [(date(2026, 1, 6), 3)]
    assert count(conn, "SELECT count(*) AS n FROM files WHERE days_recorded IS NULL") == 0
    assert conn.execute(
        "SELECT attnotnull FROM pg_attribute WHERE attrelid = 'files'::regclass AND attname = 'days_recorded'"
    ).fetchone()["attnotnull"]
    progress = [r.getMessage() for r in caplog.records if r.name == "markets_core.migrate"]
    assert any("day 1 of 2" in m for m in progress) and any("day 2 of 2" in m for m in progress), progress
    assert listed(conn) == {"lse-pre": [(date(2026, 1, 6), 2, 6), (date(2026, 1, 5), 1, 3)]}


def test_a_large_database_is_summarised_and_described_in_bounded_time_and_reads_a_day_fast(conn, store):
    """Fourteen days of a quote feed and a trade feed, a file per minute, as an earlier release
    left them: no summaries, nothing described. The upgrade's two backfills run within bounds, a
    file still loads quickly into the large database, and a whole day's reads stay fast. The
    bounds are generous, for a shared CI runner; the times measured are reported as a warning."""
    quiet(conn)
    days, quotes_per_minute, trades_per_minute = 14, 20, 10
    first = datetime(2026, 1, 1)
    minutes = (
        "generate_series(%(first)s::timestamp, %(first)s::timestamp + make_interval(days => %(days)s)"
        " - INTERVAL '1 minute', INTERVAL '1 minute') m"
    )
    name = "format('XLON-%%s-%%s.csv', %(kind)s::text, to_char(m, 'YYYY-MM-DD\"T\"HH24_MI'))"
    began = time.monotonic()
    for feed, kind, n in (("lse-pre", "pre", quotes_per_minute), ("lse-post", "post", trades_per_minute)):
        params = {"first": first, "days": days, "feed": feed, "kind": kind, "n": n}
        conn.execute(
            f"INSERT INTO files (feed, name, day, minute, header, rows, days_recorded)"
            f" SELECT %(feed)s::text, {name}, m::date, m::time, ARRAY['header'], %(n)s::integer, true"
            f" FROM {minutes}",
            params,
        )
    # Every row within its file's minute; 50 instruments, three venues for trades.
    conn.execute(
        f"""INSERT INTO quotes (ts, feed, isin, bid, bid_size, offer, offer_size, file, line, raw)
            SELECT (m + i * INTERVAL '2 seconds') AT TIME ZONE 'UTC', 'lse-pre',
                   'ZZ' || lpad((i * 7 %% 50)::text, 10, '0'), 100 + i, 10, 101 + i, 10, {name}, i, 'raw'
            FROM {minutes}, generate_series(1, %(n)s) i""",
        {"first": first, "days": days, "kind": "pre", "n": quotes_per_minute},
    )
    conn.execute(
        f"""INSERT INTO trades (published, ts, feed, isin, price, qty, notional, currency, venue, file, line, raw)
            SELECT (m + i * INTERVAL '3 seconds') AT TIME ZONE 'UTC', (m AT TIME ZONE 'UTC'), 'lse-post',
                   'ZZ' || lpad((i * 3 %% 50)::text, 10, '0'), 10 + i, 5, 50 + 5 * i, 'GBP',
                   (ARRAY['XLON', 'XOFF', 'AQXE'])[1 + i %% 3], {name}, i, 'raw'
            FROM {minutes}, generate_series(1, %(n)s) i""",
        {"first": first, "days": days, "kind": "post", "n": trades_per_minute},
    )
    filled = time.monotonic() - began
    files = 2 * days * 24 * 60
    quotes, trades = files // 2 * quotes_per_minute, files // 2 * trades_per_minute
    assert count(conn, "SELECT count(*) AS n FROM quotes") == quotes
    assert count(conn, "SELECT count(*) AS n FROM trades") == trades
    undescribed(conn)
    conn.execute("ANALYZE files, quotes, trades")

    began = time.monotonic()
    migrate.describe_held_days(conn)
    described = time.monotonic() - began
    assert count(conn, "SELECT count(*) AS n FROM file_days") == files
    assert count(conn, "SELECT sum(rows) AS n FROM file_days") == quotes + trades

    began = time.monotonic()
    serving.rebuild_all(conn)
    summarised = time.monotonic() - began
    assert count(conn, "SELECT sum(updates) AS n FROM serving.quotes_day") == quotes
    assert count(conn, "SELECT sum(trades) AS n FROM serving.trades_day") == trades
    assert count(conn, "SELECT count(*) AS n FROM serving.feed_minute") == files

    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    began = time.monotonic()
    store(conn, pre, "XOFF-pre-2026-01-08T10_00.csv", pre_on("2026-01-08"))
    loaded = time.monotonic() - began

    day = date(2026, 1, 8)
    whole = queries.window(day, None, None)
    reads = {}
    for feed in (pre, post):
        for what, read in (
            ("day", lambda f: queries.day(conn, f, day, 100)),
            ("summary", lambda f: queries.summary(conn, f, *whole)),
            ("instruments", lambda f: queries.instruments(conn, f, *whole, "", "", True, 100, 0)),
            ("coverage", lambda f: queries.coverage(conn, f, day)),
        ):
            began = time.monotonic()
            read(feed)
            reads[f"{feed.kind} {what}"] = time.monotonic() - began
    measured = (
        f"{quotes:,} quotes and {trades:,} trades in {files:,} files over {days} days (filled in {filled:.1f} s):"
        f" described in {described:.1f} s, summarised in {summarised:.1f} s, a file loaded in {loaded:.2f} s;"
        f" whole-day reads {', '.join(f'{k} {v * 1000:.0f} ms' for k, v in reads.items())}"
    )
    warnings.warn(measured, stacklevel=1)
    assert described < 120 and summarised < 120, measured
    assert loaded < 5, measured
    assert max(reads.values()) < 1, measured
    assert queries.summary(conn, pre, *whole)["rows"] == 24 * 60 * quotes_per_minute + 3


def test_an_upgrade_from_before_summaries_empties_a_day_whose_rows_an_old_policy_dropped(conn, store):
    """During an upgrade from before version 4, a current collector's file adds summaries of the
    day after its own (a trade published past midnight), and an older version's retention policy,
    still running, drops that day's chunk without them. That day has neither files nor a chunk;
    the upgrade's rebuild still empties its summaries."""
    post = BY_ID["lse-post"]
    header, first = POST_UK.splitlines()[:2]
    late = first.replace("2026-01-05T10:01:00", "2026-01-06T00:00:01")
    store(conn, post, "XLON-post-2026-01-05T23_59.csv", f"{header}\n{first}\n{late}\n")
    assert [r["day"] for r in summaries(conn)["trades_day"]] == [date(2026, 1, 5), date(2026, 1, 6)]
    # What the old policy did: drop the chunk, leave the summaries.
    conn.execute("SELECT drop_chunks('trades', newer_than => '2026-01-06T00:00:00Z'::timestamptz)")
    conn.execute("UPDATE schema_version SET version = %s", [migrate.SERVING_SINCE - 1])
    migrate.migrate(conn, None)
    built = summaries(conn)
    assert [r["day"] for r in built["trades_day"]] == [date(2026, 1, 5)]
    assert built == recomputed(conn)
