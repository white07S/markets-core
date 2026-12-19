"""The reference-data schema (sql/reference_data.sql, schema `ref`) next to the main schema: applied
twice after `markets-migrate`, then the worked rows, the warrant extension (with what it must not
change) and the SQL test file, whose assertions raise; then what one connection cannot test: two
writers at once, and the isolation level. Needs
MARKETS_TEST_DATABASE_URL like test_database.py; unset, it is skipped. The SQL files also run on
their own in CI's `sql` job.
"""

import json
import os
import re
import shutil
import subprocess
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


# A model's decision made now, superseding another, with one source record as evidence.
DECIDE_BY_MODEL = """
    WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, model_id, program_version, input_sha256,
                                           raw_output, outcome, supersedes)
               VALUES ('identifier', '{}', 'model', 'test-model', 'v1', repeat('0', 64), '{}', 'linked', %(supersedes)s)
               RETURNING resolution_id, decided_at),
         e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1041 FROM r)
    SELECT resolution_id, decided_at FROM r
"""


def test_a_link_checked_early_waits_for_a_concurrent_assignment_and_names_it(loaded):
    """Instrument 9730 holds an ISIN by a rule's decision (r1). A, holding its transaction open,
    re-decides the assignment by a model. B links an off-venue series of the ISIN with r1 as basis
    and forces its link check to run at once. The check takes the ISIN's lock, waits for A, then
    reads A's assignment, which the link relies on from then: its basis must name it (RD008), or
    a link derived from a model would be published as a rule's."""
    with connect() as setup:
        isin = setup.execute(
            "SELECT 'QZ000000973' || d FROM generate_series(0, 9) d WHERE ref.isin_is_valid('QZ000000973' || d)"
        ).fetchone()[0]
        r1, _ = decide(setup, 1041, [])
        setup.execute("INSERT INTO ref.instrument (instrument_id, class) VALUES (9730, 'share_class')")
        setup.execute(
            "INSERT INTO ref.identifier (scheme, value, instrument_id, valid, resolution_id)"
            " VALUES ('isin', %s, 9730, '[2021-01-01,)', %s)",
            [isin, r1],
        )
        sid = setup.execute(
            "INSERT INTO ref.series (feed, isin, mic, currency, notation)"
            " VALUES ('concurrent-model', %s, 'XOFF', 'EUR', 'MONE') RETURNING series_id",
            [isin],
        ).fetchone()[0]
        setup.commit()
    a = connect()
    b = connect()
    outcome: dict = {}

    def link_it() -> None:
        try:
            rid, _ = decide(b, 1083, [r1])
            b.execute(
                "INSERT INTO ref.series_link (series_id, instrument_id, valid, resolution_id)"
                " VALUES (%s, 9730, '[2021-01-01,)', %s)",
                [sid, rid],
            )
            b.execute("SET CONSTRAINTS ref.g90_check_series_link IMMEDIATE")
            b.commit()
            outcome["committed"] = True
        except psycopg.Error as e:
            outcome["sqlstate"] = e.sqlstate
            b.rollback()

    try:
        a.execute("SET CONSTRAINTS ALL IMMEDIATE")  # A's checks, and its locks, at each statement
        m, t = a.execute(DECIDE_BY_MODEL, {"supersedes": r1}).fetchone()
        a.execute(
            "UPDATE ref.identifier SET known = tstzrange(lower(known), %s) WHERE instrument_id = 9730", [t]
        )
        a.execute(
            "INSERT INTO ref.identifier (scheme, value, instrument_id, valid, resolution_id)"
            " VALUES ('isin', %s, 9730, '[2021-01-01,)', %s)",
            [isin, m],
        )
        writer = threading.Thread(target=link_it)
        writer.start()
        time.sleep(2)
        assert writer.is_alive(), f"B did not wait for A: {outcome}"
        a.commit()
        writer.join(timeout=30)
        assert not writer.is_alive()
        assert outcome == {"sqlstate": "RD008"}, outcome
    finally:
        a.close()
        b.close()


def link_two_lines(conn: psycopg.Connection, feed: str, order: list[int]) -> None:
    """Links a new series of `feed` to listing 401 (201's EUR line on ZXAB) and another to 405
    (204's GBX line on ZXBB), in the given order, each with its own decision."""
    lines = {
        401: ("QZ4417020139", "ZXAB", "EUR", 201, "[2012-06-18,)", 1081, [31, 51]),
        405: ("QZ8301145068", "ZXBB", "GBX", 204, "[2025-06-02,)", 1084, [35, 56]),
    }
    for listing in order:
        isin, mic, currency, instrument, valid, evidence, basis = lines[listing]
        sid = conn.execute(
            "INSERT INTO ref.series (feed, isin, mic, currency, notation)"
            " VALUES (%s, %s, %s, %s, 'MONE') RETURNING series_id",
            [feed, isin, mic, currency],
        ).fetchone()[0]
        rid, _ = decide(conn, evidence, basis)
        conn.execute(
            "INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)"
            " VALUES (%s, %s, %s, %s, %s)",
            [sid, instrument, listing, valid, rid],
        )


