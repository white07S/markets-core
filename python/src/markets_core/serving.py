"""The serving summaries: small tables that whole-day reads use instead of the rows (sql/schema.sql,
schema `serving`). This module is their only writer.

- `serving.feed_minute`: per feed and minute, the rows whose time falls in it, and whether the
  minute's file was taken in with lines or with only its header (the day's coverage).
- `serving.quotes_day`: per feed, UTC day and instrument, the quotes; the last quote's prices.
- `serving.trades_day`: per feed, UTC day, instrument, venue and currency, the trades, with VWAP's
  parts over priced trades and open and close from priced trades.

A day is the UTC day of a row's time (a quote's `ts`, a trade's publication), not the file's.

Each file adds its rows to them in the transaction that takes it in (`add`), so a file is in the
summaries exactly when its rows are in the tables. `rebuild` recomputes one day from the rows;
`markets-rebuild DAY...` runs it. Both run the same statements (a rebuild into emptied rows), so a
summary built file by file equals one built at once, up to the order floats were added in. Ties in
time are broken by file name and line, so open, close and the last quote do not depend on the order
files arrive in. Retention (`apply_retention`) drops whole days of rows and their summaries in one
transaction.
"""

import argparse
import logging
from datetime import UTC, date, datetime, time, timedelta
from time import monotonic

import psycopg
from psycopg.rows import tuple_row

from markets_core import db, logs
from markets_core.settings import load_or_exit

log = logging.getLogger("markets_core.serving")

# Advisory locks per UTC day, (LOCK, days since 2000-01-01): a file takes those of the days its rows
# and its minute fall in, shared; a rebuild takes its day's alone. So a file committed during a
# rebuild of its day is neither lost nor counted twice, and files of other days do not wait.
LOCK = 0x5345_5256  # "SERV"
EPOCH = date(2000, 1, 1)


def _lock(cur: psycopg.Cursor | psycopg.Connection, days: list[date], shared: bool) -> None:
    how = "pg_advisory_xact_lock_shared" if shared else "pg_advisory_xact_lock"
    for d in sorted(set(days)):
        cur.execute(f"SELECT {how}(%s, %s)", [LOCK, (d - EPOCH).days])


# Whether a file published lines: some were taken in, or some were rejected (counted in problems).
FILE_LINES = "bool_or(rows > 0 OR problems IS NOT NULL)"


def _upsert(table: str, columns: list[str], key: list[str], select: str, merge: dict[str, str]) -> str:
    """INSERT the rows of `select` into `columns`, in key order so that concurrent writers lock rows
    in the same order, merging into an existing row as `merge` says (old row `t`, new `excluded`)."""
    sets = ", ".join(f"{c} = {e}" for c, e in merge.items())
    return (
        f"INSERT INTO serving.{table} AS t ({', '.join(columns)}) {select} ORDER BY {', '.join(key)}"
        f" ON CONFLICT ({', '.join(key)}) DO UPDATE SET {sets}"
    )


def _add(column: str) -> str:
    """A sum that stays NULL until something is added, as sum() does."""
    return f"coalesce(t.{column} + excluded.{column}, t.{column}, excluded.{column})"


def _pick(columns: list[str], newer: str) -> dict[str, str]:
    """Take the new row's `columns` when the point they come from, the first three of them (time,
    file, line), is earlier (`newer` '<') or later ('>') than the old row's."""
    at, file, line = columns[:3]
    point = f"({{r}}.{at}, {{r}}.{file}, {{r}}.{line})"
    cond = (
        f"excluded.{at} IS NOT NULL AND (t.{at} IS NULL OR"
        f" {point.format(r='excluded')} {newer} {point.format(r='t')})"
    )
    return {c: f"CASE WHEN {cond} THEN excluded.{c} ELSE t.{c} END" for c in columns}


def _first(value: str, order: str, only: str = "") -> str:
    where = f" FILTER (WHERE {only})" if only else ""
    return f"(array_agg({value} ORDER BY {order}){where})[1]"


