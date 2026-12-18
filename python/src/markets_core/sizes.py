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
    WHERE oid IN ('files'::regclass, 'instruments'::regclass,
                  'schema_version'::regclass, 'aggregate_definitions'::regclass)
)
SELECT name, data_bytes + index_bytes AS total_bytes, data_bytes - toast_bytes AS table_bytes,
       index_bytes, toast_bytes,
       CASE WHEN name = 'files' THEN (SELECT count(DISTINCT day) FROM files) END AS days_held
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
SELECT to_char(c.range_start AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day, c.chunk_name,
       c.is_compressed AS compressed, s.total_bytes, s.table_bytes, s.index_bytes, s.toast_bytes,
       stats.before_compression_total_bytes AS before_bytes,
       stats.after_compression_total_bytes AS after_bytes
FROM chunks_detailed_size(%s::regclass) s
JOIN timescaledb_information.chunks c USING (chunk_schema, chunk_name)
JOIN chunk_columnstore_stats(%s::regclass) stats USING (chunk_schema, chunk_name)
ORDER BY c.range_start
"""

_SAMPLE = sql.SQL("""
SELECT count(*) AS sample_rows,
       sum(pg_column_size(sample.raw))::float8 / sum(pg_column_size(sample)) AS raw_share_estimate
FROM (SELECT * FROM {} LIMIT 1000) sample
""")

_BYTES = ("total_bytes", "table_bytes", "index_bytes", "toast_bytes")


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
            chunks = cur.execute(_CHUNKS, [name, name]).fetchall()
            row["chunks"] = chunks
            row["days_held"] = len({c["day"] for c in chunks})
            row["compressed_chunks"] = sum(c["compressed"] for c in chunks)
            row["uncompressed_chunks"] = len(chunks) - row["compressed_chunks"]
            for key in ("before_bytes", "after_bytes"):
                row[key] = sum(c[key] for c in chunks if c[key] is not None)
            row.update(cur.execute(_SAMPLE.format(sql.Identifier(name))).fetchone())

    for row in tables.values():
        if source := row.get("source"):
            row["days_held"] = tables[source]["days_held"]
        days = row["days_held"]
        row["per_day"] = {key: row[key] / days for key in _BYTES} if days else None
    return tables


def print_tables(tables: dict[str, dict]) -> None:
    def sizes(row):
        return " ".join(f"{row[key]:>14,.0f}" for key in _BYTES)

    headings = " ".join(f"{key:>14}" for key in _BYTES)
    print(f"{'Table or aggregate':<24} {'Days':>5} {headings}")
    for name, row in tables.items():
        days = row["days_held"]
        print(f"{name:<24} {days if days is not None else '-':>5} {sizes(row)}")
        if row["per_day"]:
            print(f"{'  average per day':<30} {sizes(row['per_day'])}")

    for name, row in tables.items():
        if "chunks" not in row:
            continue
        share = row["raw_share_estimate"]
        estimate = f"{share:.1%}" if share is not None else "-"
        print(
            f"\n{name}  {row['compressed_chunks']} compressed  {row['uncompressed_chunks']} uncompressed"
            f"  {row['before_bytes']:,} bytes before  {row['after_bytes']:,} after"
        )
        print(f"raw share estimate  {estimate} of row bytes ({row['sample_rows']:,} rows sampled)")
        if row["chunks"]:
            print(f"{'Day (UTC)':<11} {'Compressed':<10} {headings} {'Before':>14} {'After':>14}")
        for chunk in row["chunks"]:
            state = "yes" if chunk["compressed"] else "no"
            stats = [
                f"{n:,}" if n is not None else "-" for n in (chunk["before_bytes"], chunk["after_bytes"])
            ]
            print(f"{chunk['day']:<11} {state:<10} {sizes(chunk)} {stats[0]:>14} {stats[1]:>14}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    args = parser.parse_args()
    with db.connect(load_or_exit().database_url) as conn:
        tables = report(conn)
    if args.json:
        print(json.dumps(tables))
    else:
        print_tables(tables)


if __name__ == "__main__":
    main()
