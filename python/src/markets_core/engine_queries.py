"""What the explorer asks of the engine's store (`markets-engine`, the schema of the Rust crate
market-store): the same views as markets_core.queries gives of the collector's tables, read from
`serving_v2`, `market` and `ingestion`, under the `markets_read` role.

Every view is read in one read-only REPEATABLE READ transaction (`Read`), whose first statement
locks `ingestion.heads` in ACCESS SHARE mode before the snapshot is taken, as the store's own
readers do (market_store::recent): an eviction of a day has then either committed or dropped
nothing, and it waits for the view to end. Each answer names the revision it is as of: the
projection head Q and the number of reviews the projector has applied (`revision`), which is
what the serving tables hold (DESIGN.md, section 7). Event rows and file versions are read up to
the same batch.

What each figure is, where it differs from the collector's tables:

- **Counts as published** (rows, distinct series, activity per minute): `serving_v2.feed_day`
  for a whole UTC day, `serving_v2.series_minute` for a shorter window, `serving_v2.feed_minute`
  per minute. Quotes count by distribution time, trade reports by publication time (by
  execution time when a report has none: the collector placed those at their file's minute).
  A version held for review, or replaced by a reviewed one, counts nowhere.
- **Instruments are series** (`ref.event_series`): the stream a feed delivers, keyed by the
  venue's order book or by instrument, MIC of execution and currency. An item carries its
  `series` id and the instrument code (`isin`, whatever its scheme) of its key, or for a book of
  the latest event that names one.
- **Names** are the reference data's, which `markets-engine` records
  (`ref.isin_names_as_of` on the window's first day, as believed when the view is read), else the
  collector's `instruments` table where it is there to read; ticker, exchange code and security
  type come from that table only. Neither is needed: an item without either has no name.
- **Trade figures are effective trades by execution minute** (`serving_v2.trade_minute`):
  cancellations and amendments applied (`echo-tid-chain` v1), each report in the minute it was
  executed. Per series and currency: an amount in one currency is never added to another. The
  day breakdowns `venue_day` and `currency_day` are not read: they leave out bars without a MIC
  or a currency, which the explorer shows as a group of their own, and the ranking needs the
  minute bars anyway. No table per series and day is kept, so a day's ranking sums the minute
  rows of the day (`quote_minute`, `trade_minute`, `series_minute`).
- **Coverage** is read from the committed minute files (`ingestion.file_versions` and
  `ingestion.batches`), as the engine's metrics read it.
- **Rows as published** come from `market.quote_events`, `market.trade_reports` and
  `market.late_events` with each row's file version header, paged by (time, file version,
  line), where the time is the event's original clock floored to the microsecond. A day evicted
  to the archive has no rows here (`Evicted`).
"""

import json
from base64 import urlsafe_b64decode, urlsafe_b64encode
from datetime import UTC, date, datetime, time, timedelta
from typing import NamedTuple

import psycopg
from psycopg.types.numeric import FloatLoader

from markets_core import queries
from markets_core.feeds import Feed
from markets_core.ingest import NAME

# A price unit that is a currency (the store's others are `book` and `not_reported`).
CURRENCY = "CASE WHEN {unit} ~ '^[A-Z]{{3}}$' THEN {unit}::text END"
# A version held for review or replaced by a reviewed one counts nowhere.
COUNTED = "file_version_id NOT IN (SELECT file_version_id FROM market.uncounted_versions)"


class Names(NamedTuple):
    """Where names can be read, asked once of the store (`api.create_app`)."""

    collector: bool  # the collector's `instruments` table
    reference: bool  # the engine's, through ref.isin_names_as_of


NAMES_READABLE = """
SELECT CASE WHEN to_regclass('public.instruments') IS NULL THEN false
            ELSE has_table_privilege('public.instruments', 'SELECT') END AS collector,
       CASE WHEN to_regprocedure('ref.isin_names_as_of(date, timestamp with time zone)') IS NULL THEN false
            ELSE has_table_privilege('ref.identifier', 'SELECT')
                 AND has_table_privilege('ref.instrument_detail', 'SELECT') END AS reference
"""


class Evicted(Exception):
    """The window's rows were evicted from the store to the archive."""


