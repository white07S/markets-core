"""Publish closed days to the archive, verify the release, then advance the release head B.

A release holds the event rows of batches B+1 … U, where U is the last batch committed before
the current UTC day began and not after the projection head Q. Its rows go to Parquet, one file
per table and UTC day, uploaded under `archive/data/` and verified like originals (HEAD: length,
then the store's SHA-256 or else the ETag as the MD5, and `x-amz-meta-sha256`). One DuckLake
snapshot then lists the files, tagged with the release. Only when every day and series of the
snapshot has the same rows and digest as PostgreSQL does B move to U, from the B read before.
A snapshot that fails verification stays the newest release and is verified again by every
later run, so no newer release is published over it.

The catalog is copied under `archive/catalog/<release>/` for the release B names, before
another is published, and for each new one; `--restore-catalog` loads the newest copy of a
release that checks out into an empty schema.
"""

import argparse
import hashlib
import json
import logging
import resource
import shutil
from dataclasses import dataclass
from datetime import UTC, date, datetime, time
from pathlib import Path

import duckdb
import psycopg
from botocore.exceptions import BotoCoreError, ClientError
from psycopg import sql

from markets_core import lake, logs
from markets_core.s3 import Bucket, file_digests
from markets_core.settings import ArchiveSettings, Settings, load_or_exit

log = logging.getLogger("markets_core.archive")

# Held by any job that scans history, so that two never run at once.
HEAVY_JOB_LOCK = "markets-core:heavy-job"
CATALOG_PREFIX = "archive/catalog/"


class Refused(Exception):
    """The run stopped without moving B, for the reason given."""


@dataclass(frozen=True)
class Release:
    first: int
    last: int

    @property
    def id(self) -> str:
        """Deterministic: the same batches always make the same release id."""
        return f"{self.first:012d}-{self.last:012d}"


def run(settings: Settings, now: datetime) -> Release | None:
    """One nightly run: finish a release left unverified, publish the next, back up the catalog.
    Returns the release published, if any."""
    archive, s3 = settings.archive, settings.s3
    if archive is None or s3 is None:
        raise Refused("configure [archive] and [s3] to publish the archive")
    bucket = Bucket(s3)
    with psycopg.connect(archive.database_url, autocommit=True) as pg:
        locked = pg.execute("SELECT pg_try_advisory_lock(hashtextextended(%s, 0))", [HEAVY_JOB_LOCK])
        if not locked.fetchone()[0]:
            raise Refused("another heavy job holds the lock; run again when it has finished")
        con = lake.connect(archive, s3)
        try:
            lake.create_tables(con)
            current = _recover(pg, con, bucket)
            # The release B names is backed up before another is published: restoring that
            # backup is how a later release that fails verification is undone.
            if current:
                _backup(pg, bucket, archive, current, now)
            release = _next(pg, now)
            if release:
                _publish(pg, con, bucket, archive.work_dir, release, now)
                _backup(pg, bucket, archive, release, now)
        finally:
            con.close()
    return release


def _heads(pg: psycopg.Connection) -> tuple[int, int]:
    row = pg.execute("SELECT coalesce(verified, 0), coalesce(projected, 0) FROM ingestion.heads").fetchone()
    if row is None:
        raise Refused("ingestion.heads has no row: apply the store's migrations first")
    return row[0], row[1]


def _recover(pg: psycopg.Connection, con: duckdb.DuckDBPyConnection, bucket: Bucket) -> Release | None:
    """The release B names. A newer release in the catalog was committed but never pointed to
    (a crash after the commit, or a failed verification): verify it again and point to it."""
    verified, _ = _heads(pg)
    latest = lake.latest_release(con)
    if latest is None:
        if verified:
            raise Refused(f"B is batch {verified}, but the catalog holds no release; restore its backup")
        return None
    snapshot, info = latest
    release = Release(info["first"], info["last"])
    if release.last == verified:
        return release
    if release.first != verified + 1:
        raise Refused(
            f"the catalog's newest release {release.id} does not follow B (batch {verified});"
            " restore the catalog backup of the release B names"
        )
    log.info("release %s was committed but not verified: verifying it again", release.id)
    _verify(pg, con, bucket, snapshot, info)
    _point(pg, verified, release)
    return release


def _next(pg: psycopg.Connection, now: datetime) -> Release | None:
    """Batches B+1 … U: every batch up to U was committed before today (UTC) and is projected."""
    verified, projected = _heads(pg)
    midnight = datetime.combine(now.astimezone(UTC).date(), time(), UTC)
    cutoff_ns = int((midnight - datetime(1970, 1, 1, tzinfo=UTC)).total_seconds()) * 1_000_000_000
    open_from = pg.execute(
        "SELECT min(batch_id) FROM ingestion.batches WHERE batch_id > %s AND committed_ns >= %s",
        [verified, cutoff_ns],
    ).fetchone()
    last = projected if open_from is None or open_from[0] is None else min(projected, open_from[0] - 1)
    return Release(verified + 1, last) if last > verified else None


