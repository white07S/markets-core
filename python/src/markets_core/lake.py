"""The archive's DuckDB side: the event tables of the store as Parquet, the DuckLake catalog in
PostgreSQL that lists those files, and the digest of their rows.

DuckDB runs with the threads and memory of `[archive]`. It never installs an extension by
itself: `markets-archive --install-extensions` does that once (the image does it when built), so
a nightly run neither downloads code nor depends on the network for it.
"""

import json
from collections.abc import Iterable
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from pathlib import Path
from urllib.parse import urlsplit

import duckdb

from markets_core.settings import ArchiveSettings, S3Settings

EXTENSIONS = ("ducklake", "postgres", "httpfs")
AUTHOR = "markets-archive"
# Under the bucket's archive/ prefix: data/ for Parquet, catalog/ for backups of the catalog.
DATA_PREFIX = "archive/data/"


class LakeError(Exception):
    """DuckDB or the catalog refused, for the reason given (never with a connection string)."""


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
    partitioned by receipt, bounded by their file versions' `received_ns` instead. `clock` is
    the original nanosecond clock that leads the store's replay order (market-store README)."""

    name: str
    columns: tuple[Column, ...]
    stream: str | None
    clock: str

    def replay_order(self, source_sequence: str = "source_sequence") -> str:
        """The store's replay order: original clock, source sequence (nulls first), file version
        and line. `chunk_time` is in microseconds and cannot order events within one."""
        return f"{self.clock}, {source_sequence} NULLS FIRST, file_version_id, line"


TABLES = (
    Table("quote_events", _EVENT + _QUOTE, "quote", "distributed_ns"),
    Table("trade_reports", _EVENT + _TRADE, "trade", "coalesce(published_ns, executed_ns)"),
    Table("late_events", _EVENT + _QUOTE + _TRADE + _columns("stream:text"), None, "received_ns"),
)

# A UTC day as the number of days since 1970-01-01.
POSTGRES_DAY = "floor(extract(epoch FROM chunk_time) / 86400)::bigint"


def _row_hash(texts: Iterable[str], hex_prefix: str, to_int: str) -> str:
    # NULL is written \N, fields are separated by the unit separator; the first 60 bits of the
    # MD5 of that line are summed per group, so the order rows are read in does not matter.
    line = " || chr(31) || ".join(f"coalesce({t}, '\\N')" for t in texts)
    return to_int.format(f"'{hex_prefix}' || substr(md5({line}), 1, 15)")


def day_bounds(day: int) -> tuple[datetime, datetime]:
    """UTC day `day` (since 1970-01-01) as [start, end). Fixed instants: PostgreSQL adds
    `interval '1 day'` in the session's time zone, which across a change to or from daylight
    saving time is not 24 hours."""
    start = datetime(1970, 1, 1, tzinfo=UTC) + timedelta(days=day)
    return start, start + timedelta(days=1)


