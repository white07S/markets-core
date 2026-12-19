"""The serving summaries: small tables that whole-day reads use instead of the rows (sql/schema.sql,
schema `serving`). This module is their only writer.

- `serving.feed_minute`: per feed and minute, the rows whose time falls in it, and whether the
  minute's file was taken in with lines or with only its header (the day's coverage).
- `serving.quotes_day`: per feed, UTC day and instrument, the quotes; the last quote's prices.
- `serving.trades_day`: per feed, UTC day, instrument, venue and currency, the trades, with VWAP's
  parts over priced trades and open and close from priced trades.

A day is the UTC day of a row's time (a quote's `ts`, a trade's publication), not the file's.

Each file adds its rows to them in the transaction that takes it in (`publish`), so a file is in
the summaries exactly when its rows are in the tables. `rebuild` recomputes one day from the rows;
`markets-rebuild DAY...` runs it. Both run the same statements (a rebuild, in the procedure
serving.rebuild_day, into emptied rows), so a summary built file by file equals one built at once,
up to the order floats were added in. Ties in time are broken by file name and line, so open,
close and the last quote do not depend on the order files arrive in. Retention (the job
serving.drop_old_days, `apply_retention`) drops whole days of rows and sums every day before the
cut-off again from the rows left, in one transaction. Chunks go to the columnstore through this
module too (the job serving.compress_old_chunks, `schedule_compression`), under the same locks, so
retention and compression never change chunks at the same time.
"""

import argparse
import logging
from datetime import date
from time import monotonic

import psycopg
from psycopg.rows import tuple_row

from markets_core import db, logs
from markets_core.settings import load_or_exit

log = logging.getLogger("markets_core.serving")

# Advisory locks. Per UTC day, (LOCK, days since EPOCH): a file takes those of the days its rows and
# its minute fall in, shared; a rebuild takes its day's alone (after LOCK shared, see `rebuild`). So a file committed during a rebuild
# of its day is neither lost nor counted twice, and files of other days do not wait. And LOCK on
# its own: every file takes it shared, the retention job alone, so no file lands while expired
# days are dropped and summed again. Each is taken before the file's rows go into the hypertable.
# The compression job takes them as a file does, but its chunk's days alone, one chunk per
# transaction: TimescaleDB's drop_chunks and compression deadlock when they run together, and a
# file landing in a chunk being compressed waits for it.
LOCK = 0x5345_5256  # "SERV"
EPOCH = date(2000, 1, 1)
# Chunks of rows go to the columnstore once they end this long ago.
COMPRESS_AFTER = "1 day"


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


def publish(cur: psycopg.Cursor, table: str, batch: str, feed: str, name: str) -> None:
    """Moves one file's rows from the temporary table `batch` (shaped like `table`, quotes or
    trades) into `table` and adds them and the file's minute to the summaries, inside the
    transaction that takes the file in. The locks come first (see LOCK); then rows are locked
    table by table, each in key order, so concurrent files cannot deadlock."""
    at = "ts" if table == "quotes" else "published"
    cur.execute("SELECT pg_advisory_xact_lock_shared(%s)", [LOCK])
    days = cur.execute(
        f"SELECT DISTINCT ({at} AT TIME ZONE 'UTC')::date FROM {batch}"
        " UNION SELECT day FROM files WHERE feed = %s AND name = %s",
        [feed, name],
    ).fetchall()
    _lock(cur, [d for (d,) in days], shared=True)
    cur.execute(f"INSERT INTO {table} SELECT * FROM {batch}")
    cur.execute(_minutes([_event_minutes(batch, at), _file_minutes("feed = %s AND name = %s")]), [feed, name])
    cur.execute(_quotes(batch) if table == "quotes" else _trades(batch))


