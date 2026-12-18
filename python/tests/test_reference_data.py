"""The reference-data schema (sql/reference_data.sql, schema `ref`) next to the main schema: applied
twice after `markets-migrate`, then the worked rows, the warrant extension (with what it must not
change) and the SQL test file, whose assertions raise; then what one connection cannot test: two
writers at once, and the isolation level. Needs
MARKETS_TEST_DATABASE_URL like test_database.py; unset, it is skipped. The SQL files also run on
their own in CI's `sql` job.
"""

import json
import os
import threading
import time

import psycopg
import pytest

from markets_core import migrate

URL = os.environ.get("MARKETS_TEST_DATABASE_URL", "")
pytestmark = pytest.mark.skipif(not URL, reason="MARKETS_TEST_DATABASE_URL is not set")

# A decision made now (decided_at left to the database: the moment it is recorded) with one source
# record as evidence and the given basis, in one statement.
DECIDE = """
    WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome,
                                           supersedes)
               VALUES ('series', '{}', 'rule', 'test-rule', '1', 'linked', %(supersedes)s)
               RETURNING resolution_id, decided_at),
         e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
               SELECT resolution_id, %(evidence)s FROM r),
         b AS (INSERT INTO ref.resolution_basis (resolution_id, basis_id)
               SELECT resolution_id, x FROM r, unnest(%(basis)s::bigint[]) AS x)
    SELECT resolution_id, decided_at FROM r
"""


def connect(**kwargs) -> psycopg.Connection:
    return psycopg.connect(URL, connect_timeout=10, **kwargs)


def run_file(conn: psycopg.Connection, name: str) -> None:
    # Without parameters psycopg sends the file as one simple query: every statement runs, in order.
    conn.execute((migrate.SQL / name).read_text(encoding="utf-8"))


def decide(conn: psycopg.Connection, evidence: int, basis: list[int], supersedes: int | None = None):
    row = conn.execute(DECIDE, {"evidence": evidence, "basis": basis, "supersedes": supersedes}).fetchone()
    assert row is not None
    return row


def new_link(conn: psycopg.Connection, feed: str) -> None:
    """Links a new series of 201's ISIN on ZXBB in GBX to listing 402, over 402's whole period."""
    sid = conn.execute(
        "INSERT INTO ref.series (feed, isin, mic, currency, notation)"
        " VALUES (%s, 'QZ4417020139', 'ZXBB', 'GBX', 'MONE') RETURNING series_id",
        [feed],
    ).fetchone()[0]
    rid, _ = decide(conn, 1082, [31, 52])
    conn.execute(
        "INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)"
        " VALUES (%s, 201, 402, '[2016-11-07,)', %s)",
        [sid, rid],
    )


# What the existing rows answer, each row as text: the as-of reads on several days, at a fixed
# moment of belief in the past and one after everything was recorded; every identifier; every
# instrument's class; every decision as ref.why explains it.
DAYS = ["2023-06-01", "2024-03-28", "2025-07-02", "2026-01-15", "2026-03-02", "2026-06-01"]
BELIEFS = ["2025-01-01 00:00Z", "2100-01-01 00:00Z"]
READS = {
    "listings": "SELECT x::text FROM ref.listings_as_of(%s, %s) x",
    "series": "SELECT x::text FROM ref.series_as_of(%s, %s) x",
}
TABLES = {
    "identifiers": "SELECT (identifier_id, scheme, scope, value, object_kind,"
    " coalesce(entity_id, instrument_id, listing_id), valid, known, resolution_id)::text FROM ref.identifier",
    "instruments": "SELECT (instrument_id, class)::text FROM ref.instrument",
    "decisions": "SELECT ref.why(resolution_id)::text FROM ref.resolution",
}