class Read(NamedTuple):
    """A view's transaction: its connection and the revision it reads."""

    conn: psycopg.Connection
    batch: int  # Q, 0 before the first batch is projected
    reviews: int

    @property
    def revision(self) -> dict:
        return {"batch": self.batch, "reviews": self.reviews}


def begin(conn: psycopg.Connection) -> Read:
    """Starts the view's transaction on `conn` (in a `conn.transaction()` block) and reads its
    revision. The lock comes before the snapshot: LOCK takes none."""
    # JSON has one kind of number: exact amounts reach the explorer as floats, as the
    # collector's float8 columns do. Research reads exact values through market-py.
    conn.adapters.register_loader("numeric", FloatLoader)
    conn.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
    conn.execute("LOCK TABLE ingestion.heads IN ACCESS SHARE MODE")
    h = conn.execute("SELECT coalesce(projected, 0) AS q, applied FROM ingestion.heads").fetchone()
    return Read(conn, h["q"], h["applied"])


def _ns(at: datetime) -> int:
    """An instant as UTC nanoseconds since the epoch, exactly (the store's clock)."""
    delta = at - datetime(1970, 1, 1, tzinfo=UTC)
    return (delta.days * 86_400 + delta.seconds) * 1_000_000_000 + delta.microseconds * 1000


def _whole_day(start: datetime, end: datetime) -> bool:
    return start == datetime.combine(start.date(), time(0), UTC) and end == start + timedelta(days=1)


def days(r: Read) -> dict[str, list[dict]]:
    """Per feed, the UTC days on which it has rows as published, newest first: the minute files
    named for that day that hold lines (`files`), how many of those are projected (`aggregated`;
    the others are committed past Q), the rows, and the first and last minute with any."""
    files: dict[tuple[str, date], tuple[int, int]] = {}
    # The day is the one in the DMD file name (markets_core.ingest.NAME).
    for row in r.conn.execute(
        r"""SELECT f.feed_id AS feed,
                   substring(f.logical_name from '-(\d{4}-\d{2}-\d{2})T\d{2}_\d{2}\.csv$')::date AS day,
                   count(DISTINCT f.logical_name) AS files,
                   count(DISTINCT f.logical_name) FILTER (WHERE b.batch_id <= %s) AS aggregated
              FROM ingestion.file_versions f JOIN ingestion.batches b USING (file_version_id)
             WHERE cardinality(f.header) > 0 AND b.accepted + b.rejected > 0
             GROUP BY 1, 2""",
        [r.batch],
    ):
        if row["day"] is not None:
            files[(row["feed"], row["day"])] = (row["files"], row["aggregated"])
    out: dict[str, list[dict]] = {}
    for row in r.conn.execute(
        """SELECT d.feed_id AS feed, d.day, d.quotes + d.reports AS rows,
                  (SELECT m.minute FROM serving_v2.feed_minute m
                    WHERE m.feed_id = d.feed_id AND m.minute >= d.day AND m.minute < d.day + 1
                      AND m.quotes + m.reports > 0 ORDER BY m.minute LIMIT 1) AS first,
                  (SELECT m.minute FROM serving_v2.feed_minute m
                    WHERE m.feed_id = d.feed_id AND m.minute >= d.day AND m.minute < d.day + 1
                      AND m.quotes + m.reports > 0 ORDER BY m.minute DESC LIMIT 1) AS last
             FROM serving_v2.feed_day d
            WHERE d.quotes + d.reports > 0
            ORDER BY d.feed_id, d.day DESC"""
    ):
        n, aggregated = files.get((row["feed"], row["day"]), (0, 0))
        out.setdefault(row["feed"], []).append(
            {
                "day": row["day"],
                "files": n,
                "aggregated": aggregated,
                "rows": row["rows"],
                "first": row["first"].astimezone(UTC).time() if row["first"] else None,
                "last": row["last"].astimezone(UTC).time() if row["last"] else None,
                "revision": r.revision,
            }
        )
    return out


