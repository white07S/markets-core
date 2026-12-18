"""The schema, the retention setting, loading a file and the explorer's queries, against a real
PostgreSQL with TimescaleDB. MARKETS_TEST_DATABASE_URL names a database these tests may fill and
empty. Unset, they are skipped; set, a database that cannot be reached is a failure, so a wrong
URL in CI cannot pass for a green run.
"""

import os
import threading
from datetime import date

import psycopg
import pytest
from fixtures import POST_UK, PRE
from psycopg.rows import dict_row

from markets_core import migrate, queries
from markets_core.feeds import BY_ID
from markets_core.ingest import store

URL = os.environ.get("MARKETS_TEST_DATABASE_URL", "")
pytestmark = pytest.mark.skipif(not URL, reason="MARKETS_TEST_DATABASE_URL is not set")

PRE_FILE = "XLON-pre-2026-01-05T10_00.csv"
POST_FILE = "XLON-post-2026-01-05T10_01.csv"
WHOLE = queries.window(date(2026, 1, 5), None, None)


def connect() -> psycopg.Connection:
    return psycopg.connect(URL, autocommit=True, row_factory=dict_row, connect_timeout=10)


@pytest.fixture
def conn():
    """A fresh schema for each test."""
    with connect() as c:
        c.execute("SET client_min_messages = warning")
        for name in ("quotes_1m", "trades_1m"):
            c.execute(f"DROP MATERIALIZED VIEW IF EXISTS {name} CASCADE")
        c.execute("DROP TABLE IF EXISTS files, quotes, trades, instruments CASCADE")
        schema = migrate.SCHEMA.read_text(encoding="utf-8")
        migrate.apply_schema(c, schema)
        migrate.apply_schema(c, schema)  # a second run changes nothing
        yield c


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


def test_a_file_is_taken_in_once_and_read_back_through_the_aggregates(conn):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    assert len(store(conn, pre, PRE_FILE, PRE, "0" * 64).rows) == 3
    assert store(conn, pre, PRE_FILE, PRE, "0" * 64) is None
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


def test_an_instrument_in_two_currencies_is_two_rows_never_one_sum(conn):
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


def test_problems_and_estimated_publication_times_are_kept(conn):
    text = (
        "tradingDateAndTime;instrumentIdentificationCode;mifidPrice;mifidQuantity;publicationDateAndTime\n"
        "2025-07-01T09:00:00Z;ZZ0000000001;x;5;\n"
    )
    store(conn, BY_ID["lse-post"], POST_FILE, text)
    f = conn.execute("SELECT problems FROM files").fetchone()
    assert f["problems"] == {"price: not a number": 1, "no publication time: file minute used": 1}
    t = conn.execute("SELECT published, published_estimated FROM trades").fetchone()
    assert t["published_estimated"] and t["published"].isoformat().startswith("2026-01-05T10:01")


def test_a_file_that_fails_to_load_leaves_nothing_and_loads_on_retry(conn):
    pre = BY_ID["lse-pre"]
    broken = PRE.replace("2026-01-05T10:00:30.000000300Z", "not a time")
    with pytest.raises(psycopg.Error):
        store(conn, pre, PRE_FILE, broken)
    with pytest.raises(ValueError, match="empty"):
        store(conn, pre, PRE_FILE, "")
    assert count(conn, "SELECT count(*) AS n FROM files") == 0
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 0
    assert len(store(conn, pre, PRE_FILE, PRE).rows) == 3
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 3


def test_two_collectors_claiming_one_file_load_it_once(conn):
    pre = BY_ID["lse-pre"]
    start = threading.Barrier(2)
    results: list = []

    def load() -> None:
        with connect() as c:
            start.wait()
            results.append(store(c, pre, PRE_FILE, PRE))

    threads = [threading.Thread(target=load) for _ in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(30)
    assert sorted(r is None for r in results) == [False, True]
    assert count(conn, "SELECT count(*) AS n FROM quotes") == 3
    assert count(conn, "SELECT count(*) AS n FROM files") == 1