def test_writers_checked_at_commit_take_their_locks_in_one_order(loaded):
    """A links a series to listing 401, then one to 405; B does the same in the opposite order;
    both are checked at commit. H, a correction of 401 held open, makes A wait while it holds
    what it locked before 401. Checks that locked as they met each row would leave A holding
    401's ISIN and waiting for 405's, and B holding 405's and waiting for 401's: a deadlock, and
    one of them refused. The commit check locks everything it will read in one order, so B
    waits for A, and both commit."""
    h, a, b = connect(), connect(), connect()
    outcomes: dict = {}

    def commit(name: str, conn: psycopg.Connection) -> None:
        try:
            conn.commit()  # the deferred checks run here
            outcomes[name] = "committed"
        except psycopg.Error as e:
            outcomes[name] = e.sqlstate
            conn.rollback()

    try:
        h.execute("SET CONSTRAINTS ALL IMMEDIATE")  # H's checks, and its locks, at each statement
        d, t = decide(h, 1061, [], supersedes=51)
        h.execute(  # one statement, so the check at its end sees the period closed and re-decided
            "WITH c AS (UPDATE ref.listing_period SET known = tstzrange(lower(known), %s)"
            "           WHERE listing_id = 401 AND upper_inf(known))"
            " INSERT INTO ref.listing_period (listing_id, valid, resolution_id) VALUES (401, '[2012-06-18,)', %s)",
            [t, d],
        )
        link_two_lines(a, "lock-order-a", [401, 405])
        link_two_lines(b, "lock-order-b", [405, 401])
        writers = [
            threading.Thread(target=commit, args=("a", a)),
            threading.Thread(target=commit, args=("b", b)),
        ]
        for w in writers:
            w.start()
            time.sleep(1)
            assert w.is_alive(), f"a writer did not wait: {outcomes}"
        h.rollback()
        for w in writers:
            w.join(timeout=30)
            assert not w.is_alive()
        assert outcomes == {"a": "committed", "b": "committed"}, outcomes
    finally:
        h.close()
        a.close()
        b.close()


def test_a_link_written_before_its_instrument_still_locks_the_convention_it_needs(loaded):
    """A links an off-venue PERC series to instrument 9750 before writing the instrument, forces
    another check to run early, then writes the instrument (a share class, so the link needs the
    feed's notation convention) and its ISIN. B withdraws that convention and holds its
    transaction open. A's commit must take the convention's lock, wait for B, and then refuse the
    link: had the early run counted the link's locks as taken while its instrument was missing,
    A would commit at once against the convention B is withdrawing."""
    with connect() as setup:
        isin = setup.execute(
            "SELECT 'QZ000000975' || d FROM generate_series(0, 9) d WHERE ref.isin_is_valid('QZ000000975' || d)"
        ).fetchone()[0]
        conv, _ = decide(setup, 1068, [])
        setup.execute(
            "INSERT INTO ref.feed_convention (feed, field, reported, means, resolution_id)"
            " VALUES ('late-instrument', 'notation', 'PERC', 'share_class', %s)",
            [conv],
        )
        setup.commit()
    a = connect()
    b = connect()
    outcome: dict = {}

    def commit_a() -> None:
        try:
            a.commit()  # the deferred checks run here
            outcome["committed"] = True
        except psycopg.Error as e:
            outcome["sqlstate"] = e.sqlstate
            a.rollback()

    try:
        sid = a.execute(
            "INSERT INTO ref.series (feed, isin, mic, currency, notation)"
            " VALUES ('late-instrument', %s, 'XOFF', 'EUR', 'PERC') RETURNING series_id",
            [isin],
        ).fetchone()[0]
        d, _ = decide(a, 1083, [conv])
        a.execute(
            "INSERT INTO ref.series_link (series_id, instrument_id, resolution_id) VALUES (%s, 9750, %s)",
            [sid, d],
        )
        a.execute("SET CONSTRAINTS ref.g90_fact_time IMMEDIATE")
        a.execute("SET CONSTRAINTS ALL DEFERRED")
        a.execute("INSERT INTO ref.instrument (instrument_id, class) VALUES (9750, 'share_class')")
        a.execute(
            "INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id) VALUES ('isin', %s, 9750, %s)",
            [isin, d],
        )
        b.execute("SET CONSTRAINTS ALL IMMEDIATE")  # B's checks, and its locks, at each statement
        _, t = decide(b, 1068, [], supersedes=conv)
        b.execute(
            "UPDATE ref.feed_convention SET known = tstzrange(lower(known), %s) WHERE resolution_id = %s",
            [t, conv],
        )
        writer = threading.Thread(target=commit_a)
        writer.start()
        time.sleep(2)
        assert writer.is_alive(), f"A did not wait for B: {outcome}"
        b.commit()
        writer.join(timeout=30)
        assert not writer.is_alive()
        assert outcome == {"sqlstate": "RD005"}, outcome
    finally:
        a.close()
        b.close()