def coverage(r: Read, feed: Feed, day: date) -> dict:
    """How complete one feed's day is, from its minute files committed up to Q: as
    markets_core.queries.coverage_of has it, a minute with a file is seen when the file held
    lines (taken in or refused), empty when it held only its header."""
    queries.window(day, None, None)  # refuses the last day of the calendar
    minutes: dict[time, bool] = {}
    for row in r.conn.execute(
        """SELECT f.logical_name::text AS name, bool_or(b.accepted + b.rejected > 0) AS lines
             FROM ingestion.file_versions f JOIN ingestion.batches b USING (file_version_id)
            WHERE f.feed_id = %s AND strpos(f.logical_name, %s) > 0 AND b.batch_id <= %s
              AND cardinality(f.header) > 0
            GROUP BY 1""",
        [feed.id, f"-{day.isoformat()}T", r.batch],
    ):
        m = NAME.fullmatch(row["name"])
        if m and m[2] == day.isoformat():
            at = time(int(m[3]), int(m[4]))
            minutes[at] = minutes.get(at, False) or row["lines"]
    return queries.coverage_of(minutes) | {"revision": r.revision}


def summary(r: Read, feed: Feed, start: datetime, end: datetime) -> dict:
    p = {"feed": feed.id, "start": start, "end": end, "day": start.date()}
    column = "quotes" if feed.kind == "pre" else "reports"
    if _whole_day(start, end):
        counted = r.conn.execute(
            f"SELECT {column} AS rows, series_count AS instruments FROM serving_v2.feed_day"
            " WHERE feed_id = %(feed)s AND day = %(day)s",
            p,
        ).fetchone() or {"rows": 0, "instruments": 0}
    else:
        counted = r.conn.execute(
            f"""SELECT coalesce(sum({column}), 0)::bigint AS rows,
                       count(DISTINCT series_id) FILTER (WHERE {column} > 0) AS instruments
                  FROM serving_v2.series_minute
                 WHERE feed_id = %(feed)s AND minute >= %(start)s AND minute < %(end)s""",
            p,
        ).fetchone()
    activity = r.conn.execute(
        "SELECT minute AS t, quotes + reports AS n FROM serving_v2.feed_minute"
        " WHERE feed_id = %(feed)s AND minute >= %(start)s AND minute < %(end)s AND quotes + reports > 0"
        " ORDER BY 1",
        p,
    ).fetchall()
    out = {"rows": counted["rows"], "instruments": counted["instruments"]}
    out |= _first_last(r, feed, start, end, activity)
    if feed.kind == "post":
        source = (
            "serving_v2.trade_minute m JOIN ref.event_series e ON e.series_id = m.series_id"
            " WHERE e.feed_id = %(feed)s AND m.minute >= %(start)s AND m.minute < %(end)s"
        )
        out["quantity"] = r.conn.execute(f"SELECT sum(m.quantity) AS q FROM {source}", p).fetchone()["q"]
        out["by_currency"] = r.conn.execute(
            f"SELECT {CURRENCY.format(unit='m.unit')} AS currency, sum(m.reports)::bigint AS trades,"
            f" sum(m.cash_turnover) AS notional FROM {source} GROUP BY 1 ORDER BY 3 DESC NULLS LAST, 1",
            p,
        ).fetchall()
        out["by_venue"] = r.conn.execute(
            f"SELECT m.execution_mic::text AS venue, sum(m.reports)::bigint AS trades FROM {source}"
            " GROUP BY 1 ORDER BY 2 DESC, 1",
            p,
        ).fetchall()
    out["activity"] = queries._every_minute(activity)
    header = r.conn.execute(
        """SELECT f.header FROM ingestion.file_versions f JOIN ingestion.batches b USING (file_version_id)
            WHERE f.feed_id = %s AND b.batch_id <= %s AND cardinality(f.header) > 0
            ORDER BY f.logical_name DESC, b.batch_id DESC LIMIT 1""",
        [feed.id, r.batch],
    ).fetchone()
    out["columns"] = header["header"] if header else []
    return out | {"revision": r.revision}