def _bounds(pg: psycopg.Connection, table: lake.Table, release: Release) -> tuple[datetime, datetime] | None:
    """The range of the table's partition clock that can hold the release's rows, so that only
    those chunks are read."""
    params = [release.first, release.last]
    if table.stream:
        row = pg.execute(
            "SELECT market.floor_micros(min(first_ns)), market.floor_micros(max(last_ns))"
            " FROM ingestion.affected_ranges WHERE batch_id BETWEEN %s AND %s AND stream = %s",
            [*params, table.stream],
        ).fetchone()
    else:
        row = pg.execute(
            "SELECT market.floor_micros(min(v.received_ns)), market.floor_micros(max(v.received_ns))"
            " FROM ingestion.batches b JOIN ingestion.file_versions v USING (file_version_id)"
            " WHERE b.batch_id BETWEEN %s AND %s",
            params,
        ).fetchone()
    return None if row is None or row[0] is None else (row[0], row[1])


def _days(pg: psycopg.Connection, table: lake.Table, release: Release) -> list[int]:
    """The UTC days (since 1970-01-01) on which the table holds rows of the release."""
    bounds = _bounds(pg, table, release)
    if bounds is None:
        return []
    rows = pg.execute(
        f"SELECT DISTINCT {lake.POSTGRES_DAY} FROM market.{table.name}"
        " WHERE batch_id BETWEEN %s AND %s AND chunk_time BETWEEN %s AND %s ORDER BY 1",
        [release.first, release.last, *bounds],
    ).fetchall()
    return [row[0] for row in rows]


def _expected(pg: psycopg.Connection, table: lake.Table, release: Release, day: int) -> dict:
    start, end = lake.day_bounds(day)
    rows = pg.execute(
        lake.postgres_digest_query(table),
        {"first": release.first, "last": release.last, "start": start, "end": end},
    ).fetchall()
    return {series: (n, int(digest)) for series, n, digest in rows}


def _total(pg: psycopg.Connection, table: lake.Table, release: Release) -> int:
    """The release's rows in the table, counted without dividing them into days, so that a
    wrong day boundary cannot drop rows from both sides of the comparison."""
    bounds = _bounds(pg, table, release)
    if bounds is None:
        return 0
    row = pg.execute(
        f"SELECT count(*) FROM market.{table.name}"
        " WHERE batch_id BETWEEN %s AND %s AND chunk_time BETWEEN %s AND %s",
        [release.first, release.last, *bounds],
    ).fetchone()
    return row[0] if row else 0


def _day(day: int) -> str:
    return datetime.fromtimestamp(day * 86400, UTC).date().isoformat()


def _day_number(iso: str) -> int:
    return (date.fromisoformat(iso) - date(1970, 1, 1)).days


def _publish(
    pg: psycopg.Connection,
    con: duckdb.DuckDBPyConnection,
    bucket: Bucket,
    work: Path,
    release: Release,
    now: datetime,
) -> None:
    folder = work / "releases"
    shutil.rmtree(folder, ignore_errors=True)  # what an interrupted run left
    files = []
    for table in lake.TABLES:
        for day in _days(pg, table, release):
            path = folder / table.name / f"{_day(day)}.parquet"
            path.parent.mkdir(parents=True, exist_ok=True)
            rows = lake.export(con, table, release.first, release.last, day, path)
            sha256, md5 = file_digests(path)
            # Named by content: a retry that writes other bytes never meets its earlier object.
            key = f"{lake.DATA_PREFIX}{table.name}/{_day(day)}/{release.id}-{sha256[:16]}.parquet"
            size = path.stat().st_size
            bucket.upload(key, path, sha256, size, put_at=now)
            files.append(
                {"table": table.name, "day": _day(day), "key": key, "rows": rows}
                | {"bytes": size, "sha256": sha256, "md5": md5}
            )
            log.info("release %s: uploaded %s (%d rows)", release.id, key, rows)
    info = {"release": release.id, "first": release.first, "last": release.last, "files": files}
    urls = [(f["table"], f"s3://{bucket.name}/{f['key']}") for f in files]
    try:
        snapshot = lake.commit(con, urls, release.id, info)
    except lake.LakeError as error:
        raise Refused(f"release {release.id} was not committed: {error}") from error
    _verify(pg, con, bucket, snapshot, info)
    _point(pg, release.first - 1, release)
    shutil.rmtree(folder, ignore_errors=True)