def _procedures() -> list[str]:
    """serving.rebuild_day(day), the retention job serving.drop_old_days and the compression job
    serving.compress_old_chunks, as SQL. They hold the statements above, so a rebuild in Python,
    at an upgrade or by the retention job is the same."""
    quotes = "(SELECT * FROM quotes WHERE ts >= day_start AND ts < day_end) AS src"
    trades = "(SELECT * FROM trades WHERE published >= day_start AND published < day_end) AS src"
    rebuild = [
        f"PERFORM pg_advisory_xact_lock({LOCK}, the_day - DATE '{EPOCH}')",
        "DELETE FROM serving.feed_minute WHERE minute >= day_start AND minute < day_end",
        "DELETE FROM serving.quotes_day WHERE day = the_day",
        "DELETE FROM serving.trades_day WHERE day = the_day",
        _minutes(
            [
                _event_minutes(quotes, "ts"),
                _event_minutes(trades, "published"),
                _file_minutes("day = the_day"),
            ]
        ),
        _quotes(quotes),
        _trades(trades),
    ]
    body = ";\n    ".join(rebuild)
    return [
        f"""CREATE OR REPLACE PROCEDURE serving.rebuild_day(the_day date) LANGUAGE plpgsql AS $body$
DECLARE
    day_start timestamptz := the_day::timestamp AT TIME ZONE 'UTC';
    day_end   timestamptz := (the_day + 1)::timestamp AT TIME ZONE 'UTC';
BEGIN
    {body};
END
$body$""",
        # Whole UTC days older than config.days lose their rows (chunks wholly before the cut-off),
        # and every day before the cut-off that still has summaries is summed again from the rows
        # left: none for a dropped day, all of them for a day a longer chunk still holds. A minute's
        # file state stays, as the files table does.
        f"""CREATE OR REPLACE PROCEDURE serving.drop_old_days(job_id integer, config jsonb)
LANGUAGE plpgsql AS $body$
DECLARE
    cut    date        := (now() AT TIME ZONE 'UTC')::date - (config ->> 'days')::integer;
    cut_at timestamptz := cut::timestamp AT TIME ZONE 'UTC';
    d      date;
BEGIN
    PERFORM pg_advisory_xact_lock({LOCK});
    PERFORM drop_chunks('quotes', older_than => cut_at);
    PERFORM drop_chunks('trades', older_than => cut_at);
    FOR d IN
        SELECT day FROM serving.quotes_day WHERE day < cut
        UNION SELECT day FROM serving.trades_day WHERE day < cut
        UNION SELECT (minute AT TIME ZONE 'UTC')::date FROM serving.feed_minute
              WHERE minute < cut_at AND events > 0
        ORDER BY 1
    LOOP
        CALL serving.rebuild_day(d);
    END LOOP;
END
$body$""",
        # Every chunk of quotes and trades that ended config.after ago goes to the columnstore (a
        # chunk that took rows since is compressed again, one left unchanged is not rewritten:
        # recompress stays off), one per transaction, under the locks
        # a file takes but with the chunk's days alone (see LOCK). A chunk retention dropped
        # while the job waited is passed over.
        f"""CREATE OR REPLACE PROCEDURE serving.compress_old_chunks(job_id integer, config jsonb)
LANGUAGE plpgsql AS $body$
DECLARE
    c record;
    d date;
BEGIN
    FOR c IN
        SELECT format('%I.%I', chunk_schema, chunk_name) AS chunk, range_start, range_end
        FROM timescaledb_information.chunks
        WHERE format('%I.%I', hypertable_schema, hypertable_name)::regclass IN ('quotes'::regclass, 'trades'::regclass)
          AND range_end <= now() - (config ->> 'after')::interval
        ORDER BY range_start, hypertable_name
    LOOP
        PERFORM pg_advisory_xact_lock_shared({LOCK});
        FOR d IN
            SELECT generate_series((c.range_start AT TIME ZONE 'UTC')::date::timestamp,
                                   ((c.range_end - INTERVAL '1 microsecond') AT TIME ZONE 'UTC')::date::timestamp,
                                   INTERVAL '1 day')::date
            ORDER BY 1
        LOOP
            PERFORM pg_advisory_xact_lock({LOCK}, d - DATE '{EPOCH}');
        END LOOP;
        IF to_regclass(c.chunk) IS NOT NULL THEN
            CALL convert_to_columnstore(c.chunk::regclass, if_not_columnstore => true);
        END IF;
        COMMIT;
    END LOOP;
END
$body$""",
    ]


