"""What the explorer asks of the database. A view is one feed, one UTC day and a window in it,
[start, end). Totals and per-instrument figures of a whole day come from the serving summaries
(markets_core.serving), of a shorter window from the per-minute aggregates (quotes_1m, trades_1m);
the activity per minute and the coverage from serving.feed_minute; rows as published from the
hypertables.

Trade figures are per instrument and currency: an ISIN traded in two currencies is two rows, and
amounts in different currencies are never added together. A currency argument of "" means trades
that state none.

`summary`, `coverage` and `instruments` each send their statements first and read the results
after (the private `_summary`, `_coverage` and `_instruments` return the reading step), so that
`day` can send all of them in one pipeline.
"""

import json
from base64 import urlsafe_b64decode, urlsafe_b64encode
from collections.abc import Callable
from datetime import UTC, date, datetime, time, timedelta
from itertools import pairwise
from typing import NamedTuple

import psycopg

from markets_core.feeds import Feed
from markets_core.ingest import fields

INTERVALS = {"1m": "1 minute", "5m": "5 minutes", "15m": "15 minutes", "30m": "30 minutes", "1h": "1 hour"}


def window(day: date, start: str | None, end: str | None) -> tuple[datetime, datetime]:
    """A day and "HH:MM" bounds (UTC) to [start, end). No bounds: the whole day. Raises
    ValueError for the last day of the calendar, which has no next midnight."""
    if day >= date.max:
        raise ValueError(f"day {day} is out of range")
    midnight = datetime.combine(day, time(0), UTC)
    s = midnight + _offset(start) if start else midnight
    e = midnight + _offset(end) if end else midnight + timedelta(days=1)
    return s, max(e, s)


def _offset(hhmm: str) -> timedelta:
    h, m = hhmm.split(":")
    return timedelta(hours=int(h), minutes=int(m))


def days(conn: psycopg.Connection) -> dict[str, list[dict]]:
    """Per feed, the UTC days on which it holds rows, newest first: the minute files with rows
    held that day, how many of those the per-minute aggregates cover yet (`aggregated`), how many
    rows, and the minutes of the first and last of them.

    A day is that of the rows' partition time, the same day a window reads, so a file published
    just before midnight can count on the next day. Rows are held while the chunk they went into
    exists (table file_days): retention drops whole chunks, and a chunk made again for a later
    file is a new one, so a day comes back only with the rows of files loaded since. Header-only
    files hold no rows and are not counted."""
    out: dict[str, list[dict]] = {}
    for r in conn.execute(
        """SELECT d.feed, d.day, count(*) AS files, count(f.aggregated_at) AS aggregated, sum(d.rows) AS rows,
                  date_trunc('minute', min(d.first_at) AT TIME ZONE 'UTC')::time AS first,
                  date_trunc('minute', max(d.last_at) AT TIME ZONE 'UTC')::time AS last
           FROM file_days d JOIN files f USING (feed, name)
           WHERE d.chunk IN (SELECT format('%I.%I', chunk_schema, chunk_name) FROM timescaledb_information.chunks)
           GROUP BY d.feed, d.day ORDER BY d.feed, d.day DESC"""
    ):
        out.setdefault(r["feed"], []).append(
            {k: r[k] for k in ("day", "files", "aggregated", "rows", "first", "last")}
        )
    return out


def coverage(conn: psycopg.Connection, feed: Feed, day: date) -> dict:
    """How complete one feed's day is, from the minute files taken in (see `coverage_of`)."""
    return _coverage(conn, feed, day)()


def _coverage(conn: psycopg.Connection, feed: Feed, day: date) -> Callable[[], dict]:
    start, end = window(day, None, None)
    minutes = conn.execute(
        "SELECT minute, file_lines FROM serving.feed_minute"
        " WHERE feed = %s AND minute >= %s AND minute < %s AND file_lines IS NOT NULL",
        [feed.id, start, end],
    )
    return lambda: coverage_of(
        {r["minute"].astimezone(UTC).time(): r["file_lines"] for r in minutes.fetchall()}
    )