def _verify(
    pg: psycopg.Connection, con: duckdb.DuckDBPyConnection, bucket: Bucket, snapshot: int, info: dict
) -> None:
    """Every object as uploaded, then every UTC day and series of every table with the same
    rows and digest in the snapshot as in PostgreSQL. Raises Refused on the first difference."""
    release = Release(info["first"], info["last"])
    for f in info["files"]:
        try:
            bucket.verify(f["key"], f["sha256"], f["bytes"], f["md5"], legacy=False)
        except (OSError, BotoCoreError, ClientError) as error:
            raise Refused(f"release {release.id} failed verification: {error}") from error
    for table in lake.TABLES:
        # One day at a time, so memory holds one day's series. A day with a file but no rows in
        # the store is compared too.
        filed = {f["day"] for f in info["files"] if f["table"] == table.name}
        days = set(_days(pg, table, release)) | {_day_number(day) for day in filed}
        total = 0
        for day in sorted(days):
            expected = _expected(pg, table, release, day)
            total += sum(n for n, _ in expected.values())
            try:
                found = lake.digests(con, table, snapshot, release.first, release.last, day)
            except duckdb.Error as error:
                raise Refused(f"release {release.id} failed verification: {table.name}: {error}") from error
            differ = sorted(k for k in expected.keys() | found.keys() if expected.get(k) != found.get(k))
            if differ:
                raise Refused(
                    f"release {release.id} failed verification: {table.name} differs from the store"
                    f" on {_day(day)} for {len(differ)} series ({', '.join(map(str, differ[:5]))})"
                )
        # The days compared above hold every row of the release, in the lake and in the store.
        rows, stored = (
            lake.rows(con, table, snapshot, release.first, release.last),
            _total(pg, table, release),
        )
        if not rows == total == stored:
            raise Refused(
                f"release {release.id} failed verification: {table.name} holds {rows} rows, the store"
                f" {stored}, the days compared {total}"
            )
    log.info("release %s verified: snapshot %d, %d files", release.id, snapshot, len(info["files"]))


def _point(pg: psycopg.Connection, previous: int, release: Release) -> None:
    moved = pg.execute(
        "UPDATE ingestion.heads SET verified = %s WHERE coalesce(verified, 0) = %s RETURNING 1",
        [release.last, previous],
    ).fetchone()
    if moved is None:
        raise Refused(
            f"B moved from batch {previous} during the run; release {release.id} was not pointed to"
        )
    log.info("B is batch %d (release %s)", release.last, release.id)


def _catalog_tables(cur: psycopg.Cursor, schema: str) -> list[tuple[str, list[tuple[str, str]]]]:
    rows = cur.execute(
        "SELECT c.relname, a.attname, format_type(a.atttypid, a.atttypmod)"
        " FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace"
        " JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped"
        " WHERE n.nspname = %s AND c.relkind = 'r' ORDER BY c.relname, a.attnum",
        [schema],
    ).fetchall()
    tables: dict[str, list[tuple[str, str]]] = {}
    for table, column, kind in rows:
        tables.setdefault(table, []).append((column, kind))
    return list(tables.items())


def _backup(
    pg: psycopg.Connection, bucket: Bucket, archive: ArchiveSettings, release: Release, now: datetime
) -> None:
    """Copy every table of the catalog, columns and rows, from one snapshot of the database, to
    a folder of its own under the release, manifest last. A release is backed up when one of its
    manifests checks out with every file it lists; a damaged attempt is left and a new one made."""
    if _backups(bucket, release.id):
        return
    prefix = f"{CATALOG_PREFIX}{release.id}/{now.astimezone(UTC):%Y%m%dT%H%M%S%fZ}/"
    folder = archive.work_dir / "catalog"
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir(parents=True)
    tables = []
    with pg.transaction(), pg.cursor() as cur:
        cur.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        for name, columns in _catalog_tables(cur, archive.catalog_schema):
            path = folder / f"{name}.copy"
            query = sql.SQL("COPY {}.{} TO STDOUT").format(
                sql.Identifier(archive.catalog_schema), sql.Identifier(name)
            )
            with path.open("wb") as out, cur.copy(query) as copy:
                for chunk in copy:
                    out.write(chunk)
            tables.append({"name": name, "columns": columns, "path": path})
    entries = []
    for table in tables:
        path = table.pop("path")
        sha256, md5 = file_digests(path)
        key = f"{prefix}{table['name']}.copy"
        bucket.upload(key, path, sha256, path.stat().st_size, put_at=now)
        entries.append(table | {"key": key, "bytes": path.stat().st_size, "sha256": sha256, "md5": md5})
    manifest = folder / "manifest.json"
    manifest.write_text(json.dumps({"release": release.id, "tables": entries}, indent=1, sort_keys=True))
    sha256, _ = file_digests(manifest)
    bucket.upload(f"{prefix}manifest.json", manifest, sha256, manifest.stat().st_size, put_at=now)
    shutil.rmtree(folder)
    log.info("catalog backed up for release %s: %d tables, under %s", release.id, len(entries), prefix)


