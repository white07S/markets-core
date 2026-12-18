"""The three layouts the feeds use parse into one shape per kind."""

from fixtures import POST_EU, POST_UK, PRE

from markets_core.feeds import BY_ID
from markets_core.ingest import QUOTE_COLUMNS, TRADE_COLUMNS, parse


def row(columns, values):
    return dict(zip(columns, values, strict=True))


def test_quotes_keep_an_empty_side_empty():
    header, rows = parse(PRE, BY_ID["lse-pre"], "XLON-pre-2026-01-05T10_00.csv")
    assert header[0] == "distributionTime" and len(rows) == 3
    first, second, _ = (row(QUOTE_COLUMNS, r) for r in rows)
    assert (first["isin"], first["bid"], first["bid_size"], first["offer"]) == (
        "ZZ0000000001",
        100.0,
        500,
        100.5,
    )
    assert second["bid"] is None and second["bid_size"] is None  # a 0 price is no order
    assert first["line"] == 1 and first["raw"].endswith(";ZZ0000000001")


def test_uk_trades_flags_and_bonds_in_percent():
    _, rows = parse(POST_UK, BY_ID["lse-post"], "XLON-post-2026-01-05T10_01.csv")
    share, _, bond = (row(TRADE_COLUMNS, r) for r in rows)
    assert (share["price"], share["qty"], share["notional"], share["flags"]) == (10, 100, 1000, "RFPT ALGO")
    assert bond["notional"] == 99.5 / 100 * 2000 and bond["flags"] is None


def test_eu_trades_are_placed_by_publication_time():
    _, rows = parse(POST_EU, BY_ID["trq-eu-post"], "TQEX-post-2026-01-05T10_02.csv")
    trade = row(TRADE_COLUMNS, rows[0])
    assert trade["published"].startswith("2026-01-05T10:02") and trade["ts"].startswith("2025-07-01")
    assert (trade["currency"], trade["venue"], trade["tid"]) == ("EUR", "TQEM", "T-1001")


def test_a_short_line_is_padded_and_a_line_without_isin_skipped():
    text = (
        "distributionTime;instrumentIdentificationCode;bidLimitPrice\n2026-01-05T10:00:00Z;ZZ0000000001\n;;\n"
    )
    _, rows = parse(text, BY_ID["lse-pre"], "XLON-pre-2026-01-05T10_00.csv")
    assert len(rows) == 1 and row(QUOTE_COLUMNS, rows[0])["bid"] is None


def test_a_file_without_an_isin_column_is_refused():
    try:
        parse("distributionTime;price\n2026-01-05T10:00:00Z;1\n", BY_ID["lse-pre"], "x.csv")
    except ValueError as e:
        assert "no ISIN" in str(e)
    else:
        raise AssertionError("parsed a file without an ISIN column")