def _event_minutes(source: str, at: str) -> str:
    return f"SELECT feed, time_bucket(INTERVAL '1 minute', {at}), count(*), NULL::boolean FROM {source} GROUP BY 1, 2"


def _file_minutes(where: str) -> str:
    return (
        f"SELECT feed, (day + minute) AT TIME ZONE 'UTC', 0, {FILE_LINES} FROM files"
        f" WHERE {where} AND minute IS NOT NULL GROUP BY 1, 2"
    )


def _minutes(parts: list[str]) -> str:
    """One statement for all of feed_minute, so that its rows are locked in one order."""
    union = " UNION ALL ".join(parts)
    return _upsert(
        "feed_minute",
        ["feed", "minute", "events", "file_lines"],
        ["feed", "minute"],
        f"SELECT feed, minute, sum(events)::bigint, bool_or(file_lines)"
        f" FROM ({union}) AS m (feed, minute, events, file_lines) GROUP BY 1, 2",
        {
            "events": "t.events + excluded.events",
            "file_lines": "coalesce(t.file_lines OR excluded.file_lines, t.file_lines, excluded.file_lines)",
        },
    )


def _quotes(source: str) -> str:
    last = "ts DESC, file DESC, line DESC"
    select = f"""SELECT feed, (ts AT TIME ZONE 'UTC')::date AS day, isin, count(*), min(ts), max(ts),
        {_first("file", last)}, {_first("line", last)},
        {_first("bid", last)}, {_first("bid_size", last)}, {_first("offer", last)}, {_first("offer_size", last)}
        FROM {source} GROUP BY 1, 2, 3"""
    picked = ["last_at", "last_file", "last_line", "bid", "bid_size", "offer", "offer_size"]
    return _upsert(
        "quotes_day",
        ["feed", "day", "isin", "updates", "first_at", *picked],
        ["feed", "day", "isin"],
        select,
        {"updates": "t.updates + excluded.updates", "first_at": "least(t.first_at, excluded.first_at)"}
        | _pick(picked, ">"),
    )


def _trades(source: str) -> str:
    priced = "price IS NOT NULL"
    first, last = "published, file, line", "published DESC, file DESC, line DESC"
    select = f"""SELECT feed, (published AT TIME ZONE 'UTC')::date AS day, isin, venue, currency,
        count(*), sum(qty), sum(notional), sum(price * qty), sum(qty) FILTER (WHERE {priced}),
        min(published), max(published), max(price), min(price),
        min(published) FILTER (WHERE {priced}), {_first("file", first, priced)},
        {_first("line", first, priced)}, {_first("price", first, priced)},
        max(published) FILTER (WHERE {priced}), {_first("file", last, priced)},
        {_first("line", last, priced)}, {_first("price", last, priced)}
        FROM {source} GROUP BY 1, 2, 3, 4, 5"""
    opened = ["priced_first_at", "open_file", "open_line", "open"]
    closed = ["priced_last_at", "close_file", "close_line", "close"]
    key = ["feed", "day", "isin", "venue", "currency"]
    sums = ["qty", "notional", "price_qty", "priced_qty"]
    return _upsert(
        "trades_day",
        [*key, "trades", *sums, "first_at", "last_at", "high", "low", *opened, *closed],
        key,
        select,
        {
            "trades": "t.trades + excluded.trades",
            **{c: _add(c) for c in sums},
            "first_at": "least(t.first_at, excluded.first_at)",
            "last_at": "greatest(t.last_at, excluded.last_at)",
            "high": "greatest(t.high, excluded.high)",
            "low": "least(t.low, excluded.low)",
        }
        | _pick(opened, "<")
        | _pick(closed, ">"),
    )


