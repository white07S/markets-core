"""A DMD minute file into the database: parsed, normalised and copied in one transaction.

The feeds use three headings for the same things: pre-trade (`bidLimitPrice`, ...), UK
post-trade (`mifidPrice`, ...) and EU post-trade ("Price", ...). Each is found by its heading
with case, spaces and punctuation ignored. The original line is kept beside the parsed values.
"""

import csv
import re
from datetime import date, time

import psycopg

from markets_core.feeds import Feed, Kind

PRE = {
    "ts": ["distributiontime"],
    "isin": ["instrumentidentificationcode"],
    "bid": ["bidlimitprice"],
    "bid_size": ["bidlimitsize"],
    "offer": ["offerlimitprice"],
    "offer_size": ["offerlimitsize"],
}
POST = {
    "ts": ["tradingdateandtime"],
    "published": ["publicationdateandtime"],
    "isin": ["instrumentidentificationcode"],
    "price": ["mifidprice", "price"],
    "qty": ["mifidquantity", "quantity"],
    "currency": ["pricecurrency"],
    "venue": ["venueofexecution"],
    "tid": ["transactionidentificationcode"],
    "flags": ["mifidflags", "flags"],
    "notation": ["pricenotation"],
}
QUOTE_COLUMNS = ["ts", "feed", "isin", "bid", "bid_size", "offer", "offer_size", "file", "line", "raw"]
TRADE_COLUMNS = [
    "published", "ts", "feed", "isin", "price", "qty", "notional", "currency",
    "venue", "tid", "flags", "notation", "file", "line", "raw",
]  # fmt: skip
NAME = re.compile(r"^[A-Z]{4}-(pre|post)-(\d{4}-\d{2}-\d{2})T(\d{2})_(\d{2})\.csv$")


def fields(line: str) -> list[str]:
    """One line of a DMD file: fields separated by semicolons."""
    return next(csv.reader([line], delimiter=";"), [])


def _key(heading: str) -> str:
    return re.sub(r"[^a-z]", "", heading.lower())


def positions(header: list[str], kind: Kind) -> dict[str, int | None]:
    by_key = {_key(h): i for i, h in enumerate(header)}
    wanted = PRE if kind == "pre" else POST
    return {name: next((by_key[k] for k in keys if k in by_key), None) for name, keys in wanted.items()}


def _num(value: str) -> float | None:
    try:
        return float(value) if value else None
    except ValueError:
        return None


def _text(value: str) -> str | None:
    return value or None


def parse(text: str, feed: Feed, file: str) -> tuple[list[str], list[tuple]]:
    """The file's header, and its rows in the column order of QUOTE_COLUMNS or TRADE_COLUMNS."""
    lines = text.splitlines()
    if not lines:
        return [], []
    header = fields(lines[0])
    at = positions(header, feed.kind)
    if at["isin"] is None or at["ts"] is None:
        raise ValueError(f"{file}: no ISIN or time column in {header}")
    out = []
    for number, raw in enumerate(lines[1:], start=1):
        if not raw:
            continue
        v = fields(raw)
        if len(v) < len(header):
            v += [""] * (len(header) - len(v))

        def get(name: str, v: list[str] = v) -> str:
            i = at.get(name)
            return v[i] if i is not None else ""

        isin = get("isin")
        if not isin:
            continue
        if feed.kind == "pre":
            bid, offer = _num(get("bid")), _num(get("offer"))
            out.append(
                (
                    get("ts"), feed.id, isin,
                    bid or None, _num(get("bid_size")) if bid else None,
                    offer or None, _num(get("offer_size")) if offer else None,
                    file, number, raw,
                )
            )  # fmt: skip
        else:
            price, qty, notation = _num(get("price")), _num(get("qty")), _text(get("notation"))
            # PERC (bonds): the price is a percentage of nominal and the quantity is the nominal.
            notional = (
                None
                if price is None or qty is None
                else price / 100 * qty
                if notation == "PERC"
                else price * qty
            )
            flags = " ".join(f for f in get("flags").split(",") if f) or None
            out.append(
                (
                    get("published") or get("ts"), _text(get("ts")), feed.id, isin, price, qty, notional,
                    _text(get("currency")), _text(get("venue")), _text(get("tid")), flags, notation,
                    file, number, raw,
                )
            )  # fmt: skip
    return header, out


def store(conn: psycopg.Connection, feed: Feed, file: str, text: str, sha256: str | None = None) -> int:
    """Takes the file in whole, once. Returns the rows taken in, or -1 if it was there already."""
    m = NAME.match(file)
    if not m:
        raise ValueError(f"not a minute file: {file}")
    header, rows = parse(text, feed, file)
    table, columns = ("quotes", QUOTE_COLUMNS) if feed.kind == "pre" else ("trades", TRADE_COLUMNS)
    with conn.transaction():
        claimed = conn.execute(
            "INSERT INTO files (feed, name, day, minute, header, rows, sha256)"
            " VALUES (%s, %s, %s, %s, %s, %s, %s) ON CONFLICT DO NOTHING RETURNING 1",
            [feed.id, file, date.fromisoformat(m[2]), time(int(m[3]), int(m[4])), header, len(rows), sha256],
        ).fetchone()
        if not claimed:
            return -1
        with conn.cursor().copy(f"COPY {table} ({', '.join(columns)}) FROM STDIN") as copy:
            for row in rows:
                copy.write_row(row)
    return len(rows)