def _first_last(r: Read, feed: Feed, start: datetime, end: datetime, activity: list[dict]) -> dict:
    """The first and last row's time in the window, as published: from the event rows (floored
    to the microsecond), or, where those were evicted, the first and last minute with rows."""
    if not activity:
        return {"first": None, "last": None}
    table, stream = (
        ("market.quote_events", "quote") if feed.kind == "pre" else ("market.trade_reports", "trade")
    )
    at = "distributed_ns" if feed.kind == "pre" else "coalesce(published_ns, executed_ns)"
    out = {}
    for key, minute, order in (("first", activity[0]["t"], "ASC"), ("last", activity[-1]["t"], "DESC")):
        bounds = {"feed": feed.id, "stream": stream, "batch": r.batch}
        bounds |= {"from": max(minute, start), "to": min(minute + timedelta(minutes=1), end)}
        bounds |= {"from_ns": _ns(bounds["from"]), "to_ns": _ns(bounds["to"])}
        row = r.conn.execute(
            f"""SELECT t FROM (
                    (SELECT chunk_time AS t FROM {table}
                      WHERE feed_id = %(feed)s AND chunk_time >= %(from)s AND chunk_time < %(to)s
                        AND batch_id <= %(batch)s AND {COUNTED}
                      ORDER BY chunk_time {order} LIMIT 1)
                    UNION ALL
                    (SELECT market.floor_micros({at}) FROM market.late_events
                      WHERE stream = %(stream)s AND feed_id = %(feed)s AND {at} >= %(from_ns)s
                        AND {at} < %(to_ns)s AND batch_id <= %(batch)s AND {COUNTED}
                      ORDER BY 1 {order} LIMIT 1)) x
                ORDER BY t {order} LIMIT 1""",
            bounds,
        ).fetchone()
        out[key] = row["t"] if row else minute
    return out


SORTS = queries.SORTS


def instruments(
    r: Read,
    feed: Feed,
    start: datetime,
    end: datetime,
    q: str,
    sort: str,
    desc: bool,
    limit: int,
    offset: int,
    names: Names,
) -> dict:
    """One page of the window's series, ranked. `names`: where names can be read."""
    sort = queries._sort(feed, sort)
    p = {
        "feed": feed.id,
        "start": start,
        "end": end,
        "q": q,
        "like": f"%{q}%",
        "limit": limit,
        "offset": offset,
        "on": start.astimezone(UTC).date(),
    }
    if feed.kind == "pre":
        events = "market.quote_events"
        agg = """WITH c AS (
                     SELECT series_id, sum(quotes)::bigint AS updates FROM serving_v2.series_minute
                      WHERE feed_id = %(feed)s AND minute >= %(start)s AND minute < %(end)s AND quotes > 0
                      GROUP BY series_id),
                 b AS (
                     SELECT m.series_id,
                            (array_agg(m.bid ORDER BY m.last_ns DESC))[1] AS bid,
                            (array_agg(m.bid_size ORDER BY m.last_ns DESC))[1] AS bid_size,
                            (array_agg(m.offer ORDER BY m.last_ns DESC))[1] AS offer,
                            (array_agg(m.offer_size ORDER BY m.last_ns DESC))[1] AS offer_size,
                            max(m.last_ns) AS last_ns
                       FROM serving_v2.quote_minute m JOIN c ON c.series_id = m.series_id
                      WHERE m.minute >= %(start)s AND m.minute < %(end)s
                      GROUP BY m.series_id),
                 a AS (
                     SELECT c.series_id AS series, c.updates, b.bid, b.bid_size, b.offer, b.offer_size,
                            CASE WHEN b.bid > 0 AND b.offer > 0
                                 THEN (b.offer - b.bid) / ((b.offer + b.bid) / 2) * 10000 END AS spread_bps,
                            market.floor_micros(b.last_ns) AS last
                       FROM c LEFT JOIN b USING (series_id))"""
        keys = "series"
    else:
        events = "market.trade_reports"
        agg = f"""WITH bars AS (
                      SELECT m.series_id AS series, {CURRENCY.format(unit="m.unit")} AS currency,
                             sum(m.reports)::bigint AS trades, sum(m.quantity) AS volume,
                             sum(m.cash_turnover) AS notional,
                             sum(m.price_quantity) / nullif(sum(m.priced_quantity), 0) AS vwap,
                             (array_agg(m.open ORDER BY m.priced_first_ns) FILTER (WHERE m.open IS NOT NULL))[1]
                                 AS first_price,
                             (array_agg(m.close ORDER BY m.priced_last_ns DESC) FILTER (WHERE m.close IS NOT NULL))[1]
                                 AS last_price,
                             min(m.low) AS low, max(m.high) AS high,
                             string_agg(DISTINCT m.execution_mic::text, ' ') AS venues,
                             string_agg(DISTINCT m.notation::text, ' ') AS notations,
                             market.floor_micros(max(m.last_ns)) AS last
                        FROM serving_v2.trade_minute m JOIN ref.event_series e ON e.series_id = m.series_id
                       WHERE e.feed_id = %(feed)s AND m.minute >= %(start)s AND m.minute < %(end)s
                       GROUP BY 1, 2),
                  a AS (SELECT bars.*, (bars.last_price - bars.first_price) / nullif(bars.first_price, 0) * 100 AS change_pct
                          FROM bars)"""
        keys = "series, currency"
    # The instrument code of the series: of its key, or for a book, its latest event's.
    named = (
        "LEFT JOIN instruments i ON i.isin = k.isin"
        if names.collector
        else "LEFT JOIN (SELECT NULL::text AS isin, NULL::text AS name, NULL::text AS ticker,"
        " NULL::text AS exch_code, NULL::text AS security_type) i ON false"
    )
    # The engine's names first: at most one instrument holds an ISIN on a day, with one name.
    named += (
        " LEFT JOIN ref.isin_names_as_of(%(on)s, now()) rn ON rn.isin = k.isin"
        if names.reference
        else " LEFT JOIN (SELECT NULL::text AS isin, NULL::text AS name) rn ON false"
    )
    body = f"""{agg}
               SELECT a.*, k.isin, k.scheme, coalesce(rn.name, i.name) AS name, i.ticker, i.exch_code,
                      i.security_type
                 FROM a JOIN ref.event_series e ON e.series_id = a.series
                 CROSS JOIN LATERAL (
                     SELECT coalesce(e.instrument::text, (
                                SELECT t.instrument::text FROM {events} t
                                 WHERE t.series_id = a.series AND t.instrument IS NOT NULL
                                 ORDER BY t.chunk_time DESC LIMIT 1)) AS isin,
                            coalesce(e.scheme::text, (
                                SELECT t.scheme::text FROM {events} t
                                 WHERE t.series_id = a.series AND t.instrument IS NOT NULL
                                 ORDER BY t.chunk_time DESC LIMIT 1)) AS scheme) k
                 {named}"""
    match = "WHERE %(q)s = '' OR x.isin ILIKE %(like)s OR x.name ILIKE %(like)s OR x.ticker ILIKE %(q)s"
    total = r.conn.execute(f"SELECT count(*) AS n FROM ({body}) x {match}", p).fetchone()["n"]
    order = f"{sort} {'DESC' if desc else 'ASC'} NULLS LAST, isin NULLS LAST, {keys}"
    items = r.conn.execute(
        f"SELECT * FROM ({body}) x {match} ORDER BY {order} LIMIT %(limit)s OFFSET %(offset)s", p
    ).fetchall()
    return {"total": total, "items": items, "revision": r.revision}


