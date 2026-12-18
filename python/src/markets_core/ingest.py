"""A DMD minute file into the database: parsed, normalised and copied in one transaction.

The feeds use three headings for the same things: pre-trade (`bidLimitPrice`, ...), UK
post-trade (`mifidPrice`, ...) and EU post-trade ("Price", ...). Each is found by its heading
with case, spaces and punctuation ignored. The original line is kept beside the parsed values.
"""

import csv
import math
import re
from collections import Counter
from dataclasses import dataclass, field
from datetime import date, time

import psycopg
from psycopg.types.json import Jsonb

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
    "published", "published_estimated", "ts", "feed", "isin", "price", "qty", "notional", "currency",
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


def _text(value: str) -> str | None:
    return value or None


@dataclass
class Parsed:
    """A file's header, its rows in the column order of QUOTE_COLUMNS or TRADE_COLUMNS, and what
    could not be read as published, counted per kind of problem."""

    header: list[str]
    rows: list[tuple]
    problems: Counter[str] = field(default_factory=Counter)


def parse(text: str, feed: Feed, file: str) -> Parsed:
    """Parses a minute file. Nothing is dropped or changed silently: a value that is not a number
    is stored as missing and counted, a line without an ISIN is skipped and counted, and a trade
    without a publication time is placed at the file's minute, flagged (`published_estimated`)
    and counted. A file without a header line is refused."""
    m = NAME.match(file)
    if not m:
        raise ValueError(f"not a minute file: {file}")
    minute = f"{m[2]}T{m[3]}:{m[4]}:00Z"
    lines = text.splitlines()
    if not lines or not lines[0].strip():
        raise ValueError(f"{file}: empty, no header line")
    header = fields(lines[0])
    at = positions(header, feed.kind)
    if at["isin"] is None or at["ts"] is None:
        raise ValueError(f"{file}: no ISIN or time column in {header}")
    parsed = Parsed(header, [])
    problems = parsed.problems

    def num(name: str, value: str) -> float | None:
        if not value:
            return None
        try:
            n = float(value)
        except ValueError:
            n = math.nan
        if not math.isfinite(n):
            problems[f"{name}: not a number"] += 1
            return None
        return n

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
            problems["no ISIN: line skipped"] += 1
            continue
        if feed.kind == "pre":
            # Every value is read, so a malformed one is counted even on a side with no order;
            # a side without a price (0 or empty) then keeps no size.
            bid, bid_size = num("bid", get("bid")), num("bid_size", get("bid_size"))
            offer, offer_size = num("offer", get("offer")), num("offer_size", get("offer_size"))
            parsed.rows.append(
                (
                    get("ts"), feed.id, isin,
                    bid or None, bid_size if bid else None,
                    offer or None, offer_size if offer else None,
                    file, number, raw,
                )
            )  # fmt: skip
        else:
            price, qty, notation = num("price", get("price")), num("qty", get("qty")), _text(get("notation"))
            # PERC (bonds): the price is a percentage of nominal and the quantity is the nominal.
            notional = (
                None
                if price is None or qty is None
                else price / 100 * qty
                if notation == "PERC"
                else price * qty
            )
            flags = " ".join(f for f in get("flags").split(",") if f) or None
            published, estimated = get("published"), False
            if not published:
                published, estimated = minute, True
                problems["no publication time: file minute used"] += 1
            parsed.rows.append(
                (
                    published, estimated, _text(get("ts")), feed.id, isin, price, qty, notional,
                    _text(get("currency")), _text(get("venue")), _text(get("tid")), flags, notation,
                    file, number, raw,
                )
            )  # fmt: skip
    return parsed


def store(
    conn: psycopg.Connection, feed: Feed, file: str, text: str, sha256: str | None = None
) -> Parsed | None:
    """Takes the file in whole, once, in one transaction: if anything fails, nothing of it is kept
    and it can be taken in again. Returns what was taken in, or None if it was there already."""
    m = NAME.match(file)
    if not m:
        raise ValueError(f"not a minute file: {file}")
    parsed = parse(text, feed, file)
    table, columns = ("quotes", QUOTE_COLUMNS) if feed.kind == "pre" else ("trades", TRADE_COLUMNS)
    with conn.transaction():
        claimed = conn.execute(
            "INSERT INTO files (feed, name, day, minute, header, rows, sha256, problems)"
            " VALUES (%s, %s, %s, %s, %s, %s, %s, %s) ON CONFLICT DO NOTHING RETURNING 1",
            [
                feed.id, file, date.fromisoformat(m[2]), time(int(m[3]), int(m[4])), parsed.header,
                len(parsed.rows), sha256, Jsonb(dict(parsed.problems)) if parsed.problems else None,
            ],
        ).fetchone()  # fmt: skip
        if not claimed:
            return None
        with conn.cursor().copy(f"COPY {table} ({', '.join(columns)}) FROM STDIN") as copy:
            for row in parsed.rows:
                copy.write_row(row)
    return parsed
