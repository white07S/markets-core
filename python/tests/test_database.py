"""The schema, the retention setting, loading a file and the explorer's queries, against a real
PostgreSQL with TimescaleDB. MARKETS_TEST_DATABASE_URL names a database these tests may fill and
empty; without it, or when it cannot be reached, they are skipped.
"""

import os
from datetime import date

import psycopg
import pytest
from fixtures import POST_UK, PRE
from psycopg.rows import dict_row

from markets_core import migrate, queries
from markets_core.feeds import BY_ID
from markets_core.ingest import store

URL = os.environ.get("MARKETS_TEST_DATABASE_URL", "")


def _reachable() -> bool:
    if not URL:
        return False
    try:
        psycopg.connect(URL, connect_timeout=3).close()
        return True
    except psycopg.OperationalError:
        return False


pytestmark = pytest.mark.skipif(not _reachable(), reason="no database at MARKETS_TEST_DATABASE_URL")


@pytest.fixture(scope="module")
def conn():
    with psycopg.connect(URL, autocommit=True, row_factory=dict_row) as c:
        c.execute("SET client_min_messages = warning")
        for name in ("quotes_1m", "trades_1m"):
            c.execute(f"DROP MATERIALIZED VIEW IF EXISTS {name} CASCADE")
        c.execute("DROP TABLE IF EXISTS files, quotes, trades, instruments CASCADE")
        schema = migrate.SCHEMA.read_text(encoding="utf-8")
        migrate.apply_schema(c, schema)
        migrate.apply_schema(c, schema)  # a second run changes nothing
        yield c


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


def test_a_file_is_taken_in_once_and_read_back_through_the_aggregates(conn):
    pre, post = BY_ID["lse-pre"], BY_ID["lse-post"]
    assert store(conn, pre, "XLON-pre-2026-01-05T10_00.csv", PRE, "0" * 64) == 3
    assert store(conn, pre, "XLON-pre-2026-01-05T10_00.csv", PRE, "0" * 64) == -1
    assert store(conn, post, "XLON-post-2026-01-05T10_01.csv", POST_UK) == 3
    for view in ("quotes_1m", "trades_1m"):
        conn.execute(f"CALL refresh_continuous_aggregate('{view}', '2026-01-05', '2026-01-06')")
    conn.execute(
        "INSERT INTO instruments (isin, status, name, ticker) VALUES ('ZZ0000000001', 'ok', 'EXAMPLE PLC', 'EXM')"
    )

    days = queries.days(conn)
    assert days["lse-pre"][0]["files"] == 1 and days["lse-pre"][0]["rows"] == 3

    whole = queries.window(date(2026, 1, 5), None, None)
    s = queries.summary(conn, pre, *whole)
    assert (s["rows"], s["instruments"]) == (3, 2) and s["columns"][0] == "distributionTime"

    t = queries.summary(conn, post, *whole)
    assert t["rows"] == 3 and t["by_currency"][0]["currency"] == "GBP"
    assert t["by_currency"][0]["notional"] == pytest.approx(10 * 100 + 12 * 50 + 99.5 / 100 * 2000)

    found = queries.instruments(conn, post, *whole, "exm", "", True, 10, 0)
    assert found["total"] == 1 and found["items"][0]["name"] == "EXAMPLE PLC"
    item = found["items"][0]
    assert item["vwap"] == pytest.approx((10 * 100 + 12 * 50) / 150)
    assert item["change_pct"] == pytest.approx(20)

    bars = queries.candles(conn, post, "ZZ0000000001", *whole, "5m")
    assert [(b["open"], b["high"], b["low"], b["close"]) for b in bars] == [(10, 12, 10, 12)]

    page = queries.rows(conn, pre, *whole, "ZZ0000000001", 10, 0)
    assert page["total"] == 2 and len(page["rows"]) == 2 and page["rows"][0][-1] == "ZZ0000000001"