def add(cur: psycopg.Cursor, table: str, batch: str, feed: str, name: str) -> None:
    """Adds one file to the summaries, inside the transaction that takes it in: its rows, already
    copied into the temporary table `batch` (shaped like `table`, quotes or trades), and its minute.
    Rows are locked table by table, each in key order, so concurrent files cannot deadlock."""
    at = "ts" if table == "quotes" else "published"
    days = cur.execute(
        f"SELECT DISTINCT ({at} AT TIME ZONE 'UTC')::date FROM {batch}"
        " UNION SELECT day FROM files WHERE feed = %s AND name = %s",
        [feed, name],
    ).fetchall()
    _lock(cur, [d for (d,) in days], shared=True)
    cur.execute(_minutes([_event_minutes(batch, at), _file_minutes("feed = %s AND name = %s")]), [feed, name])
    cur.execute(_quotes(batch) if table == "quotes" else _trades(batch))


def rebuild(conn: psycopg.Connection, day: date) -> None:
    """Recomputes one UTC day of every feed from the rows and the files held, in one transaction.
    Files of other days do not wait for it."""
    start = datetime.combine(day, time(0), UTC)
    p = {"start": start, "end": start + timedelta(days=1), "day": day}
    quotes = "(SELECT * FROM quotes WHERE ts >= %(start)s AND ts < %(end)s) AS src"
    trades = "(SELECT * FROM trades WHERE published >= %(start)s AND published < %(end)s) AS src"
    with conn.transaction():
        _lock(conn, [day], shared=False)
        conn.execute("DELETE FROM serving.feed_minute WHERE minute >= %(start)s AND minute < %(end)s", p)
        conn.execute("DELETE FROM serving.quotes_day WHERE day = %(day)s", p)
        conn.execute("DELETE FROM serving.trades_day WHERE day = %(day)s", p)
        minutes = [
            _event_minutes(quotes, "ts"),
            _event_minutes(trades, "published"),
            _file_minutes("day = %(day)s"),
        ]
        conn.execute(_minutes(minutes), p)
        conn.execute(_quotes(quotes), p)
        conn.execute(_trades(trades), p)


def rebuild_all(conn: psycopg.Connection) -> None:
    """Rebuilds every day held: each day with files, and each day a chunk of quotes or trades
    spans. One transaction per day."""
    days = conn.cursor(row_factory=tuple_row).execute(
        """SELECT day FROM files
           UNION
           SELECT d::date FROM timescaledb_information.chunks c,
               generate_series((c.range_start AT TIME ZONE 'UTC')::date::timestamp,
                               ((c.range_end - INTERVAL '1 microsecond') AT TIME ZONE 'UTC')::date::timestamp,
                               INTERVAL '1 day') d
           WHERE c.hypertable_schema = current_schema() AND c.hypertable_name IN ('quotes', 'trades')
           ORDER BY 1"""
    )
    for (d,) in days.fetchall():
        began = monotonic()
        rebuild(conn, d)
        log.info("serving summaries of %s rebuilt in %.1f s", d, monotonic() - began)


def apply_retention(conn: psycopg.Connection, days: int | None) -> None:
    """Replaces the job that drops whole days of rows with their summaries (sql/schema.sql,
    serving.drop_old_days) with one for `days`, or with none. Run inside the caller's transaction."""
    conn.execute(
        "SELECT delete_job(job_id) FROM timescaledb_information.jobs"
        " WHERE proc_schema = 'serving' AND proc_name = 'drop_old_days'"
    )
    if days is not None:
        conn.execute(
            "SELECT add_job('serving.drop_old_days', INTERVAL '1 day',"
            " config => jsonb_build_object('days', %s::integer))",
            [days],
        )


def main() -> None:
    parser = argparse.ArgumentParser(
        prog="markets-rebuild", description="Recompute the serving summaries of UTC days from the rows held."
    )
    parser.add_argument("days", nargs="+", type=date.fromisoformat, metavar="YYYY-MM-DD")
    args = parser.parse_args()
    settings = load_or_exit()
    logs.setup(settings.secrets())
    with db.connect(settings.database_url) as conn:
        for d in args.days:
            rebuild(conn, d)
            log.info("serving summaries of %s rebuilt", d)


if __name__ == "__main__":
    main()