def postgres_digest_query(table: Table) -> str:
    """Rows and their digest per series, for batches %(first)s to %(last)s with the partition
    clock in [%(start)s, %(end)s)."""
    digest = _row_hash((c.postgres_text() for c in table.columns), "x", "({})::bit(60)::bigint")
    return (
        f"SELECT series_id, count(*) AS n, sum({digest}) AS digest FROM market.{table.name}"
        " WHERE batch_id BETWEEN %(first)s AND %(last)s AND chunk_time >= %(start)s AND chunk_time < %(end)s"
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
        _attach(
            con, "the store", f"ATTACH {_literal(settings.database_url)} AS store (TYPE postgres, READ_ONLY)"
        )
        _attach(
            con,
            "the catalog",
            f"ATTACH {_literal('ducklake:postgres:' + settings.database_url)} AS lake"
            f" (DATA_PATH {_literal(f's3://{s3.bucket}/{DATA_PREFIX}')},"
            f" METADATA_SCHEMA {_literal(settings.catalog_schema)},"
            # The row each release adds to lake.releases stays in the catalog, not in a file.
            " DATA_INLINING_ROW_LIMIT 10)",
        )
    except BaseException:
        con.close()
        raise
    return con


def _attach(con: duckdb.DuckDBPyConnection, what: str, statement: str) -> None:
    """DuckDB quotes the connection string, password and all, in an attach error, in a form the
    logs cannot recognise (escaped by libpq); say what failed, never DuckDB's message."""
    try:
        con.execute(statement)
    except duckdb.Error as error:
        raise LakeError(
            f"cannot attach {what} through DuckDB ({type(error).__name__}); check that PostgreSQL"
            " is reachable with archive.url (else database.url) and its password"
        ) from None


def create_tables(con: duckdb.DuckDBPyConnection) -> None:
    for table in TABLES:
        columns = ", ".join(f"{c.name} {c.duckdb_type()}" for c in table.columns)
        con.execute(f"CREATE TABLE IF NOT EXISTS lake.{table.name} ({columns})")
    con.execute(
        "CREATE TABLE IF NOT EXISTS lake.releases (release VARCHAR, first_batch BIGINT, last_batch BIGINT)"
    )
    # The last batch of the newest release: every release commit moves it from the value its
    # publisher read, which fences out a publisher that lost the heavy-job lock (see commit).
    con.execute("CREATE TABLE IF NOT EXISTS lake.release_head (last_batch BIGINT)")
    if con.execute("SELECT count(*) FROM lake.release_head").fetchone() == (0,):
        con.execute("INSERT INTO lake.release_head VALUES (0)")


def export(con: duckdb.DuckDBPyConnection, table: Table, first: int, last: int, day: int, path: Path) -> int:
    """Write one UTC day of the table's rows from batches `first` to `last` to a Parquet file, in
    replay order, and return the number of rows."""
    columns = ", ".join(c.postgres_select() for c in table.columns)
    start, end = (f"timestamptz '{t.isoformat()}'" for t in day_bounds(day))
    query = (
        f"SELECT {columns} FROM market.{table.name}"
        f" WHERE batch_id BETWEEN {int(first)} AND {int(last)} AND chunk_time >= {start} AND chunk_time < {end}"
        f" ORDER BY {table.replay_order()}"
    )
    write_parquet(con, f"SELECT * FROM postgres_query('store', {_literal(query)})", path)
    rows = con.execute(f"SELECT count(*) FROM read_parquet({_literal(str(path))})").fetchone()
    return rows[0] if rows else 0


def write_parquet(con: duckdb.DuckDBPyConnection, select: str, path: Path) -> None:
    """Write the rows of `select` to a Parquet file as the archive holds them. A reader of the
    archive (market-archive) is tested against files this writes."""
    con.execute(f"COPY ({select}) TO {_literal(str(path))} (FORMAT parquet, COMPRESSION zstd)")


def commit(con: duckdb.DuckDBPyConnection, files: Iterable[tuple[str, str]], release: str, info: dict) -> int:
    """Add the uploaded files (table, s3:// URL) and the release's row in `lake.releases` to the
    catalog in one snapshot tagged with the release, and return the snapshot's id. The row makes
    a snapshot even for a release without event rows.

    The same snapshot moves `lake.release_head` from the batch before the release to its last.
    A publisher whose lock's session died may still reach this point after another took the
    lock and published: it finds the head moved and commits nothing, and if both commit at once
    DuckLake refuses the second as a conflict."""
    con.execute("BEGIN")
    try:
        moved = con.execute(
            "UPDATE lake.release_head SET last_batch = ? WHERE last_batch = ?",
            [info["last"], info["first"] - 1],
        ).fetchone()
        if moved != (1,):
            raise LakeError(f"another publisher has moved the catalog past batch {info['first'] - 1}")
        for table, url in files:
            con.execute("CALL ducklake_add_data_files('lake', ?, ?)", [table, url])
        con.execute("INSERT INTO lake.releases VALUES (?, ?, ?)", [release, info["first"], info["last"]])
        con.execute(
            "CALL lake.set_commit_message(?, ?, extra_info => ?)",
            [AUTHOR, f"release {release}", json.dumps(info, sort_keys=True)],
        )
        try:
            con.execute("COMMIT")
        except duckdb.TransactionException as error:
            raise LakeError(
                f"another publisher committed to the catalog at the same time: {error}"
            ) from error
    except BaseException:
        _rollback(con)
        raise
    snapshot = latest_release(con)
    if snapshot is None or snapshot[1].get("release") != release:
        raise RuntimeError(f"release {release} committed but not found in the catalog's snapshots")
    return snapshot[0]


def _rollback(con: duckdb.DuckDBPyConnection) -> None:
    try:
        con.execute("ROLLBACK")
    except duckdb.TransactionException:
        pass  # a failed COMMIT has already ended the transaction


def releases(con: duckdb.DuckDBPyConnection) -> list[tuple[int, dict]]:
    """Every release this program committed, oldest first: its snapshot and what it records."""
    rows = con.execute(
        "SELECT snapshot_id, commit_extra_info FROM lake.snapshots() WHERE author = ? ORDER BY snapshot_id",
        [AUTHOR],
    ).fetchall()
    return [(row[0], json.loads(row[1])) for row in rows]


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
        " WHERE batch_id BETWEEN ? AND ? AND chunk_time >= ? AND chunk_time < ? GROUP BY 1",
        [snapshot, first, last, *day_bounds(day)],
    ).fetchall()
    return {series: (n, int(total)) for series, n, total in rows}


def file_digests(
    con: duckdb.DuckDBPyConnection, table: Table, path: str, first: int, last: int, day: int
) -> tuple[int, dict[int, tuple[int, int]]]:
    """All rows of one Parquet file of the table, and those of batches `first` to `last` on one
    UTC day per series with their digest, as `digests` and `postgres_digest_query` take it."""
    digest = _row_hash((c.duckdb_text() for c in table.columns), "0x", "({})::BIGINT")
    total = con.execute("SELECT count(*) FROM read_parquet(?)", [path]).fetchone()
    rows = con.execute(
        f"SELECT series_id, count(*), sum({digest}) FROM read_parquet(?)"
        " WHERE batch_id BETWEEN ? AND ? AND chunk_time >= ? AND chunk_time < ? GROUP BY 1",
        [path, first, last, *day_bounds(day)],
    ).fetchall()
    return (total[0] if total else 0), {series: (n, int(sum_)) for series, n, sum_ in rows}


def rows(con: duckdb.DuckDBPyConnection, table: Table, snapshot: int, first: int, last: int) -> int:
    """All rows of batches `first` to `last` in the catalog's snapshot."""
    row = con.execute(
        f"SELECT count(*) FROM lake.{table.name} AT (VERSION => ?) WHERE batch_id BETWEEN ? AND ?",
        [snapshot, first, last],
    ).fetchone()
    return row[0] if row else 0


def out_of_order(con: duckdb.DuckDBPyConnection, table: Table, url: str) -> int:
    """Rows of a Parquet file that are not where the store's replay order puts them. The source
    sequence is text in the file (it can exceed a BIGINT) and is compared as a number."""
    order = table.replay_order("source_sequence::HUGEINT")
    row = con.execute(
        "SELECT count(*) FROM (SELECT file_row_number,"
        f" row_number() OVER (ORDER BY {order}) - 1 AS place"
        " FROM read_parquet(?, file_row_number = true)) WHERE place <> file_row_number",
        [url],
    ).fetchone()
    return row[0] if row else 0
