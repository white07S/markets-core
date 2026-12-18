"""The three layouts the feeds use parse into one shape per kind, and nothing is lost silently."""

import pytest
from fixtures import POST_EU, POST_UK, PRE

from markets_core.feeds import BY_ID
from markets_core.ingest import QUOTE_COLUMNS, TRADE_COLUMNS, parse

PRE_FILE = "XLON-pre-2026-01-05T10_00.csv"
POST_FILE = "XLON-post-2026-01-05T10_01.csv"


def row(columns, values):
    return dict(zip(columns, values, strict=True))


def test_quotes_keep_an_empty_side_empty():
    parsed = parse(PRE, BY_ID["lse-pre"], PRE_FILE)
    assert parsed.header[0] == "distributionTime" and len(parsed.rows) == 3 and not parsed.problems
    first, second, _ = (row(QUOTE_COLUMNS, r) for r in parsed.rows)
    assert (first["isin"], first["bid"], first["bid_size"], first["offer"]) == (
        "ZZ0000000001",
        100.0,
        500,
        100.5,
    )
    assert second["bid"] is None and second["bid_size"] is None  # a 0 price is no order
    assert first["line"] == 1 and first["raw"].endswith(";ZZ0000000001")


def test_uk_trades_flags_and_bonds_in_percent():
    parsed = parse(POST_UK, BY_ID["lse-post"], POST_FILE)
    share, _, bond, *_ = (row(TRADE_COLUMNS, r) for r in parsed.rows)
    assert (share["price"], share["qty"], share["notional"], share["flags"]) == (10, 100, 1000, "RFPT ALGO")
    assert bond["notional"] == 99.5 / 100 * 2000 and bond["flags"] is None
    assert share["published_estimated"] is False


def test_eu_trades_are_placed_by_publication_time():
    parsed = parse(POST_EU, BY_ID["trq-eu-post"], "TQEX-post-2026-01-05T10_02.csv")
    trade = row(TRADE_COLUMNS, parsed.rows[0])
    assert trade["published"].startswith("2026-01-05T10:02") and trade["ts"].startswith("2025-07-01")
    assert (trade["currency"], trade["venue"], trade["tid"]) == ("EUR", "TQEM", "T-1001")


def test_a_short_line_is_padded_and_a_line_without_isin_counted():
    text = (
        "distributionTime;instrumentIdentificationCode;bidLimitPrice\n2026-01-05T10:00:00Z;ZZ0000000001\n;;\n"
    )
    parsed = parse(text, BY_ID["lse-pre"], PRE_FILE)
    assert len(parsed.rows) == 1 and row(QUOTE_COLUMNS, parsed.rows[0])["bid"] is None
    assert parsed.problems == {"no ISIN: line skipped": 1}


def test_a_value_that_is_not_a_number_is_counted_not_hidden():
    text = (
        "distributionTime;instrumentIdentificationCode;bidLimitPrice;bidLimitSize;offerLimitPrice\n"
        "2026-01-05T10:00:00Z;ZZ0000000001;1O.5;100;nan\n"
        "2026-01-05T10:00:01Z;ZZ0000000001;10.5;;11\n"
    )
    parsed = parse(text, BY_ID["lse-pre"], PRE_FILE)
    first = row(QUOTE_COLUMNS, parsed.rows[0])
    assert first["bid"] is None and first["offer"] is None
    assert parsed.problems == {
        "bid: not a number": 1,
        "offer: not a number": 1,
    }  # an empty size is no problem


def test_a_missing_publication_time_is_flagged_and_placed_at_the_files_minute():
    text = (
        "tradingDateAndTime;instrumentIdentificationCode;mifidPrice;mifidQuantity;publicationDateAndTime\n"
        "2025-07-01T09:00:00Z;ZZ0000000001;10;5;\n"
    )
    parsed = parse(text, BY_ID["lse-post"], POST_FILE)
    trade = row(TRADE_COLUMNS, parsed.rows[0])
    assert trade["published"] == "2026-01-05T10:01:00Z" and trade["published_estimated"] is True
    assert trade["ts"] == "2025-07-01T09:00:00Z"
    assert parsed.problems == {"no publication time: file minute used": 1}


@pytest.mark.parametrize("text", ["", "\n", " \n"])
def test_an_empty_file_is_refused(text):
    with pytest.raises(ValueError, match="empty"):
        parse(text, BY_ID["lse-pre"], PRE_FILE)


def test_a_file_without_an_isin_column_is_refused():
    with pytest.raises(ValueError, match="no ISIN"):
        parse("distributionTime;price\n2026-01-05T10:00:00Z;1\n", BY_ID["lse-pre"], PRE_FILE)


def test_a_malformed_size_is_counted_even_on_a_side_with_no_order():
    text = (
        "distributionTime;instrumentIdentificationCode;bidLimitPrice;bidLimitSize;offerLimitPrice;offerLimitSize\n"
        "2026-01-05T10:00:00Z;ZZ0000000001;0;12x;10.5;100\n"
        "2026-01-05T10:00:01Z;ZZ0000000001;10.0;100;;n/a\n"
    )
    parsed = parse(text, BY_ID["lse-pre"], PRE_FILE)
    first, second = (row(QUOTE_COLUMNS, r) for r in parsed.rows)
    assert first["bid_size"] is None and second["offer_size"] is None  # no order, no size
    assert parsed.problems == {"bid_size: not a number": 1, "offer_size: not a number": 1}
