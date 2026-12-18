"""The Python parser's output on the synthetic DMD files the Rust parser is checked against.

Each `<file>.csv` under rust/crates/market-ingest/tests/fixtures/dmd/<feed>/ has a
`<file>.python.json` beside it: what `ingest.parse` makes of it, in a form both languages read
(times as delivered, numbers as exact decimal text). This test fails when the Python parser no
longer gives what is checked in; the Rust test `parity` fails when the Rust parser disagrees
with it. After a deliberate change to the Python parser, rewrite the files with

    uv run python tests/test_ingest_parity.py

and review the difference.
"""

import calendar
import json
import re
import sys
from datetime import datetime
from decimal import Decimal
from pathlib import Path

import pytest

from markets_core.feeds import BY_ID
from markets_core.ingest import QUOTE_COLUMNS, TRADE_COLUMNS, parse

FIXTURES = (
    Path(__file__).resolve().parents[2] / "rust" / "crates" / "market-ingest" / "tests" / "fixtures" / "dmd"
)


def _number(value: float | None) -> str | None:
    # repr is the shortest text that reads back as the same float, so for a field of at most
    # 15 significant digits it is the delivered value.
    return None if value is None else format(Decimal(repr(value)), "f")


def _nanos(text: str | None) -> int | None:
    """Nanoseconds since 1970 of an RFC 3339 time, computed apart from the parsers under test:
    the whole seconds by `datetime` (which refuses a second of 60), the fraction as digits."""
    if text is None:
        return None
    m = re.fullmatch(r"(.{19})(?:\.(\d{1,9}))?(Z|[+-]\d\d:\d\d)", text)
    assert m, f"not an RFC 3339 time: {text!r}"
    whole = datetime.fromisoformat(m[1] + ("+00:00" if m[3] == "Z" else m[3]))
    return calendar.timegm(whole.utctimetuple()) * 10**9 + int((m[2] or "").ljust(9, "0"))


def _quote(row: tuple) -> dict:
    r = dict(zip(QUOTE_COLUMNS, row, strict=True))
    return {
        "line": r["line"],
        "distributed": r["ts"],
        "distributed_ns": _nanos(r["ts"]),
        "instrument": r["isin"],
        **{k: _number(r[k]) for k in ("bid", "bid_size", "offer", "offer_size")},
    }


def _trade(row: tuple) -> dict:
    r = dict(zip(TRADE_COLUMNS, row, strict=True))
    # An estimated publication time is the file's minute, not the row's: compared as absent.
    published = None if r["published_estimated"] else r["published"]
    return {
        "line": r["line"],
        "published": published,
        "published_ns": _nanos(published),
        "executed": r["ts"],
        "executed_ns": _nanos(r["ts"]),
        "instrument": r["isin"],
        "price": _number(r["price"]),
        "quantity": _number(r["qty"]),
        "currency": r["currency"],
        "venue": r["venue"],
        "transaction_id": r["tid"],
        "flags": sorted((r["flags"] or "").split()),
        "notation": r["notation"],
    }


def expected(csv: Path) -> dict:
    feed = BY_ID[csv.parent.name]
    parsed = parse(csv.read_bytes().decode("utf-8-sig"), feed, csv.name)
    shape = _quote if feed.kind == "pre" else _trade
    return {
        "feed": feed.id,
        "file": csv.name,
        "header": parsed.header,
        "rows": [shape(row) for row in parsed.rows],
        "problems": dict(sorted(parsed.problems.items())),
    }


def _text(value: dict) -> str:
    return json.dumps(value, indent=2, ensure_ascii=False) + "\n"


CSVS = sorted(FIXTURES.glob("*/*.csv"))


def test_every_layout_has_a_fixture():
    assert {csv.parent.name for csv in CSVS} >= {"lse-pre", "lse-post", "trq-eu-post", "echo-eu-post"}


@pytest.mark.parametrize("csv", CSVS, ids=lambda p: f"{p.parent.name}/{p.name}")
def test_the_checked_in_output_is_what_the_python_parser_gives(csv: Path):
    checked_in = csv.with_suffix(".python.json").read_text(encoding="utf-8")
    assert checked_in == _text(expected(csv)), f"rewrite with: uv run python {Path(__file__).name}"


if __name__ == "__main__":
    for csv in CSVS:
        csv.with_suffix(".python.json").write_text(_text(expected(csv)), encoding="utf-8")
        print(csv.with_suffix(".python.json"), file=sys.stderr)
