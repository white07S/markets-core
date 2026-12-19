"""The Parquet fixtures the Rust reader of the archive (market-archive) is tested against are files
the publisher writes: each is written again here with `lake.write_parquet` and the column types
of `lake.TABLES`, and must have the same schema and rows as the committed one.

To write them again after a change to the archive's columns:
`MARKETS_WRITE_FIXTURES=1 uv run pytest tests/test_lake_fixtures.py`.
"""

import os
import shutil

import duckdb
import pytest

from markets_core import lake
from markets_core.settings import ROOT

FIXTURES = ROOT / "rust" / "crates" / "market-archive" / "tests" / "fixtures"

# 2026-01-05T10:00Z in nanoseconds, and a second.
T0 = 1_767_607_200_000_000_000
S = 1_000_000_000

# Common columns of one row: chunk_time, batch, series, file version, line, raw line, source
# sequence, scheme, instrument, received, distributed. Values are the store's text forms.
TRADE_1 = {
    "chunk_time": f"to_timestamp({(T0 + 11 * S) // 1000} / 1000000)",
    "batch_id": 1,
    "feed_id": "'example'",
    "series_id": 7,
    "file_version_id": 11,
    "line": 1,
    "raw_line": "'row;1'",
    "source_sequence": "NULL",
    "scheme": "NULL",
    "instrument": "NULL",
    "received_ns": T0 + 3600 * S,
    "distributed_ns": "NULL",
    "published_ns": T0 + 11 * S,
    "executed_ns": T0 + 10 * S,
    "execution_mic": "'ZXAA'",
    "lifecycle": "'new'",
    "transaction_id": "'T1'",
    "flags": "[]::VARCHAR[]",
    "price": "'10.5'",
    "price_unit": "'EUR'",
    "notation": "'monetary'",
    "missing_price": "NULL",
    "quantity": "'100'",
    "notional": "NULL",
    "notional_currency": "NULL",
    "line_digest": "'\\x01\\x02'::BLOB",
}
TRADE_2 = TRADE_1 | {
    "batch_id": 2,
    "file_version_id": 12,
    "line": 2,
    "raw_line": "'row;2'",
    "source_sequence": "'18446744073709551615'",
    "scheme": "'isin'",
    "instrument": "'QZ4417020139'",
    "lifecycle": "'cancel'",
    "flags": "['CANC', 'AMND']",
    "price": "NULL",
    "price_unit": "'EUR'",
    "missing_price": "'not_available'",
    "line_digest": "NULL",
}
QUOTE_1 = {
    "chunk_time": f"to_timestamp({(T0 + 5 * S) // 1000} / 1000000)",
    "batch_id": 3,
    "feed_id": "'example'",
    "series_id": 8,
    "file_version_id": 13,
    "line": 1,
    "raw_line": "'row;1'",
    "source_sequence": "'42'",
    "scheme": "NULL",
    "instrument": "NULL",
    "received_ns": T0 + 3600 * S,
    "distributed_ns": T0 + 5 * S,
    "bid": "'9.9'",
    "bid_unit": "'book'",
    "bid_notation": "NULL",
    "bid_size": "'10'",
    "offer": "NULL",
    "offer_unit": "NULL",
    "offer_notation": "NULL",
    "offer_size": "NULL",
}
ROWS = {
    "trade_reports": [TRADE_1, TRADE_2],
    "quote_events": [QUOTE_1],
    "late_events": [
        {**{c.name: "NULL" for c in lake.TABLES[2].columns}, **TRADE_1, "stream": "'trade'"},
        {**{c.name: "NULL" for c in lake.TABLES[2].columns}, **QUOTE_1, "stream": "'quote'"},
    ],
}


def select(table: lake.Table) -> str:
    """The fixture's rows as one SELECT, each column cast to its type in the archive."""
    rows = []
    for row in ROWS[table.name]:
        values = ", ".join(f"CAST({row[c.name]} AS {c.duckdb_type()}) AS {c.name}" for c in table.columns)
        rows.append(f"SELECT {values}")
    return " UNION ALL ".join(rows)


@pytest.mark.parametrize("table", lake.TABLES, ids=lambda table: table.name)
def test_the_fixture_is_what_the_publisher_writes(table, tmp_path):
    written = tmp_path / f"{table.name}.parquet"
    con = duckdb.connect()
    lake.write_parquet(con, select(table), written)
    committed = FIXTURES / f"{table.name}.parquet"
    if os.environ.get("MARKETS_WRITE_FIXTURES") == "1":
        FIXTURES.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(written, committed)
    describe = "SELECT name, type, repetition_type, converted_type, logical_type FROM parquet_schema(?)"
    assert (
        con.execute(describe, [str(committed)]).fetchall() == con.execute(describe, [str(written)]).fetchall()
    )
    rows = "SELECT * FROM read_parquet(?)"
    assert con.execute(rows, [str(committed)]).fetchall() == con.execute(rows, [str(written)]).fetchall()


def test_quote_bounds_cover_the_quotes_of_a_late_file(tmp_path):
    con = duckdb.connect()
    late, trades = lake.TABLES[2], lake.TABLES[1]
    path = tmp_path / "late.parquet"
    lake.write_parquet(con, select(late), path)
    assert lake.quote_bounds(con, late, path) == (T0 + 5 * S, T0 + 5 * S)
    assert lake.quote_bounds(con, trades, path) is None