def day(r: Read, feed: Feed, d: date, limit: int, names: Names) -> dict:
    """A whole UTC day as the explorer first shows it, all of one revision."""
    start, end = queries.window(d, None, None)
    sort = queries._sort(feed, "")
    return {
        "summary": summary(r, feed, start, end),
        "coverage": coverage(r, feed, d),
        "instruments": {"sort": sort, "desc": True}
        | instruments(r, feed, start, end, "", sort, True, limit, 0, names),
        "revision": r.revision,
    }


def candles(
    r: Read, feed: Feed, series: int, currency: str | None, start: datetime, end: datetime, interval: str
) -> list:
    """Bars of one series: the mid of bid and offer for quotes (with the updates as volume), or
    effective trade prices in one currency by execution minute, with their quantity."""
    width = queries.INTERVALS.get(interval, "1 minute")
    p = {"w": width, "feed": feed.id, "series": series, "start": start, "end": end, "currency": currency}
    if feed.kind == "pre":
        sql = """SELECT time_bucket(%(w)s::interval, m.minute) AS t,
                        first(m.open, m.first_ns) FILTER (WHERE m.open IS NOT NULL) AS open, max(m.high) AS high,
                        min(m.low) AS low, last(m.close, m.last_ns) FILTER (WHERE m.close IS NOT NULL) AS close,
                        sum(m.updates)::float8 AS volume
                   FROM serving_v2.quote_minute m"""
        only = ""
    else:
        if currency is None:
            raise ValueError("trade candles are per currency")
        sql = """SELECT time_bucket(%(w)s::interval, m.minute) AS t,
                        first(m.open, m.priced_first_ns) FILTER (WHERE m.open IS NOT NULL) AS open,
                        max(m.high) AS high, min(m.low) AS low,
                        last(m.close, m.priced_last_ns) FILTER (WHERE m.close IS NOT NULL) AS close,
                        sum(m.quantity) AS volume
                   FROM serving_v2.trade_minute m"""
        only = f" AND coalesce({CURRENCY.format(unit='m.unit')}, '') = %(currency)s"
    return r.conn.execute(
        f"""{sql} JOIN ref.event_series e ON e.series_id = m.series_id
             WHERE e.feed_id = %(feed)s AND m.series_id = %(series)s
               AND m.minute >= %(start)s AND m.minute < %(end)s{only}
             GROUP BY 1 HAVING count(m.close) > 0 ORDER BY 1""",
        p,
    ).fetchall()