def install(conn: psycopg.Connection) -> None:
    """Creates or replaces the procedures (`_procedures`); markets-migrate runs it."""
    for statement in _procedures():
        conn.execute(statement)


def rebuild(conn: psycopg.Connection, day: date) -> None:
    """Recomputes one UTC day of every feed from the rows and the files held, in one transaction.
    Files of other days do not wait for it. LOCK comes first, shared, as for a file: retention holds
    it while it drops chunks and then takes the days' locks, so a rebuild holding its day's lock
    and reading a chunk retention dropped would deadlock with it."""
    with conn.transaction():
        conn.execute("SELECT pg_advisory_xact_lock_shared(%s)", [LOCK])
        conn.execute("CALL serving.rebuild_day(%s)", [day])


_CHUNK_DAYS = """SELECT d::date FROM timescaledb_information.chunks c,
    generate_series((c.range_start AT TIME ZONE 'UTC')::date::timestamp,
                    ((c.range_end - INTERVAL '1 microsecond') AT TIME ZONE 'UTC')::date::timestamp,
                    INTERVAL '1 day') d
    WHERE c.hypertable_schema = current_schema() AND c.hypertable_name IN ('quotes', 'trades')"""


def chunk_days(conn: psycopg.Connection) -> list[date]:
    """Every UTC day a chunk of quotes or trades spans, in order: the days that can hold rows."""
    days = conn.cursor(row_factory=tuple_row).execute(
        f"SELECT DISTINCT d FROM ({_CHUNK_DAYS}) AS days (d) ORDER BY 1"
    )
    return [d for (d,) in days]


def rebuild_all(conn: psycopg.Connection) -> None:
    """Rebuilds every day held: each day with files, each day a chunk of quotes or trades spans,
    and each day that has summaries. One transaction per day. The last is for summaries whose rows
    are gone: during an upgrade from before version 4 an older version's retention policy, still
    running, can drop the chunk of a day a file added summaries to (a trade published past the
    midnight after its file's day), leaving that day with neither files nor a chunk."""
    days = conn.cursor(row_factory=tuple_row).execute(
        f"""SELECT day FROM files UNION {_CHUNK_DAYS}
            UNION SELECT day FROM serving.quotes_day UNION SELECT day FROM serving.trades_day
            UNION SELECT DISTINCT (minute AT TIME ZONE 'UTC')::date FROM serving.feed_minute
            ORDER BY 1"""
    )
    days = [d for (d,) in days]
    began = monotonic()
    for i, d in enumerate(days, start=1):
        rebuild(conn, d)
        log.info(
            "serving summaries of %s rebuilt: day %d of %d, %.1f s so far",
            d,
            i,
            len(days),
            monotonic() - began,
        )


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


def schedule_compression(conn: psycopg.Connection) -> None:
    """Adds the job serving.compress_old_chunks (`_procedures`), every 12 hours, unless it is
    there. It stands in for TimescaleDB's columnstore policy, which takes none of LOCK."""
    conn.execute(
        "SELECT add_job('serving.compress_old_chunks', INTERVAL '12 hours',"
        " config => jsonb_build_object('after', %s::text))"
        " WHERE NOT EXISTS (SELECT FROM timescaledb_information.jobs"
        " WHERE proc_schema = 'serving' AND proc_name = 'compress_old_chunks')",
        [COMPRESS_AFTER],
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