def snapshot(conn: psycopg.Connection) -> dict[str, set[str]]:
    out = {name: {r[0] for r in conn.execute(sql)} for name, sql in TABLES.items()}
    for name, sql in READS.items():
        for day in DAYS:
            for belief in BELIEFS:
                out[f"{name} {day} {belief}"] = {r[0] for r in conn.execute(sql, [day, belief])}
    return out


@pytest.fixture(scope="module")
def loaded():
    """The main schema, the reference schema (twice), the worked rows and the warrant extension,
    committed; with what the as-of reads answered before and after the extension."""
    with connect(autocommit=True) as conn:
        conn.execute("SET client_min_messages = warning")
        conn.execute("DROP SCHEMA IF EXISTS ref CASCADE")
        migrate.migrate(conn, None)
        for name in ("reference_data.sql", "reference_data.sql", "reference_data_examples.sql"):
            run_file(conn, name)
        before = snapshot(conn)
        run_file(conn, "reference_data_warrant.sql")
        after = snapshot(conn)
    return before, after


def test_adding_a_family_keeps_every_existing_id_and_answer(loaded):
    """The warrant adds rows of its own (instrument 231, listing 421, entity 129, decisions
    191-196) and changes nothing that was there: every earlier answer is still given."""
    before, after = loaded
    for name, rows in before.items():
        assert rows <= after[name], f"{name}: lost {sorted(rows - after[name])}"
    added = {name: after[name] - before[name] for name in after}
    assert added["instruments"] == {"(231,warrant)"}
    assert len(added["identifiers"]) == 4  # its LEI, ISIN, ticker and line id
    assert {json.loads(w)["resolution_id"] for w in added["decisions"]} == set(range(191, 197))
    new_lines = {
        name: rows for name, rows in added.items() if name.startswith(("listings", "series")) and rows
    }
    # Its line, on the one day it was admitted, as now believed; no series is added.
    assert set(new_lines) == {"listings 2026-06-01 2100-01-01 00:00Z"}
    assert all(row.startswith("(421,231,") for row in new_lines["listings 2026-06-01 2100-01-01 00:00Z"])


def test_the_sql_tests_pass_next_to_the_main_schema(loaded):
    with connect(autocommit=True) as conn:
        run_file(conn, "tests/reference_data_test.sql")
        assert conn.execute("SELECT count(*) FROM ref.series_link").fetchone()[0] > 0


def test_a_listing_correction_waits_for_a_concurrent_link_and_then_refuses_it(loaded):
    """A links a series to listing 402 and holds its transaction open. B ends 402's period (and
    re-decides series 502, its own link) and commits. Without the lock B would validate against a
    state without A's link and both would commit; with it, B's check waits for A, sees A's link
    reach past the new end, and fails."""
    a = connect()
    b = connect()
    outcome: dict = {}

    def correct_listing() -> None:
        try:
            dl, t = decide(b, 1062, [], supersedes=52)
            ds, t2 = decide(b, 1082, [31, 52, dl], supersedes=72)
            b.execute(
                "UPDATE ref.listing_period SET known = tstzrange(lower(known), %s)"
                " WHERE listing_id = 402 AND upper_inf(known)",
                [t],
            )
            b.execute(
                "INSERT INTO ref.listing_period (listing_id, valid, end_reason, resolution_id)"
                " VALUES (402, '[2016-11-07,2025-01-01)', 'delisted', %s)",
                [dl],
            )
            b.execute(
                "UPDATE ref.series_link SET known = tstzrange(lower(known), %s) WHERE series_id = 502 AND upper_inf(known)",
                [t2],
            )
            b.execute(
                "INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)"
                " VALUES (502, 201, 402, '[2016-11-07,2025-01-01)', %s)",
                [ds],
            )
            b.commit()  # the deferred checks run here
            outcome["committed"] = True
        except psycopg.Error as e:
            outcome["sqlstate"] = e.sqlstate
            b.rollback()

    try:
        a.execute("SET CONSTRAINTS ALL IMMEDIATE")  # A's checks, and its locks, at each statement
        new_link(a, "concurrent-a")
        writer = threading.Thread(target=correct_listing)
        writer.start()
        time.sleep(2)
        assert writer.is_alive(), f"B did not wait for A: {outcome}"
        a.commit()
        writer.join(timeout=30)
        assert not writer.is_alive()
        assert outcome == {"sqlstate": "RD006"}, outcome
    finally:
        a.close()
        b.close()