class RowKey(NamedTuple):
    """A row's place in the order rows are shown in: its time floored to the microsecond, then
    its file version and line. Unique per feed: a version's lines are committed once."""

    at: datetime
    file_version: int
    line: int


class Cursor(NamedTuple):
    before: bool
    key: RowKey | None


LAST = Cursor(before=True, key=None)
_ID_MAX = 2**63 - 1


def cursor_token(c: Cursor) -> str:
    """Opaque and URL-safe; marked as the engine's (`s`), so that a token of the collector's
    rows (markets_core.queries) is refused here and this one there."""
    key = None if c.key is None else [c.key.at.isoformat(), c.key.file_version, c.key.line]
    body = json.dumps({"s": "engine", "b": c.before, "k": key}, separators=(",", ":")).encode()
    return urlsafe_b64encode(body).rstrip(b"=").decode()


def parse_cursor(token: str) -> Cursor:
    """A token from cursor_token. Raises ValueError for anything else: it is read from a URL."""
    try:
        body = json.loads(urlsafe_b64decode(token + "=" * (-len(token) % 4)))
    except ValueError:
        raise ValueError("not a rows cursor") from None
    if (
        not isinstance(body, dict)
        or body.keys() != {"s", "b", "k"}
        or body["s"] != "engine"
        or not isinstance(body["b"], bool)
    ):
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
        and all(type(k) is int for k in key[1:])
        and 0 < key[1] <= _ID_MAX
        and 0 <= key[2] <= 2**31 - 1
    ):
        raise ValueError("not a rows cursor")
    try:
        at = datetime.fromisoformat(key[0])
    except ValueError:
        raise ValueError("not a rows cursor") from None
    if at.tzinfo is None:
        raise ValueError("not a rows cursor")
    return Cursor(before, RowKey(at, key[1], key[2]))


def _rows_sql(
    r: Read,
    feed: Feed,
    start: datetime,
    end: datetime,
    series: int | None,
    currency: str | None,
    cursor: Cursor | None,
    limit: int,
) -> tuple[str, dict]:
    """One page of rows and one more, read in the index order of each event table; late rows
    (kept by receipt) are found by their own clock. Comes back in ascending order."""
    table, stream = (
        ("market.quote_events", "quote") if feed.kind == "pre" else ("market.trade_reports", "trade")
    )
    at = "distributed_ns" if feed.kind == "pre" else "coalesce(published_ns, executed_ns)"
    p = {"feed": feed.id, "stream": stream, "start": start, "end": end, "batch": r.batch}
    p |= {"start_ns": _ns(start), "end_ns": _ns(end), "limit": limit + 1, "series": series}
    where = "feed_id = %(feed)s AND batch_id <= %(batch)s AND " + COUNTED
    if series is not None:
        where += " AND series_id = %(series)s"
    if currency is not None and feed.kind == "post":
        where += f" AND coalesce({CURRENCY.format(unit='price_unit')}, '') = %(currency)s"
        p["currency"] = currency
    before = cursor is not None and cursor.before
    past = ""
    if cursor is not None and cursor.key is not None:
        past = f" AND (t, file_version_id, line) {'<' if before else '>'} (%(at)s, %(fv)s, %(line)s)"
        p |= {"at": cursor.key.at, "fv": cursor.key.file_version, "line": cursor.key.line}
    order = "t DESC, file_version_id DESC, line DESC" if before else "t, file_version_id, line"
    sql = f"""SELECT x.t AS at, x.file_version_id, x.line, x.raw_line, f.header
                FROM ((SELECT * FROM (SELECT chunk_time AS t, file_version_id, line, raw_line FROM {table}
                                       WHERE {where} AND chunk_time >= %(start)s AND chunk_time < %(end)s) m
                        WHERE true{past} ORDER BY {order} LIMIT %(limit)s)
                      UNION ALL
                      (SELECT * FROM (SELECT market.floor_micros({at}) AS t, file_version_id, line, raw_line
                                        FROM market.late_events
                                       WHERE stream = %(stream)s AND {where}
                                         AND {at} >= %(start_ns)s AND {at} < %(end_ns)s) l
                        WHERE true{past} ORDER BY {order} LIMIT %(limit)s)
                      ORDER BY {order} LIMIT %(limit)s) x
                JOIN ingestion.file_versions f USING (file_version_id)
               ORDER BY x.t, x.file_version_id, x.line"""
    return sql, p


