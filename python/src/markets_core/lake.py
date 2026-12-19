"""The archive's DuckDB side: the event tables of the store as Parquet, the DuckLake catalog in
PostgreSQL that lists those files, and the digest of their rows.

DuckDB runs with the threads and memory of `[archive]`. It never installs an extension by
itself: `markets-archive --install-extensions` does that once (the image does it when built), so
a nightly run neither downloads code nor depends on the network for it.
"""

import json
from collections.abc import Iterable
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urlsplit

import duckdb

from markets_core.settings import ArchiveSettings, S3Settings

EXTENSIONS = ("ducklake", "postgres", "httpfs")
AUTHOR = "markets-archive"
# Under the bucket's archive/ prefix: data/ for Parquet, catalog/ for backups of the catalog.
DATA_PREFIX = "archive/data/"


@dataclass(frozen=True)
class Column:
    """One column, and how each engine writes its value as text for the row digest. The digest
    compares a value as PostgreSQL holds it with the value read back from Parquet, so every kind
    has one text form in both engines."""

    name: str
    kind: str  # "int", "text", "flags", "digest" or "time"

    def duckdb_type(self) -> str:
        types = {
            "int": "BIGINT",
            "text": "VARCHAR",
            "flags": "VARCHAR[]",
            "digest": "BLOB",
            "time": "TIMESTAMPTZ",
        }
        return types[self.kind]

    def postgres_select(self) -> str:
        # Amounts, enums and domains are written as PostgreSQL's text: exact, with their scale.
        cast = {"int": "bigint", "text": "text", "flags": "text[]", "digest": "bytea", "time": "timestamptz"}
        return f"{self.name}::{cast[self.kind]} AS {self.name}"

    def postgres_text(self) -> str:
        return {
            "int": f"{self.name}::text",
            "text": f"{self.name}::text",
            "flags": f"cardinality({self.name})::text || ':' || array_to_string({self.name}, chr(30))",
            "digest": f"encode({self.name}, 'hex')",
            "time": f"(extract(epoch FROM {self.name}) * 1000000)::bigint::text",
        }[self.kind]

    def duckdb_text(self) -> str:
        return {
            "int": f"{self.name}::VARCHAR",
            "text": self.name,
            "flags": f"len({self.name})::VARCHAR || ':' || array_to_string({self.name}, chr(30))",
            "digest": f"lower(hex({self.name}))",
            "time": f"epoch_us({self.name})::VARCHAR",
        }[self.kind]


def _columns(spec: str) -> tuple[Column, ...]:
    return tuple(Column(*item.split(":")) for item in spec.split())


_EVENT = _columns(
    "chunk_time:time batch_id:int feed_id:text series_id:int file_version_id:int line:int raw_line:text"
    " source_sequence:text scheme:text instrument:text received_ns:int distributed_ns:int"
)
_QUOTE = _columns(
    "bid:text bid_unit:text bid_notation:text bid_size:text"
    " offer:text offer_unit:text offer_notation:text offer_size:text"
)
_TRADE = _columns(
    "published_ns:int executed_ns:int execution_mic:text lifecycle:text transaction_id:text flags:flags"
    " price:text price_unit:text notation:text missing_price:text quantity:text notional:text"
    " notional_currency:text line_digest:digest"
)


@dataclass(frozen=True)
class Table:
    """An event table of the store (`market.<name>`), published as `lake.<name>`. `stream` names
    the stream whose `ingestion.affected_ranges` bound its partition clock; late rows are
    partitioned by receipt, bounded by their file versions' `received_ns` instead."""

    name: str
    columns: tuple[Column, ...]
    stream: str | None


TABLES = (
    Table("quote_events", _EVENT + _QUOTE, "quote"),
    Table("trade_reports", _EVENT + _TRADE, "trade"),
    Table("late_events", _EVENT + _QUOTE + _TRADE + _columns("stream:text"), None),
)

# A UTC day as the number of days since 1970-01-01.
POSTGRES_DAY = "floor(extract(epoch FROM chunk_time) / 86400)::bigint"


def _row_hash(texts: Iterable[str], hex_prefix: str, to_int: str) -> str:
    # NULL is written \N, fields are separated by the unit separator; the first 60 bits of the
    # MD5 of that line are summed per group, so the order rows are read in does not matter.
    line = " || chr(31) || ".join(f"coalesce({t}, '\\N')" for t in texts)
    return to_int.format(f"'{hex_prefix}' || substr(md5({line}), 1, 15)")


def _day_range(day: str) -> str:
    """The partition clock within UTC day `day` (an SQL expression for days since 1970-01-01)."""
    return (
        f"chunk_time >= timestamptz 'epoch' + {day} * interval '1 day'"
        f" AND chunk_time < timestamptz 'epoch' + ({day} + 1) * interval '1 day'"
    )


def postgres_digest_query(table: Table) -> str:
    """Rows and their digest per series, for batches %(first)s to %(last)s on UTC day %(day)s."""
    digest = _row_hash((c.postgres_text() for c in table.columns), "x", "({})::bit(60)::bigint")
    return (
        f"SELECT series_id, count(*) AS n, sum({digest}) AS digest FROM market.{table.name}"
        f" WHERE batch_id BETWEEN %(first)s AND %(last)s AND {_day_range('%(day)s::bigint')}"
        " GROUP BY 1"
    )


def install_extensions() -> None:
    con = duckdb.connect()
    for name in EXTENSIONS:
        con.execute(f"INSTALL {name}")
    con.close()


