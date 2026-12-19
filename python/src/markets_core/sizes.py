"""Disk use of the markets tables, continuous aggregates and daily event chunks."""

import argparse
import json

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

# tableoid identifies the source chunk even when TimescaleDB decompresses the
# rows. Measure the hypertable in one pass, including every feed and instrument.
_CHUNKS = sql.SQL("""
WITH measured AS (
    SELECT t.tableoid, count(*) AS sample_rows, sum(pg_column_size(t.raw)) AS raw_bytes,
           sum(pg_column_size(t)) AS row_bytes
    FROM {} t
    GROUP BY ROLLUP (t.tableoid)
)
SELECT to_char(c.range_start AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day, c.chunk_name,
       c.range_start = date_trunc('day', c.range_start, 'UTC')
           AND c.range_end - c.range_start = interval '24 hours' AS daily,
       coalesce(m.sample_rows, 0) AS sample_rows, coalesce(m.raw_bytes, 0) AS raw_bytes,
       coalesce(m.row_bytes, 0) AS row_bytes,
       c.is_compressed AS compressed, s.total_bytes, s.table_bytes, s.index_bytes, s.toast_bytes,
       stats.before_compression_total_bytes AS before_bytes,
       stats.after_compression_total_bytes AS after_bytes
FROM chunks_detailed_size(%s::regclass) s
JOIN timescaledb_information.chunks c USING (chunk_schema, chunk_name)
JOIN chunk_columnstore_stats(%s::regclass) stats USING (chunk_schema, chunk_name)
FULL JOIN measured m ON m.tableoid = format('%%I.%%I', c.chunk_schema, c.chunk_name)::regclass
ORDER BY c.range_start NULLS LAST
""")

_BYTES = ("total_bytes", "table_bytes", "index_bytes", "toast_bytes")
_RAW_METHOD = "full scan of logical row bytes, sum(pg_column_size(t.raw)) / sum(pg_column_size(t))"


def _raw_share(row: dict) -> None:
    row["raw_share_method"] = _RAW_METHOD
    row["raw_share_estimate"] = row["raw_bytes"] / row["row_bytes"] if row["row_bytes"] else None
    row["raw_share_sampling_error"] = 0 if row["sample_rows"] else None


def report(conn: psycopg.Connection) -> dict[str, dict]:
    """Use retained daily chunks for event tables and their aggregates, independent of file history."""
    with conn.cursor(row_factory=dict_row) as cur:
        tables = {r.pop("name"): r for r in cur.execute(_TABLES)}
        series = cur.execute(_TIMESERIES, [list(migrate.RETAINED)]).fetchall()
        for row in series:
            name = row.pop("name")
            tables[name] = row
            if row["source"] is not None:
                continue
            chunks = cur.execute(_CHUNKS.format(sql.Identifier(name)), [name, name]).fetchall()
            # ROLLUP adds one total even for an empty table. Its chunk date is NULL.
            total = chunks.pop()
            for key in ("sample_rows", "raw_bytes", "row_bytes"):
                row[key] = total[key]
            _raw_share(row)
            for chunk in chunks:
                if not chunk.pop("daily"):
                    raise ValueError(f"{name} chunk {chunk['chunk_name']} must span one UTC day")
                _raw_share(chunk)
            row["chunks"] = chunks
            row["days_held"] = len({c["day"] for c in chunks})
            row["compressed_chunks"] = sum(c["compressed"] for c in chunks)
            row["uncompressed_chunks"] = len(chunks) - row["compressed_chunks"]
            for key in ("before_bytes", "after_bytes"):
                values = [c[key] for c in chunks if c[key] is not None]
                row[key] = sum(values) if values else None

    for row in tables.values():
        if source := row.get("source"):
            row["days_held"] = tables[source]["days_held"]
        days = row["days_held"]
        row["per_day"] = {key: row[key] / days for key in _BYTES} if days else None
    return tables


def print_tables(tables: dict[str, dict]) -> None:
    def sizes(row):
        return " ".join(f"{row[key]:>14,.0f}" for key in _BYTES)

    def amount(n):
        return f"{n:,}" if n is not None else "-"

    def share(row):
        value = row["raw_share_estimate"]
        return f"{value:.1%}" if value is not None else "-"

    headings = " ".join(f"{key:>14}" for key in _BYTES)
    print(f"{'Table or aggregate':<24} {'Days':>5} {headings}")
    for name, row in tables.items():
        days = row["days_held"]
        print(f"{name:<24} {days if days is not None else '-':>5} {sizes(row)}")
        if row["per_day"]:
            print(f"{'  average per day':<30} {sizes(row['per_day'])}")

    print("Daily averages for aggregates use source days, even if refresh lags.")
    print(f"Raw share uses a {_RAW_METHOD}.")
    print("Sampling error 0% for populated days. This share cannot predict on-disk savings.")
    for name, row in tables.items():
        if "chunks" not in row:
            continue
        print(
            f"\n{name}  {row['compressed_chunks']} compressed  {row['uncompressed_chunks']} uncompressed"
            f"  {amount(row['before_bytes'])} bytes before  {amount(row['after_bytes'])} after"
            f" (compressed chunks only)  raw share {share(row)} ({row['sample_rows']:,} rows)"
        )
        if row["chunks"]:
            print(f"{'Day (UTC)':<11} {'Compressed':<10} {headings} {'Before':>14} {'After':>14}  Raw share")
        for chunk in row["chunks"]:
            state = "yes" if chunk["compressed"] else "no"
            print(
                f"{chunk['day']:<11} {state:<10} {sizes(chunk)}"
                f" {amount(chunk['before_bytes']):>14} {amount(chunk['after_bytes']):>14} {share(chunk):>10}"
            )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    args = parser.parse_args()
    with db.connect(load_or_exit().database_url) as conn:
        try:
            tables = report(conn)
        except ValueError as e:
            parser.error(str(e))
    if args.json:
        print(json.dumps(tables))
    else:
        print_tables(tables)


if __name__ == "__main__":
    main()