def _backups(bucket: Bucket, release_id: str) -> list[dict]:
    """The release's backups whose manifest and files check out, newest first."""
    found = []
    keys = bucket.keys_under(f"{CATALOG_PREFIX}{release_id}/")
    for key in sorted((k for k in keys if k.endswith("/manifest.json")), reverse=True):
        try:
            found.append(_checked_manifest(bucket, key, release_id))
        except (OSError, ValueError, KeyError, BotoCoreError, ClientError) as error:
            log.warning("catalog backup %s does not check out: %s", key, error)
    return found


def _checked_manifest(bucket: Bucket, key: str, release_id: str) -> dict:
    """The manifest at `key`, if its bytes are those its upload recorded (x-amz-meta-sha256,
    length, ETag) and every file it lists is in the bucket as listed."""
    data = bucket.read(key)
    bucket.verify(
        key, hashlib.sha256(data).hexdigest(), len(data), hashlib.md5(data).hexdigest(), legacy=False
    )
    manifest = json.loads(data)
    if manifest["release"] != release_id:
        raise ValueError(f"names release {manifest['release']}")
    for table in manifest["tables"]:
        bucket.verify(table["key"], table["sha256"], table["bytes"], table["md5"], legacy=False)
    return manifest


def restore_catalog(settings: Settings, release_id: str) -> None:
    """Load the newest backup of a release that checks out into `archive.catalog_schema`, which
    must not hold any table. Every file is checked against the SHA-256 its manifest records."""
    archive, s3 = settings.archive, settings.s3
    if archive is None or s3 is None:
        raise Refused("configure [archive] and [s3] to restore the catalog")
    bucket = Bucket(s3)
    backups = _backups(bucket, release_id)
    if not backups:
        raise Refused(f"no catalog backup of release {release_id} checks out")
    manifest = backups[0]
    with psycopg.connect(archive.database_url) as pg, pg.cursor() as cur:
        schema = sql.Identifier(archive.catalog_schema)
        if _catalog_tables(cur, archive.catalog_schema):
            raise Refused(f"schema {archive.catalog_schema} already holds tables; restore into an empty one")
        cur.execute(sql.SQL("CREATE SCHEMA IF NOT EXISTS {}").format(schema))
        for table in manifest["tables"]:
            data = bucket.read(table["key"])
            if hashlib.sha256(data).hexdigest() != table["sha256"]:
                raise Refused(f"{table['key']}: SHA-256 differs from the manifest")
            name = sql.Identifier(table["name"])
            columns = sql.SQL(", ").join(
                sql.SQL("{} {}").format(sql.Identifier(column), sql.SQL(kind))
                for column, kind in table["columns"]
            )
            cur.execute(sql.SQL("CREATE TABLE {}.{} ({})").format(schema, name, columns))
            with cur.copy(sql.SQL("COPY {}.{} FROM STDIN").format(schema, name)) as copy:
                copy.write(data)
    log.info("catalog of release %s restored into schema %s", release_id, archive.catalog_schema)


def limit_memory(archive: ArchiveSettings) -> None:
    """Bound the process's data memory: DuckDB's own limit does not cover every allocation. The
    soft limit is the bound; the hard one stays, so a test can restore it."""
    limit = archive.process_memory_mib * 1024 * 1024
    _, hard = resource.getrlimit(resource.RLIMIT_DATA)
    resource.setrlimit(
        resource.RLIMIT_DATA, (limit if hard == resource.RLIM_INFINITY else min(limit, hard), hard)
    )


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Publish closed days to the archive, verify the release and advance B."
    )
    action = parser.add_mutually_exclusive_group()
    action.add_argument(
        "--install-extensions",
        action="store_true",
        help="download the DuckDB extensions the archive loads, once, and exit",
    )
    action.add_argument(
        "--restore-catalog", metavar="RELEASE", help="load a release's catalog backup into an empty schema"
    )
    args = parser.parse_args()
    if args.install_extensions:
        lake.install_extensions()
        return
    settings = load_or_exit()
    logs.setup(settings.secrets())
    if settings.archive is None or settings.s3 is None:
        parser.error("configure [archive] and [s3] to publish the archive")
    limit_memory(settings.archive)
    try:
        if args.restore_catalog:
            restore_catalog(settings, args.restore_catalog)
            return
        release = run(settings, datetime.now(UTC))
    except Refused as error:
        log.error("%s", error)
        raise SystemExit(1) from None
    except (OSError, BotoCoreError, ClientError, psycopg.Error, duckdb.Error, lake.LakeError) as error:
        # Nothing was pointed to: the next run starts the release again.
        log.error("the run stopped, B unchanged; the next run tries again: %s", error)
        raise SystemExit(1) from None
    print(f"published release {release.id}" if release else "no closed batches to publish")