def _evicted(r: Read, start: datetime, end: datetime) -> bool:
    """Whether an eviction in force dropped a UTC day the window touches."""
    first = (start.date() - date(1970, 1, 1)).days
    last = ((end - timedelta(microseconds=1)).date() - date(1970, 1, 1)).days
    return (
        r.conn.execute(
            "SELECT 1 FROM ingestion.evictions WHERE restored_ns IS NULL AND day BETWEEN %s AND %s LIMIT 1",
            [first, last],
        ).fetchone()
        is not None
    )


def rows(
    r: Read,
    feed: Feed,
    start: datetime,
    end: datetime,
    series: int | None,
    limit: int,
    cursor: Cursor | None = None,
    currency: str | None = None,
) -> dict:
    """The lines as published, one page in order, each with the header of its file version, as
    markets_core.queries.rows gives them; `total` counts the window's rows as published (for
    trades in one currency, from the rows themselves). Raises Evicted for a window whose rows went
    to the archive."""
    if end > start and _evicted(r, start, end):
        raise Evicted("this day's rows were evicted from the store; the archive holds them")
    p = {"feed": feed.id, "start": start, "end": end, "series": series}
    if currency is not None and feed.kind == "post":
        sql, cp = _rows_sql(r, feed, start, end, series, currency, None, 0)
        total = r.conn.execute(
            f"SELECT count(*) AS n FROM ({sql.replace('LIMIT %(limit)s', '')}) c", cp
        ).fetchone()["n"]
    else:
        column = "quotes" if feed.kind == "pre" else "reports"
        total = r.conn.execute(
            f"SELECT coalesce(sum({column}), 0)::bigint AS n FROM serving_v2.series_minute"
            " WHERE feed_id = %(feed)s AND minute >= %(start)s AND minute < %(end)s"
            + (" AND series_id = %(series)s" if series is not None else ""),
            p,
        ).fetchone()["n"]

    sql, sp = _rows_sql(r, feed, start, end, series, currency, cursor, limit)
    lines = r.conn.execute(sql, sp).fetchall()
    before = cursor is not None and cursor.before
    further = len(lines) > limit
    if further:
        lines = lines[1:] if before else lines[:-1]
    first = last = None
    if lines:
        first = RowKey(lines[0]["at"], lines[0]["file_version_id"], lines[0]["line"])
        last = RowKey(lines[-1]["at"], lines[-1]["file_version_id"], lines[-1]["line"])

    def any_past(c: Cursor) -> bool:
        s, ap = _rows_sql(r, feed, start, end, series, currency, c, 0)
        return r.conn.execute(s, ap).fetchone() is not None

    if before:
        has_prev = further
        has_next = cursor.key is not None and last is not None and any_past(Cursor(False, last))
    else:
        has_next = further
        has_prev = cursor is not None and first is not None and any_past(Cursor(True, first))
    parts: list[dict] = []
    for row in lines:
        if not parts or parts[-1]["columns"] != row["header"]:
            parts.append({"columns": row["header"], "rows": []})
        parts[-1]["rows"].append(queries._cells(row["raw_line"], len(row["header"])))
    return {
        "total": total,
        "parts": parts,
        "next": cursor_token(Cursor(False, last)) if has_next else None,
        "prev": cursor_token(Cursor(True, first)) if has_prev else None,
        "last": cursor_token(LAST),
        "revision": r.revision,
    }
