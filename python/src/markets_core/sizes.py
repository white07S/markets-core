"""Disk use of the markets tables, continuous aggregates and daily event chunks."""

import argparse
import json
import sys
from datetime import date

import psycopg
from psycopg import sql
from psycopg.rows import dict_row

from markets_core import db, migrate
from markets_core.settings import load_or_exit

# PostgreSQL includes TOAST (and its index) in pg_table_size. Separate it so
# ordinary tables have the same three disjoint parts as hypertable_detailed_size.
_TABLES = """
WITH ordinary AS (
    SELECT relname AS name, pg_table_size(oid) AS data_bytes, pg_indexes_size(oid) AS index_bytes,
           coalesce(pg_total_relation_size(nullif(reltoastrelid, 0::oid)), 0) AS toast_bytes
    FROM pg_class
    WHERE oid IN ('files'::regclass, 'file_days'::regclass, 'file_versions'::regclass,
                  'unloaded_originals'::regclass,
                  'instruments'::regclass,
                  'schema_version'::regclass, 'aggregate_definitions'::regclass)
)
SELECT name, data_bytes + index_bytes AS total_bytes, data_bytes - toast_bytes AS table_bytes,
       index_bytes, toast_bytes,
       CASE WHEN name IN ('files', 'file_days') THEN (SELECT count(DISTINCT day) FROM files) END AS days_held
FROM ordinary
ORDER BY name
"""

# The view name resolves to its materialization in hypertable_detailed_size.
_TIMESERIES = """
SELECT t.name, a.hypertable_name AS source, s.total_bytes, s.table_bytes, s.index_bytes, s.toast_bytes
FROM unnest(%s::text[]) AS t(name)
JOIN pg_class r ON r.oid = t.name::regclass
JOIN pg_namespace n ON n.oid = r.relnamespace
CROSS JOIN LATERAL hypertable_detailed_size(r.oid) s
LEFT JOIN timescaledb_information.continuous_aggregates a
    ON a.view_name = r.relname AND a.view_schema = n.nspname
ORDER BY t.name
"""

_CHUNKS = """
SELECT to_char(c.range_start AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day, c.chunk_schema, c.chunk_name,
       c.range_start = date_trunc('day', c.range_start, 'UTC')
           AND c.range_end - c.range_start = interval '24 hours' AS daily,
       c.is_compressed AS compressed, s.total_bytes, s.table_bytes, s.index_bytes, s.toast_bytes,
       stats.before_compression_total_bytes AS before_bytes,
       stats.after_compression_total_bytes AS after_bytes
FROM chunks_detailed_size(%s::regclass) s
JOIN timescaledb_information.chunks c USING (chunk_schema, chunk_name)
JOIN chunk_columnstore_stats(%s::regclass) stats USING (chunk_schema, chunk_name)
ORDER BY c.range_start
"""

# Where a chunk's rows are stored now. TimescaleDB's public views do not name a chunk's
# compressed relation, so this reads its catalog (as of TimescaleDB 2.32). No row: the chunk is
# gone.
_STORED = """
SELECT n.nspname AS compressed_schema, r.relname AS compressed_name
FROM _timescaledb_catalog.chunk c
LEFT JOIN _timescaledb_catalog.compression_settings s ON s.relid = c.relid
LEFT JOIN pg_class r ON r.oid = s.compress_relid
LEFT JOIN pg_namespace n ON n.oid = r.relnamespace
WHERE c.relid = to_regclass(format('%%I.%%I', %s::text, %s::text))
"""

# A compressed chunk is read as stored, nothing decompressed: its compressed relation (one row
# per batch of up to 1,000 rows, `raw` as one compressed value, `_ts_meta_count` the rows in the
# batch), plus the rows written to the chunk since it was compressed, which TimescaleDB leaves in
# the chunk itself and reads without decompressing only through `FROM ONLY`.
_MEASURE_COMPRESSED = sql.SQL("""
SELECT coalesce(sum(rows), 0)::bigint AS rows_measured, coalesce(sum(raw), 0)::bigint AS raw_bytes,
       coalesce(sum(bytes), 0)::bigint AS row_bytes
FROM (
    SELECT sum(t._ts_meta_count) AS rows, sum(pg_column_size(t.raw)) AS raw, sum(pg_column_size(t)) AS bytes
    FROM {compressed} t
    UNION ALL
    SELECT count(*), sum(pg_column_size(t.raw)), sum(pg_column_size(t))
    FROM ONLY {chunk} t
) parts
""")