def coverage_of(minutes: dict[time, bool]) -> dict:
    """A day's coverage from its minute files: per minute with a file, whether it held lines.

    No feed publishes a schedule, so the minutes expected are the feed's observed session: every
    minute from its first file of the day to its last, both included. Of those, a minute is seen
    (a file with lines, even if none could be taken in), confirmed empty (a file with only its
    header: the feed said there was nothing) or missing (no file). `gaps` are the runs of missing minutes, each from its first minute to its
    last, both included. A day without files expects nothing."""
    if not minutes:
        return {"first": None, "last": None, "expected": 0, "seen": 0, "empty": 0, "missing": 0, "gaps": []}
    ordered = sorted(minutes)
    gaps = []
    for before, after in pairwise(ordered):
        a, b = _minute_of_day(before), _minute_of_day(after)
        if b - a > 1:
            gaps.append({"from": _time_at(a + 1), "to": _time_at(b - 1)})
    expected = _minute_of_day(ordered[-1]) - _minute_of_day(ordered[0]) + 1
    seen = sum(minutes.values())
    return {
        "first": ordered[0],
        "last": ordered[-1],
        "expected": expected,
        "seen": seen,
        "empty": len(minutes) - seen,
        "missing": expected - len(minutes),
        "gaps": gaps,
    }


def _minute_of_day(t: time) -> int:
    return t.hour * 60 + t.minute