def _literal(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def connect(settings: ArchiveSettings, s3: S3Settings) -> duckdb.DuckDBPyConnection:
    """DuckDB with the store attached read-only as `store` and the catalog as `lake`."""
    spill = settings.work_dir / "duckdb-tmp"
    spill.mkdir(parents=True, exist_ok=True)
    con = duckdb.connect(
        config={
            "threads": settings.duckdb_threads,
            "memory_limit": f"{settings.duckdb_memory_mib}MiB",
            "temp_directory": str(spill),
            "autoinstall_known_extensions": False,
            "autoload_known_extensions": False,
        }
    )
    try:
        for name in EXTENSIONS:
            con.execute(f"LOAD {name}")
        endpoint = urlsplit(s3.endpoint)
        con.execute(
            "CREATE SECRET archive_s3 (TYPE s3, URL_STYLE 'path'"
            f", KEY_ID {_literal(s3.access_key_id)}, SECRET {_literal(s3.secret_access_key)}"
            f", REGION {_literal(s3.region)}, ENDPOINT {_literal(endpoint.netloc)}"
            f", USE_SSL {'true' if endpoint.scheme == 'https' else 'false'})"
        )
        url = _literal(settings.database_url)
        con.execute(f"ATTACH {url} AS store (TYPE postgres, READ_ONLY)")
        con.execute(
            f"ATTACH {_literal('ducklake:postgres:' + settings.database_url)} AS lake"
            f" (DATA_PATH {_literal(f's3://{s3.bucket}/{DATA_PREFIX}')},"
            f" METADATA_SCHEMA {_literal(settings.catalog_schema)},"
            # The row each release adds to lake.releases stays in the catalog, not in a file.
            " DATA_INLINING_ROW_LIMIT 10)"
        )
    except BaseException:
        con.close()
        raise
    return con


def create_tables(con: duckdb.DuckDBPyConnection) -> None:
    for table in TABLES:
        columns = ", ".join(f"{c.name} {c.duckdb_type()}" for c in table.columns)
        con.execute(f"CREATE TABLE IF NOT EXISTS lake.{table.name} ({columns})")
    con.execute(
        "CREATE TABLE IF NOT EXISTS lake.releases (release VARCHAR, first_batch BIGINT, last_batch BIGINT)"
    )


def export(con: duckdb.DuckDBPyConnection, table: Table, first: int, last: int, day: int, path: Path) -> int:
    """Write one UTC day of the table's rows from batches `first` to `last` to a Parquet file, in
    replay order, and return the number of rows."""
    columns = ", ".join(c.postgres_select() for c in table.columns)
    query = (
        f"SELECT {columns} FROM market.{table.name}"
        f" WHERE batch_id BETWEEN {int(first)} AND {int(last)} AND {_day_range(str(int(day)))}"
        " ORDER BY chunk_time, file_version_id, line"
    )
    con.execute(
        f"COPY (SELECT * FROM postgres_query('store', {_literal(query)})) TO {_literal(str(path))}"
        " (FORMAT parquet, COMPRESSION zstd)"
    )
    rows = con.execute(f"SELECT count(*) FROM read_parquet({_literal(str(path))})").fetchone()
    return rows[0] if rows else 0


def commit(con: duckdb.DuckDBPyConnection, files: Iterable[tuple[str, str]], release: str, info: dict) -> int:
    """Add the uploaded files (table, s3:// URL) and the release's row in `lake.releases` to the
    catalog in one snapshot tagged with the release, and return the snapshot's id. The row makes
    a snapshot even for a release without event rows."""
    con.execute("BEGIN")
    try:
        for table, url in files:
            con.execute("CALL ducklake_add_data_files('lake', ?, ?)", [table, url])
        con.execute("INSERT INTO lake.releases VALUES (?, ?, ?)", [release, info["first"], info["last"]])
        con.execute(
            "CALL lake.set_commit_message(?, ?, extra_info => ?)",
            [AUTHOR, f"release {release}", json.dumps(info, sort_keys=True)],
        )
        con.execute("COMMIT")
    except BaseException:
        con.execute("ROLLBACK")
        raise
    snapshot = latest_release(con)
    if snapshot is None or snapshot[1].get("release") != release:
        raise RuntimeError(f"release {release} committed but not found in the catalog's snapshots")
    return snapshot[0]


def latest_release(con: duckdb.DuckDBPyConnection) -> tuple[int, dict] | None:
    """The newest snapshot this program committed, with the release it records."""
    row = con.execute(
        "SELECT snapshot_id, commit_extra_info FROM lake.snapshots()"
        " WHERE author = ? ORDER BY snapshot_id DESC LIMIT 1",
        [AUTHOR],
    ).fetchone()
    return (row[0], json.loads(row[1])) if row else None


def digests(
    con: duckdb.DuckDBPyConnection, table: Table, snapshot: int, first: int, last: int, day: int
) -> dict[int, tuple[int, int]]:
    """Rows and their digest per series on one UTC day, as the catalog's snapshot reads them back."""
    digest = _row_hash((c.duckdb_text() for c in table.columns), "0x", "({})::BIGINT")
    rows = con.execute(
        f"SELECT series_id, count(*), sum({digest}) FROM lake.{table.name} AT (VERSION => ?)"
        " WHERE batch_id BETWEEN ? AND ?"
        " AND chunk_time >= make_timestamptz(?::BIGINT * 86400000000)"
        " AND chunk_time < make_timestamptz((?::BIGINT + 1) * 86400000000) GROUP BY 1",
        [snapshot, first, last, day, day],
    ).fetchall()
    return {series: (n, int(total)) for series, n, total in rows}


def rows(con: duckdb.DuckDBPyConnection, table: Table, snapshot: int, first: int, last: int) -> int:
    """All rows of batches `first` to `last` in the catalog's snapshot."""
    row = con.execute(
        f"SELECT count(*) FROM lake.{table.name} AT (VERSION => ?) WHERE batch_id BETWEEN ? AND ?",
        [snapshot, first, last],
    ).fetchone()
    return row[0] if row else 0