def test_a_lock_found_late_is_taken_without_waiting(loaded):
    """Two instruments hold ISINs whose lock ids sort low (lo) and high (hi). C holds hi's lock and
    writes an off-venue series of lo, uncommitted. A links a series of hi and, by its id, C's
    series of lo, and commits: its first lock phase cannot see C's series, so it locks hi and
    waits for C. B links visible series of both ISINs and commits: it locks lo, then waits for
    hi. When C commits, A takes hi and only then learns it needs lo, which B holds. Waiting for
    it would deadlock with B; A is refused at once as a serialization failure instead, and B
    commits."""
    with connect() as setup:
        isins = [
            r[0]
            for r in setup.execute(
                "SELECT v FROM (SELECT 'QZ00000097' || n || d AS v FROM generate_series(6, 7) n,"
                " generate_series(0, 9) d) x WHERE ref.isin_is_valid(v)"
                " ORDER BY hashtextextended('ref.isin:' || v, 0) LIMIT 2"
            )
        ]
        lo, hi = isins
        r, _ = decide(setup, 1041, [])
        series = {}
        for inst, isin in ((9760, lo), (9761, hi)):
            setup.execute(
                "INSERT INTO ref.instrument (instrument_id, class) VALUES (%s, 'share_class')", [inst]
            )
            setup.execute(
                "INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id) VALUES ('isin', %s, %s, %s)",
                [isin, inst, r],
            )
            for feed in ("late-lock-a", "late-lock-b"):
                if (feed, isin) == ("late-lock-a", lo):
                    continue  # C writes this one
                series[feed, isin] = setup.execute(
                    "INSERT INTO ref.series (feed, isin, mic, currency, notation)"
                    " VALUES (%s, %s, 'XOFF', 'EUR', 'MONE') RETURNING series_id",
                    [feed, isin],
                ).fetchone()[0]
        setup.commit()
    a, b, c = connect(), connect(), connect()
    outcomes: dict = {}

    def commit(name: str, conn: psycopg.Connection) -> None:
        try:
            conn.commit()  # the deferred checks run here
            outcomes[name] = "committed"
        except psycopg.Error as e:
            outcomes[name] = e.sqlstate
            conn.rollback()

    def link(conn: psycopg.Connection, sid: int, inst: int) -> None:
        d, _ = decide(conn, 1083, [r])
        conn.execute(
            "INSERT INTO ref.series_link (series_id, instrument_id, resolution_id) VALUES (%s, %s, %s)",
            [sid, inst, d],
        )

    try:
        c.execute("SELECT ref.lock_for_check('ref.isin:' || %s)", [hi])
        late = c.execute(
            "INSERT INTO ref.series (feed, isin, mic, currency, notation)"
            " VALUES ('late-lock-a', %s, 'XOFF', 'EUR', 'MONE') RETURNING series_id",
            [lo],
        ).fetchone()[0]
        link(a, series["late-lock-a", hi], 9761)
        link(a, late, 9760)
        link(b, series["late-lock-b", lo], 9760)
        link(b, series["late-lock-b", hi], 9761)
        writers = [
            threading.Thread(target=commit, args=("a", a)),
            threading.Thread(target=commit, args=("b", b)),
        ]
        for w in writers:
            w.start()
            time.sleep(1)
            assert w.is_alive(), f"a writer did not wait: {outcomes}"
        c.commit()
        for w in writers:
            w.join(timeout=30)
            assert not w.is_alive()
        assert outcomes == {"a": "40001", "b": "committed"}, outcomes
    finally:
        a.close()
        b.close()
        c.close()


def test_every_function_of_the_reference_schema_is_defined_once():
    """A second definition later in the file silently replaces the first when it is applied."""
    names = re.findall(
        r"CREATE OR REPLACE FUNCTION (ref\.\w+)\(",
        (migrate.SQL / "reference_data.sql").read_text(encoding="utf-8"),
    )
    twice = sorted({n for n in names if names.count(n) > 1})
    assert not twice, f"defined more than once: {twice}"