def _time_at(minute_of_day: int) -> time:
    return time(minute_of_day // 60, minute_of_day % 60)


class Source(NamedTuple):
    """Where a window's per-instrument figures are read: `FROM ... WHERE ...` and its parameters,
    and the order of the points that open and close it, earliest first."""

    sql: str
    params: dict
    opens: str
    closes: str


def _source(feed: Feed, start: datetime, end: datetime) -> Source:
    """A whole UTC day from the serving summaries, anything shorter from the per-minute
    aggregates. Both have the columns the queries below use. The summaries also keep each open's
    and close's file and line, so a tie in time across venues goes to the earlier or later line;
    the per-minute aggregates do not, and such a tie stays undecided there."""
    p = {"feed": feed.id, "start": start, "end": end}
    if start == datetime.combine(start.date(), time(0), UTC) and end == start + timedelta(days=1):
        table = "serving.quotes_day" if feed.kind == "pre" else "serving.trades_day"
        return Source(
            f"{table} WHERE feed = %(feed)s AND day = %(day)s",
            p | {"day": start.date()},
            "priced_first_at, open_file, open_line",
            "priced_last_at, close_file, close_line",
        )
    view = "quotes_1m" if feed.kind == "pre" else "trades_1m"
    return Source(
        f"{view} WHERE feed = %(feed)s AND bucket >= %(start)s AND bucket < %(end)s",
        p,
        "priced_first_at",
        "priced_last_at",
    )


def summary(conn: psycopg.Connection, feed: Feed, start: datetime, end: datetime) -> dict:
    return _summary(conn, feed, start, end)()


def _summary(conn: psycopg.Connection, feed: Feed, start: datetime, end: datetime) -> Callable[[], dict]:
    source, p, _, _ = _source(feed, start, end)
    parts = {}
    if feed.kind == "pre":
        base = conn.execute(
            "SELECT coalesce(sum(updates), 0)::bigint AS rows, count(DISTINCT isin) AS instruments,"
            f" min(first_at) AS first, max(last_at) AS last FROM {source}",
            p,
        )
    else:
        base = conn.execute(
            "SELECT coalesce(sum(trades), 0)::bigint AS rows, count(DISTINCT isin) AS instruments,"
            f" min(first_at) AS first, max(last_at) AS last, sum(qty) AS quantity FROM {source}",
            p,
        )
        parts["by_currency"] = conn.execute(
            "SELECT currency, sum(trades)::bigint AS trades, sum(notional) AS notional"
            f" FROM {source} GROUP BY 1 ORDER BY 3 DESC NULLS LAST",
            p,
        )
        parts["by_venue"] = conn.execute(
            f"SELECT venue, sum(trades)::bigint AS trades FROM {source} GROUP BY 1 ORDER BY 2 DESC", p
        )
    counts = conn.execute(
        "SELECT minute AS t, events AS n FROM serving.feed_minute"
        " WHERE feed = %(feed)s AND minute >= %(start)s AND minute < %(end)s AND events > 0 ORDER BY 1",
        p,
    )
    header = conn.execute(
        "SELECT header FROM files WHERE feed = %s ORDER BY day DESC, minute DESC LIMIT 1", [feed.id]
    )

    def read() -> dict:
        out = base.fetchone() | {k: cur.fetchall() for k, cur in parts.items()}
        out["activity"] = _every_minute(counts.fetchall())
        h = header.fetchone()
        out["columns"] = h["header"] if h else []
        return out

    return read


SORTS = {
    "pre": {"isin", "name", "updates", "bid", "offer", "spread_bps", "last"},
    "post": {"isin", "name", "trades", "volume", "notional", "vwap", "last_price", "change_pct", "last"},
}


def _sort(feed: Feed, sort: str) -> str:
    """The column a ranking is sorted by: `sort` if the feed's rows have it, else the default."""
    if sort in SORTS[feed.kind]:
        return sort
    return "updates" if feed.kind == "pre" else "notional"


def instruments(
    conn: psycopg.Connection,
    feed: Feed,
    start: datetime,
    end: datetime,
    q: str,
    sort: str,
    desc: bool,
    limit: int,
    offset: int,
) -> dict:
    return _instruments(conn, feed, start, end, q, sort, desc, limit, offset)()


def _instruments(
    conn: psycopg.Connection,
    feed: Feed,
    start: datetime,
    end: datetime,
    q: str,
    sort: str,
    desc: bool,
    limit: int,
    offset: int,
) -> Callable[[], dict]:
    sort = _sort(feed, sort)
    source, p, opens, closes = _source(feed, start, end)
    descending = ", ".join(f"{c} DESC" for c in closes.split(", "))
    if feed.kind == "pre":
        agg = f"""SELECT isin, sum(updates)::bigint AS updates,
                   last(bid, last_at) AS bid, last(bid_size, last_at) AS bid_size,
                   last(offer, last_at) AS offer, last(offer_size, last_at) AS offer_size,
                   max(last_at) AS last
                 FROM {source} GROUP BY isin"""
        extra = """, CASE WHEN a.bid > 0 AND a.offer > 0
                     THEN (a.offer - a.bid) / ((a.offer + a.bid) / 2) * 10000 END AS spread_bps"""
    else:
        agg = f"""SELECT isin, currency, sum(trades)::bigint AS trades, sum(qty) AS volume,
                   sum(notional) AS notional, sum(price_qty) / nullif(sum(priced_qty), 0) AS vwap,
                   (array_agg(open ORDER BY {opens}) FILTER (WHERE open IS NOT NULL))[1] AS first_price,
                   (array_agg(close ORDER BY {descending}) FILTER (WHERE close IS NOT NULL))[1] AS last_price,
                   min(low) AS low, max(high) AS high,
                   string_agg(DISTINCT venue, ' ') AS venues, max(last_at) AS last
                 FROM {source} GROUP BY isin, currency"""
        extra = ", (a.last_price - a.first_price) / nullif(a.first_price, 0) * 100 AS change_pct"
    match = "WHERE %(q)s = '' OR a.isin ILIKE %(like)s OR i.name ILIKE %(like)s OR i.ticker ILIKE %(q)s"
    body = f"""WITH a AS ({agg})
               SELECT a.*{extra}, i.name, i.ticker, i.exch_code, i.security_type
               FROM a LEFT JOIN instruments i USING (isin) {match}"""
    p |= {"q": q, "like": f"%{q}%"}
    total = conn.execute(f"SELECT count(*) AS n FROM ({body}) x", p)
    items = conn.execute(
        f"SELECT * FROM ({body}) x ORDER BY {sort} {'DESC' if desc else 'ASC'} NULLS LAST, isin"
        + (", currency" if feed.kind == "post" else "")
        + " LIMIT %(limit)s OFFSET %(offset)s",
        p | {"limit": limit, "offset": offset},
    )
    return lambda: {"total": total.fetchone()["n"], "items": items.fetchall()}


def day(conn: psycopg.Connection, feed: Feed, day: date, limit: int) -> dict:
    """A whole UTC day as the explorer first shows it: the summary, the coverage, and the first
    `limit` instruments in the default order (`instruments.sort`, descending). The statements are
    those of `summary`, `coverage` and `instruments`, sent together in one pipeline, so they cost
    one round trip to the database. Each still reads its own snapshot, as the separate calls do.

    Results are read only after the pipeline closes: closing it sends the one Sync and receives
    every result, whereas a read inside it makes psycopg flush and wait first, a second trip."""
    start, end = window(day, None, None)
    sort = _sort(feed, "")
    with conn.pipeline():
        summary_of = _summary(conn, feed, start, end)
        coverage_of_day = _coverage(conn, feed, day)
        ranking = _instruments(conn, feed, start, end, "", sort, True, limit, 0)
    return {
        "summary": summary_of(),
        "coverage": coverage_of_day(),
        "instruments": {"sort": sort, "desc": True} | ranking(),
    }


def candles(
    conn: psycopg.Connection,
    feed: Feed,
    isin: str,
    currency: str | None,
    start: datetime,
    end: datetime,
    interval: str,
) -> list:
    """OHLC bars: trade prices in one currency with their quantity, or the mid of bid and offer
    for quotes (`currency` is then ignored). Trades need a currency."""
    width = INTERVALS.get(interval, "1 minute")
    p = [width, feed.id, isin, start, end]
    # Open and close are ordered by the times of the rows that set them: for trades, priced ones.
    if feed.kind == "pre":
        view, volume, only, first_at, last_at = "quotes_1m", "sum(updates)::float8", "", "first_at", "last_at"
    else:
        if currency is None:
            raise ValueError("trade candles are per currency")
        view, volume, only = "trades_1m", "sum(qty)", " AND coalesce(currency, '') = %s"
        first_at, last_at = "priced_first_at", "priced_last_at"
        p.append(currency)
    return conn.execute(
        f"""SELECT time_bucket(%s::interval, bucket) AS t,
                   first(open, {first_at}) FILTER (WHERE open IS NOT NULL) AS open, max(high) AS high,
                   min(low) AS low, last(close, {last_at}) FILTER (WHERE close IS NOT NULL) AS close,
                   {volume} AS volume
            FROM {view} WHERE feed = %s AND isin = %s AND bucket >= %s AND bucket < %s{only}
            GROUP BY 1 HAVING count(close) > 0 ORDER BY 1""",
        p,
    ).fetchall()


class RowKey(NamedTuple):
    """A row's place in the order rows are shown in: its time, then its file and line. Unique per
    feed, since a file's rows are taken in once (ingest.store)."""

    at: datetime
    file: str
    line: int


class Cursor(NamedTuple):
    """Where a page of rows starts: just after `key`, or (`before`) ends just before it. Before
    with no key is the last page; the first page has no cursor."""

    before: bool
    key: RowKey | None


LAST = Cursor(before=True, key=None)
_LINE_MAX = 2**31 - 1  # the column is an integer


def cursor_token(c: Cursor) -> str:
    """A cursor as the API hands it out: opaque, URL-safe, without padding."""
    key = None if c.key is None else [c.key.at.isoformat(), c.key.file, c.key.line]
    body = json.dumps({"b": c.before, "k": key}, separators=(",", ":")).encode()
    return urlsafe_b64encode(body).rstrip(b"=").decode()


def _text_param(s: str) -> bool:
    """Whether PostgreSQL can take `s` as text: UTF-8 without a NUL (a lone surrogate is not)."""
    try:
        s.encode()
    except UnicodeEncodeError:
        return False
    return "\x00" not in s


def parse_cursor(token: str) -> Cursor:
    """A token from cursor_token. Raises ValueError for anything else: it is read from a URL."""
    try:
        body = json.loads(urlsafe_b64decode(token + "=" * (-len(token) % 4)))
    except ValueError:
        raise ValueError("not a rows cursor") from None
    if not isinstance(body, dict) or body.keys() != {"b", "k"} or not isinstance(body["b"], bool):
        raise ValueError("not a rows cursor")
    before, key = body["b"], body["k"]
    if key is None:
        if not before:
            raise ValueError("not a rows cursor")
        return LAST
    if not (
        isinstance(key, list)
        and len(key) == 3
        and isinstance(key[0], str)
        and isinstance(key[1], str)
        and _text_param(key[1])
        and type(key[2]) is int
        and 0 <= key[2] <= _LINE_MAX
    ):
        raise ValueError("not a rows cursor")
    at = datetime.fromisoformat(key[0])
    if at.tzinfo is None:
        raise ValueError("not a rows cursor")
    return Cursor(before, RowKey(at, key[1], key[2]))


def _rows_sql(
    feed: Feed,
    start: datetime,
    end: datetime,
    isin: str | None,
    currency: str | None,
    cursor: Cursor | None,
    limit: int,
) -> tuple[str, list]:
    """One page of rows, and one more to tell whether there are further rows in its direction.
    Read in the index order (time, file, line): a page deep in the day costs what the first does.
    The page comes back in ascending order either way."""
    table, at = ("quotes", "ts") if feed.kind == "pre" else ("trades", "published")
    by_currency = currency is not None and feed.kind == "post"
    where = (
        f"feed = %s AND {at} >= %s AND {at} < %s"
        + (" AND isin = %s" if isin else "")
        + (" AND coalesce(currency, '') = %s" if by_currency else "")
    )
    p: list = [feed.id, start, end] + ([isin] if isin else []) + ([currency] if by_currency else [])
    before = cursor is not None and cursor.before
    if cursor is not None and cursor.key is not None:
        where += f" AND ({at}, file, line) {'<' if before else '>'} (%s::timestamptz, %s::text, %s::integer)"
        p += list(cursor.key)
    order = f"{at} DESC, file DESC, line DESC" if before else f"{at}, file, line"
    # Every row's file is in `files`: both are written in one transaction (ingest.store).
    sql = f"""SELECT x.at, x.file, x.line, x.raw, f.header
            FROM (SELECT raw, file, {at} AS at, line FROM {table} WHERE {where}
                  ORDER BY {order} LIMIT %s) x
            JOIN files f ON f.feed = %s AND f.name = x.file
            ORDER BY x.at, x.file, x.line"""
    return sql, p + [limit + 1, feed.id]


def rows(
    conn: psycopg.Connection,
    feed: Feed,
    start: datetime,
    end: datetime,
    isin: str | None,
    limit: int,
    cursor: Cursor | None = None,
    currency: str | None = None,
):
    """The lines as published, one page in order, with the total from the aggregates; for trades,
    optionally only those in one currency. Each line is read with the header of the file it came
    from: `parts` are runs of consecutive lines whose files share a header, each with its columns.

    Pages are found by the cursor, not by counting rows: rows taken in while someone pages do not
    move the rows of the pages they have not seen yet, nor show any row twice. `next` and `prev`
    are the tokens of the pages either side (None at either end), `last` that of the last page."""
    view, n = ("quotes_1m", "updates") if feed.kind == "pre" else ("trades_1m", "trades")
    by_currency = currency is not None and feed.kind == "post"
    vwhere = (
        "feed = %s AND bucket >= %s AND bucket < %s"
        + (" AND isin = %s" if isin else "")
        + (" AND coalesce(currency, '') = %s" if by_currency else "")
    )
    vp = [feed.id, start, end] + ([isin] if isin else []) + ([currency] if by_currency else [])
    total = conn.execute(
        f"SELECT coalesce(sum({n}), 0)::bigint AS n FROM {view} WHERE {vwhere}", vp
    ).fetchone()["n"]

    sql, p = _rows_sql(feed, start, end, isin, currency, cursor, limit)
    lines = conn.execute(sql, p).fetchall()
    before = cursor is not None and cursor.before
    further = len(lines) > limit
    if further:
        # The extra row is the one furthest along in the direction read.
        lines = lines[1:] if before else lines[:-1]
    first = last = None
    if lines:
        first = RowKey(lines[0]["at"], lines[0]["file"], lines[0]["line"])
        last = RowKey(lines[-1]["at"], lines[-1]["file"], lines[-1]["line"])
    # Towards the side the page was not read: rows there are likely when the cursor had a key, but
    # may have been dropped since (retention), so ask rather than assume.
    if before:
        has_prev = further
        has_next = (
            cursor.key is not None
            and last is not None
            and _any(conn, feed, start, end, isin, currency, Cursor(False, last))
        )
    else:
        has_next = further
        has_prev = (
            cursor is not None
            and first is not None
            and _any(conn, feed, start, end, isin, currency, Cursor(True, first))
        )

    parts: list[dict] = []
    for r in lines:
        if not parts or parts[-1]["columns"] != r["header"]:
            parts.append({"columns": r["header"], "rows": []})
        parts[-1]["rows"].append(_cells(r["raw"], len(r["header"])))
    return {
        "total": total,
        "parts": parts,
        "next": cursor_token(Cursor(False, last)) if has_next else None,
        "prev": cursor_token(Cursor(True, first)) if has_prev else None,
        "last": cursor_token(LAST),
    }


def _any(conn, feed, start, end, isin, currency, cursor: Cursor) -> bool:
    """Whether the window holds a row past `cursor` in its direction."""
    sql, p = _rows_sql(feed, start, end, isin, currency, cursor, 0)
    return conn.execute(sql, p).fetchone() is not None


def _every_minute(counts: list[dict]) -> list[dict]:
    """Per-minute counts from the first minute with data to the last, a quiet minute as 0, so a
    line drawn through them does not bridge a gap. The arithmetic is in UTC: the times arrive in
    the database session's time zone, where a minute added across a clock change is not a minute."""
    if not counts:
        return []
    by_t = {r["t"].astimezone(UTC): r["n"] for r in counts}
    t, last, out = min(by_t), max(by_t), []
    while t <= last:
        out.append({"t": t, "n": by_t.get(t, 0)})
        t += timedelta(minutes=1)
    return out


def _cells(raw: str, n: int) -> list[str | None]:
    v = fields(raw)
    return [(x or None) for x in (v + [""] * (n - len(v)))[:n]]