def test_a_venue_correction_waits_for_a_concurrent_ticker_and_then_refuses_it(loaded):
    """Segment ZXBE sits under operating MIC ZXBA, with one line. A gives the line a ticker scoped
    ZXBA and holds its transaction open. B moves the segment to ZXAA from 2025-01-01 and commits.
    Without the lock B would check the lines against a state without A's ticker and both would
    commit, leaving the ticker outside its operating MIC; with it, B's check waits for A, sees
    the ticker, and fails."""
    with connect() as setup:
        d, _ = decide(setup, 1004, [])
        setup.execute("INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES (396, 'ZXBE', 'SGMT')")
        setup.execute(
            "INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id)"
            " VALUES (396, 'SGMT', 303, 'Example Exchange B - Board E', '[2008-05-12,)', %s)",
            [d],
        )
        setup.execute(
            "INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id)"
            " VALUES (4961, 204, 396, 'EUR', %s)",
            [d],
        )
        setup.execute(
            "INSERT INTO ref.listing_period (listing_id, valid, resolution_id) VALUES (4961, '[2024-01-01,)', %s)",
            [d],
        )
        setup.commit()
    a = connect()
    b = connect()
    outcome: dict = {}

    def move_segment() -> None:
        try:
            move, t = decide(b, 1004, [], supersedes=d)
            b.execute(
                "UPDATE ref.venue_detail SET known = tstzrange(lower(known), %s) WHERE venue_id = 396", [t]
            )
            b.execute(
                "INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id) VALUES"
                " (396, 'SGMT', 303, 'Example Exchange B - Board E', '[2008-05-12,2025-01-01)', %(m)s),"
                " (396, 'SGMT', 301, 'Example Exchange A - Board E', '[2025-01-01,)', %(m)s)",
                {"m": move},
            )
            b.commit()  # the deferred checks run here
            outcome["committed"] = True
        except psycopg.Error as e:
            outcome["sqlstate"] = e.sqlstate
            b.rollback()

    try:
        a.execute("SET CONSTRAINTS ALL IMMEDIATE")  # A's checks, and its locks, at each statement
        rid, _ = decide(a, 1004, [])
        a.execute(
            "INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)"
            " VALUES ('ticker', 'ZXBA', 'ZZCQ', 4961, '[2024-01-01,)', %s)",
            [rid],
        )
        writer = threading.Thread(target=move_segment)
        writer.start()
        time.sleep(2)
        assert writer.is_alive(), f"B did not wait for A: {outcome}"
        a.commit()
        writer.join(timeout=30)
        assert not writer.is_alive()
        assert outcome == {"sqlstate": "RD007"}, outcome
    finally:
        a.close()
        b.close()


@pytest.mark.parametrize(
    "level",
    [psycopg.IsolationLevel.REPEATABLE_READ, psycopg.IsolationLevel.SERIALIZABLE],
    ids=["repeatable-read", "serializable"],
)
def test_writes_outside_read_committed_are_refused(loaded, level):
    """A check that waits for a concurrent writer's lock must then read what it committed, which
    only READ COMMITTED's per-statement snapshot does. A SERIALIZABLE writer beside a READ
    COMMITTED one is not protected by serializable conflict detection either, so both are refused."""
    with connect() as conn:
        conn.isolation_level = level
        conn.execute("SET CONSTRAINTS ALL IMMEDIATE")
        with pytest.raises(psycopg.Error) as refused:
            new_link(conn, f"isolation-{level.name.lower()}")
        assert refused.value.sqlstate == "RD009"
        conn.rollback()