def test_rows_come_in_any_order_after_their_decision(loaded):
    """Outside a backfill, in one transaction checked at commit: a fact before its anchor, a
    corrected row before the closing of the row it replaces, the evidence after the facts. A fact
    before its decision cannot state its `known`, which the database sets when it records the
    decision, so it is refused: the decision comes first."""
    with connect() as conn:
        d, _ = conn.execute(
            "INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome)"
            " VALUES ('entity', '{}', 'rule', 'test-rule', '1', 'linked') RETURNING resolution_id, decided_at"
        ).fetchone()
        conn.execute(
            "INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9740, 'Order Test plc', %s)",
            [d],
        )
        conn.execute("INSERT INTO ref.legal_entity (entity_id) VALUES (9740)")
        conn.execute(
            "INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (%s, 1011)", [d]
        )
        conn.commit()
        fix, t2 = conn.execute(
            "WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, supersedes)"
            "           VALUES ('entity', '{}', 'rule', 'test-rule', '1', 'linked', %s) RETURNING resolution_id, decided_at)"
            " SELECT resolution_id, decided_at FROM r",
            [d],
        ).fetchone()
        conn.execute(
            "INSERT INTO ref.entity_detail (entity_id, legal_name, entity_status, resolution_id) VALUES (9740, 'Order Test plc', 'inactive', %s)",
            [fix],
        )
        conn.execute(
            "UPDATE ref.entity_detail SET known = tstzrange(lower(known), %s) WHERE entity_id = 9740 AND resolution_id = %s",
            [t2, d],
        )
        conn.execute(
            "INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (%s, 1011)", [fix]
        )
        conn.commit()
        assert (
            conn.execute(
                "SELECT entity_status FROM ref.entity_detail WHERE entity_id = 9740 AND upper_inf(known)"
            ).fetchone()[0]
            == "inactive"
        )

        conn.execute("INSERT INTO ref.legal_entity (entity_id) VALUES (9741)")
        conn.execute(
            "INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id) VALUES (9741, 'x', tstzrange(clock_timestamp(), NULL), 9742)"
        )
        conn.execute(
            "WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome)"
            "           VALUES (9742, 'entity', '{}', 'rule', 'test-rule', '1', 'linked') RETURNING resolution_id)"
            " INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1011 FROM r"
        )
        with pytest.raises(psycopg.Error) as refused:
            conn.commit()
        assert refused.value.sqlstate == "RD002"


def test_an_unsafe_writer_role_keeps_no_privileges_when_the_schema_is_applied(loaded):
    """ref_writer belongs to a role allowed to set session_replication_role. Applying the schema with
    psql, which commits each statement and here goes on after an error, refuses the role and leaves
    it no privilege in ref: none is granted before the check."""
    psql = shutil.which("psql")
    assert psql, "psql is needed to apply the schema as a deployment does"
    with connect(autocommit=True) as conn:
        conn.execute("SET client_min_messages = warning")
        conn.execute("CREATE ROLE ref_test_replica NOLOGIN")
        try:
            conn.execute("GRANT SET ON PARAMETER session_replication_role TO ref_test_replica")
            conn.execute("GRANT ref_test_replica TO ref_writer WITH INHERIT FALSE, SET TRUE")
            run = subprocess.run(
                [psql, "-X", "-q", "-d", URL, "-f", str(migrate.SQL / "reference_data.sql")],
                check=False,  # psql goes on after the refusal; what matters is what it left
                capture_output=True,
                text=True,
                timeout=120,
            )
            assert "could switch the guards off" in run.stderr, run.stderr
            granted = conn.execute(
                "SELECT has_schema_privilege('ref_writer', 'ref', 'USAGE')"
                " OR has_table_privilege('ref_writer', 'ref.resolution', 'INSERT')"
                " OR has_table_privilege('ref_writer', 'ref.series_link', 'INSERT')"
            ).fetchone()[0]
            assert granted is False
        finally:
            conn.execute("REVOKE ref_test_replica FROM ref_writer")
            conn.execute("REVOKE SET ON PARAMETER session_replication_role FROM ref_test_replica")
            conn.execute("DROP ROLE ref_test_replica")
            run_file(conn, "reference_data.sql")  # the role is safe again: its privileges come back
        assert conn.execute(
            "SELECT has_table_privilege('ref_writer', 'ref.series_link', 'INSERT')"
        ).fetchone()[0]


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