# Not `FROM ONLY` here: should the chunk be compressed after it was looked up, this still counts
# every row, decompressing them.
_MEASURE_ROWS = sql.SQL("""
SELECT count(*) AS rows_measured,
       coalesce(sum(pg_column_size(t.raw)), 0) AS raw_bytes, coalesce(sum(pg_column_size(t)), 0) AS row_bytes
FROM {chunk} t
""")

_BYTES = ("total_bytes", "table_bytes", "index_bytes", "toast_bytes")
_MEASURED = ("rows_measured", "raw_bytes", "row_bytes")
_METHOD = (
    "sum(pg_column_size(raw)) / sum(pg_column_size(row)) over the rows as stored: compressed chunks "
    "in their compressed form plus any rows added since, other chunks row by row"
)


def _raw_share(row: dict) -> None:
    row["raw_share"] = row["raw_bytes"] / row["row_bytes"] if row["row_bytes"] else None


def _measure(cur: psycopg.Cursor, chunk: dict) -> dict | None:
    """Measure one chunk in its own statement, so its read lock is held only that long. None if the
    chunk was dropped since it was listed (a retention job may run meanwhile)."""
    for _ in range(2):
        stored = cur.execute(_STORED, [chunk["chunk_schema"], chunk["chunk_name"]]).fetchone()
        if stored is None:
            return None
        chunk_name = sql.Identifier(chunk["chunk_schema"], chunk["chunk_name"])
        if stored["compressed_name"] is not None:
            measured = "compressed"
            compressed = sql.Identifier(stored["compressed_schema"], stored["compressed_name"])
            query = _MEASURE_COMPRESSED.format(compressed=compressed, chunk=chunk_name)
        else:
            measured, query = "rows", _MEASURE_ROWS.format(chunk=chunk_name)
        try:
            result = cur.execute(query).fetchone()
        except psycopg.errors.UndefinedTable:
            continue  # dropped, compressed or decompressed between the two statements: look again
        return {**result, "measured": measured}
    raise RuntimeError(f"chunk {chunk['chunk_name']} kept changing while it was measured; run again")


def report(conn: psycopg.Connection, since: date | None = None, until: date | None = None) -> dict[str, dict]:
    """Sizes of every table and aggregate. For quotes and trades, also their daily chunks and the
    share of stored row bytes held by `raw`, both for the UTC days from `since` to `until`
    inclusive (unset: no bound). Sizes, days held and compression totals cover the whole table."""

    def selected(chunk: dict) -> bool:
        day = date.fromisoformat(chunk["day"])
        return (since is None or day >= since) and (until is None or day <= until)

    with conn.cursor(row_factory=dict_row) as cur:
        tables = {r.pop("name"): r for r in cur.execute(_TABLES)}
        series = cur.execute(_TIMESERIES, [list(migrate.RETAINED)]).fetchall()
        for row in series:
            name = row.pop("name")
            tables[name] = row
            if row["source"] is not None:
                continue
            chunks = cur.execute(_CHUNKS, [name, name]).fetchall()
            for chunk in chunks:
                if not chunk.pop("daily"):
                    raise ValueError(f"{name} chunk {chunk['chunk_name']} must span one UTC day")
            row["days_held"] = len({c["day"] for c in chunks})
            row["compressed_chunks"] = sum(c["compressed"] for c in chunks)
            row["uncompressed_chunks"] = len(chunks) - row["compressed_chunks"]
            for key in ("before_bytes", "after_bytes"):
                values = [c[key] for c in chunks if c[key] is not None]
                row[key] = sum(values) if values else None

            listed = []
            for chunk in filter(selected, chunks):
                measured = _measure(cur, chunk)
                if measured is None:
                    continue
                del chunk["chunk_schema"]
                chunk.update(measured)
                _raw_share(chunk)
                listed.append(chunk)
            row["chunks"] = listed
            # The table's totals are the sums of the chunks listed, no more and no less.
            for key in _MEASURED:
                row[key] = sum(c[key] for c in listed)
            _raw_share(row)

    for row in tables.values():
        if source := row.get("source"):
            row["days_held"] = tables[source]["days_held"]
        days = row["days_held"]
        row["per_day"] = {key: row[key] / days for key in _BYTES} if days else None
    return tables


