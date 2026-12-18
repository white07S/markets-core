"""A DMD minute file into the database: parsed, normalised and copied in one transaction.

The feeds use three headings for the same things: pre-trade (`bidLimitPrice`, ...), UK
post-trade (`mifidPrice`, ...) and EU post-trade ("Price", ...). Each is found by its heading
with case, spaces and punctuation ignored. The original line is kept beside the parsed values.
"""

import csv
import logging
import math
import re
from collections import Counter
from dataclasses import dataclass, field
from datetime import UTC, date, datetime, time
from pathlib import Path

import psycopg
from psycopg.rows import tuple_row
from psycopg.types.json import Jsonb

from markets_core import dmd, names, originals, serving
from markets_core.feeds import Feed, Kind

log = logging.getLogger("markets_core.ingest")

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


@dataclass(frozen=True)
class Original:
    feed: Feed
    ref: dmd.FileRef
    content: bytes = field(repr=False)
    sha256: str
    kept_at: datetime


def land(root: Path, feed: Feed, ref: dmd.FileRef, content: bytes) -> Original:
    """Keep the original before opening a database connection or decoding the bytes."""
    _, digest = originals.keep(root, feed.id, ref.date, ref.name, content)
    return Original(feed, ref, content, digest, datetime.now(UTC))


def _record_resend(cur: psycopg.Cursor, original: Original, upload: tuple) -> bool:
    """Return whether the name is already claimed. Only new digests await review, carrying
    `upload` (uploaded_at, remote_sha256, put_at) over from unloaded_originals."""
    feed, name, digest = original.feed.id, original.ref.name, original.sha256
    key = (feed, name)
    # Serialize the first claim and all its successors, even before a files row exists.
    # A hash collision only makes two unrelated names wait for one another.
    cur.execute("SELECT pg_advisory_xact_lock(hashtext(%s), hashtext(%s))", key)
    first = cur.execute("SELECT sha256 FROM files WHERE feed = %s AND name = %s", key).fetchone()
    if first is None:
        return False
    if first[0] == digest:
        return True
    latest = cur.execute(
        "SELECT version, sha256 FROM file_versions WHERE feed = %s AND name = %s"
        " ORDER BY version DESC LIMIT 1",
        key,
    ).fetchone()
    version, previous = latest or (1, first[0])
    added = cur.execute(
        "INSERT INTO file_versions (feed, name, version, sha256, bytes, kept_at, replaces_sha256,"
        " uploaded_at, remote_sha256, put_at)"
        " VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s)"
        " ON CONFLICT (feed, name, sha256) DO NOTHING RETURNING 1",
        (feed, name, version + 1, digest, len(original.content), original.kept_at, previous, *upload),
    ).fetchone()
    if added:
        reason = "unknown predecessor digest" if previous is None else "changed original"
        log.warning("%s %s: %s, version %d awaits review", feed, name, reason, version + 1)
    return True


def _record_days(cur: psycopg.Cursor, feed: str, name: str, table: str, batch: str) -> None:
    """Where one file's rows are held (table file_days): per UTC day of their partition time, the
    count, first and last time and the chunk. Run after the rows of `batch` went into `table`,
    so the chunks exist; retention cannot drop them before commit (serving.LOCK is held)."""
    at = "ts" if table == "quotes" else "published"
    cur.execute(
        f"""INSERT INTO file_days (feed, name, day, rows, first_at, last_at, chunk)
            SELECT %s, %s, r.day, r.n, r.first_at, r.last_at, format('%%I.%%I', c.chunk_schema, c.chunk_name)
            FROM (SELECT ({at} AT TIME ZONE 'UTC')::date AS day, count(*) AS n, min({at}) AS first_at,
                         max({at}) AS last_at
                  FROM {batch} GROUP BY 1) r
            JOIN timescaledb_information.chunks c
              ON format('%%I.%%I', c.hypertable_schema, c.hypertable_name)::regclass = %s::regclass
             AND c.range_start <= r.day::timestamp AT TIME ZONE 'UTC'
             AND c.range_end > r.day::timestamp AT TIME ZONE 'UTC'""",
        (feed, name, table),
    )


def store(conn: psycopg.Connection, original: Original) -> Parsed | None:
    """Publish the first version, its rows and their serving summaries atomically. A resend
    leaves published rows alone and returns None, even when its bytes have changed."""
    feed, ref = original.feed, original.ref
    m = NAME.fullmatch(ref.name)
    if not m or m[2] != ref.date:
        raise ValueError(f"not a minute file for {ref.date}: {ref.name}")
    # Keep the digest even if parsing or COPY rolls back. The collector uses autocommit.
    key = (feed.id, ref.name, original.sha256)
    conn.execute(
        "INSERT INTO unloaded_originals (feed, name, sha256, day, bytes)"
        " SELECT %s, %s, %s, %s, %s WHERE NOT EXISTS"
        " (SELECT FROM kept_originals WHERE feed = %s AND name = %s AND sha256 = %s)"
        " ON CONFLICT DO NOTHING",
        (*key, date.fromisoformat(ref.date), len(original.content), *key),
    )
    with conn.transaction(), conn.cursor(row_factory=tuple_row) as cur:
        # What the uploader recorded for the original goes with it, so it is not sent again and an
        # earlier PUT of it still counts.
        moved = cur.execute(
            "DELETE FROM unloaded_originals WHERE feed = %s AND name = %s AND sha256 = %s"
            " RETURNING uploaded_at, remote_sha256, put_at",
            key,
        ).fetchone()
        upload = moved or (None, None, None)
        if _record_resend(cur, original, upload):
            return None
        parsed = parse(dmd.text(ref, original.content), feed, ref.name)
        cur.execute(
            "INSERT INTO files (feed, name, day, minute, header, rows, sha256, bytes, kept_at, problems, days_recorded,"
            " uploaded_at, remote_sha256, put_at)"
            " VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s, true, %s, %s, %s)",
            [
                feed.id, ref.name, date.fromisoformat(m[2]), time(int(m[3]), int(m[4])), parsed.header,
                len(parsed.rows), original.sha256, len(original.content), original.kept_at,
                Jsonb(dict(parsed.problems)) if parsed.problems else None, *upload,
            ],
        )  # fmt: skip
        table, columns = ("quotes", QUOTE_COLUMNS) if feed.kind == "pre" else ("trades", TRADE_COLUMNS)
        # Through a batch table, so the serving summaries read this file's rows and not the table's.
        cur.execute(f"CREATE TEMPORARY TABLE batch (LIKE {table}) ON COMMIT DROP")
        with cur.copy(f"COPY batch ({', '.join(columns)}) FROM STDIN") as copy:
            for row in parsed.rows:
                copy.write_row(row)
        serving.publish(cur, table, "batch", feed.id, ref.name)
        _record_days(cur, feed.id, ref.name, table, "batch")
        isin = columns.index("isin")
        names.enqueue(conn, {row[isin] for row in parsed.rows})
    return parsed