def print_tables(tables: dict[str, dict], measured_days: str = "every day") -> None:
    def sizes(row):
        return " ".join(f"{row[key]:>14,.0f}" for key in _BYTES)

    def amount(n):
        return f"{n:,}" if n is not None else "-"

    def share(row):
        value = row["raw_share"]
        return f"{value:.1%}" if value is not None else "-"

    headings = " ".join(f"{key:>14}" for key in _BYTES)
    print(f"{'Table or aggregate':<24} {'Days':>5} {headings}")
    for name, row in tables.items():
        days = row["days_held"]
        print(f"{name:<24} {days if days is not None else '-':>5} {sizes(row)}")
        if row["per_day"]:
            print(f"{'  average per day':<30} {sizes(row['per_day'])}")

    print("Daily averages for aggregates use source days, even if refresh lags.")
    print(f"Days listed and measured: {measured_days}. Raw share is {_METHOD}.")
    print("It cannot predict on-disk savings.")
    for name, row in tables.items():
        if "chunks" not in row:
            continue
        print(
            f"\n{name}  {row['compressed_chunks']} compressed  {row['uncompressed_chunks']} uncompressed"
            f"  {amount(row['before_bytes'])} bytes before  {amount(row['after_bytes'])} after"
            f" (compressed chunks only)  raw share {share(row)} ({row['rows_measured']:,} rows)"
        )
        if row["chunks"]:
            print(
                f"{'Day (UTC)':<11} {'Compressed':<10} {headings} {'Before':>14} {'After':>14}"
                f" {'Measured':>10}  Raw share"
            )
        for chunk in row["chunks"]:
            state = "yes" if chunk["compressed"] else "no"
            print(
                f"{chunk['day']:<11} {state:<10} {sizes(chunk)}"
                f" {amount(chunk['before_bytes']):>14} {amount(chunk['after_bytes']):>14}"
                f" {chunk['measured']:>10} {share(chunk):>10}"
            )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    days = parser.add_mutually_exclusive_group()
    days.add_argument(
        "--since",
        type=date.fromisoformat,
        metavar="YYYY-MM-DD",
        help="list and measure the UTC days from this one",
    )
    days.add_argument(
        "--day", type=date.fromisoformat, metavar="YYYY-MM-DD", help="list and measure only this UTC day"
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=300,
        metavar="SECONDS",
        help="stop any one statement after this long; 0 for no limit (default: %(default)s)",
    )
    args = parser.parse_args()
    if args.timeout < 0:
        parser.error("--timeout must be 0 or more seconds")
    with db.connect(load_or_exit().database_url) as conn:
        # Each chunk is read in its own statement, so this bounds the read of one day, and how
        # long a retention or compression job may wait for that read's lock.
        conn.execute("SELECT set_config('statement_timeout', %s, false)", [f"{args.timeout}s"])
        try:
            tables = report(conn, since=args.since or args.day, until=args.day)
        except ValueError as e:
            parser.error(str(e))
        except psycopg.errors.QueryCanceled:
            sys.exit(
                f"markets-sizes: a statement ran longer than --timeout {args.timeout}; measure fewer days"
                " with --day or --since, or allow longer"
            )
    if args.json:
        print(json.dumps(tables))
    else:
        scope = f"on {args.day}" if args.day else f"from {args.since}" if args.since else "every day"
        print_tables(tables, scope)


if __name__ == "__main__":
    main()
