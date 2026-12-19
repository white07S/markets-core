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

The store records which backup that is (`ingestion.catalog_backups`, store migration 10).

With `archive.retain_days`, each run then puts every recorded release file not yet retained under
S3 Object Lock: its bytes are checked against the store's record, that exact object version is
retained and the version, mode and end recorded (store migration 9). `markets-evict` evicts only
days whose files are so retained. A release is kept for as long as the store records it: each run
extends the retention of a recorded version once less than half of `archive.retain_days` is left.
"""

import argparse
import hashlib
import json
import logging
import resource
import shutil
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, date, datetime, time, timedelta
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
# The lock's session names itself, so that an operator can tell which backend holds it.
APPLICATION_NAME = "markets-archive"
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


def run(
    settings: Settings, now: datetime, clock: Callable[[], datetime] = lambda: datetime.now(UTC)
) -> Release | None:
    """One nightly run: finish a release left unverified, publish the next, back up the catalog,
    then put every recorded file not yet retained under Object Lock (with `archive.retain_days`).
    `now` decides which batches are closed; `clock` is the object store's time, for retention.
    Returns the release published, if any."""
    archive, s3 = settings.archive, settings.s3
    if archive is None or s3 is None:
        raise Refused("configure [archive] and [s3] to publish the archive")
    bucket = Bucket(s3)
    with psycopg.connect(archive.database_url, autocommit=True, application_name=APPLICATION_NAME) as pg:
        locked = pg.execute("SELECT pg_try_advisory_lock(hashtextextended(%s, 0))", [HEAVY_JOB_LOCK])
        if not locked.fetchone()[0]:
            raise Refused("another heavy job holds the lock; run again when it has finished")
        con = lake.connect(archive, s3)
        try:
            lake.create_tables(con)
            _record_missing(pg, con, bucket)
            current = _recover(pg, con, bucket)
            # The release B names is backed up before another is published: restoring that
            # backup is how a later release that fails verification is undone.
            if current:
                _backup(pg, con, bucket, archive, current, now)
            release = _next(pg, now)
            if release:
                _publish(pg, con, bucket, archive.work_dir, release, now)
                _backup(pg, con, bucket, archive, release, now)
        finally:
            con.close()
        _retain_recorded(pg, bucket, archive, clock())
    return release


def _retain_recorded(pg: psycopg.Connection, bucket: Bucket, archive: ArchiveSettings, now: datetime) -> None:
    """Keep every recorded release file under S3 Object Lock for as long as the store records it.

    A file without a retained version gets one: its bytes are read and checked against the
    store's record, and the version S3 states those bytes for is retained for
    `archive.retain_days` and recorded (version, mode, end; store migration 9) for
    `markets-evict`, which the eviction role cannot write. A recorded version whose retention has
    less than half of `archive.retain_days` left is read and checked the same way, and its
    retention extended to `archive.retain_days` from now: once a day is evicted, that version is
    the only copy of its rows, so it is never let go."""
    if archive.retain_days is None:
        retained = pg.execute("SELECT count(*) FROM ingestion.release_files WHERE version_id IS NOT NULL")
        if retained.fetchone()[0]:
            raise Refused(
                "release files are under Object Lock retention, which only archive.retain_days extends:"
                " set it again, or their retention lapses"
            )
        log.info("archive.retain_days is unset: release files are not retained, and nothing can be evicted")
        return
    until = (now + timedelta(days=archive.retain_days)).replace(microsecond=0)
    renew_before = now + timedelta(days=archive.retain_days / 2)
    files = pg.execute(
        "SELECT object_key, bytes, sha256, version_id FROM ingestion.release_files"
        " WHERE version_id IS NULL OR retained_until_ns < %s ORDER BY 1",
        [_nanos(renew_before)],
    ).fetchall()
    folder = archive.work_dir / "retain"
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir(parents=True)
    try:
        for key, size, sha256, recorded in files:
            path = folder / "object"
            bucket.download(key, path, recorded)
            found, md5 = file_digests(path)
            if (path.stat().st_size, found) != (size, sha256):
                which = f"version {recorded} of {key}" if recorded else key
                raise Refused(f"{which} is not the file the release recorded; it is not retained")
            try:
                version, mode, retained = bucket.protect(
                    key, sha256, size, md5, archive.retention_mode, until, recorded
                )
            except ClientError as error:
                raise Refused(
                    f"{key} could not be put under Object Lock retention (the bucket must have versioning"
                    f" and Object Lock enabled): {error}"
                ) from None
            if recorded is not None and version != recorded:
                raise Refused(f"{key}: S3 retained version {version}, not the recorded {recorded}")
            pg.execute(
                "UPDATE ingestion.release_files SET version_id = %s, lock_mode = %s, retained_until_ns = %s"
                " WHERE object_key = %s",
                [version, mode, _nanos(retained), key],
            )
            log.info("%s: version %s retained (%s) until %s", key, version, mode, retained)
    finally:
        shutil.rmtree(folder, ignore_errors=True)


def _nanos(at: datetime) -> int:
    """Whole seconds since 1970 of `at`, in nanoseconds: S3 states retention to the second."""
    return int(at.timestamp()) * 1_000_000_000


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
    _point(pg, verified, release, info)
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
    _point(pg, release.first - 1, release, info)
    shutil.rmtree(folder, ignore_errors=True)


def _verify(
    pg: psycopg.Connection, con: duckdb.DuckDBPyConnection, bucket: Bucket, snapshot: int, info: dict
) -> None:
    """Every object as uploaded, then every UTC day and series of every table with the same
    rows and digest in the snapshot as in PostgreSQL. Raises Refused on the first difference.

    A day whose rows of the release `markets-evict` has dropped is compared with what the store
    recorded of its file instead (object, length, SHA-256 and rows): the file was verified
    against the rows just before they were dropped."""
    release = Release(info["first"], info["last"])
    tables = {table.name: table for table in lake.TABLES}
    evicted = _evicted(pg, release)
    for f in info["files"]:
        try:
            bucket.verify(f["key"], f["sha256"], f["bytes"], f["md5"], legacy=False)
            # The digests below ignore order; a file must also keep the store's replay order.
            misplaced = lake.out_of_order(con, tables[f["table"]], f"s3://{bucket.name}/{f['key']}")
        except (OSError, BotoCoreError, ClientError, duckdb.Error) as error:
            raise Refused(f"release {release.id} failed verification: {error}") from error
        if misplaced:
            raise Refused(
                f"release {release.id} failed verification: {f['key']} has {misplaced} rows out of replay order"
            )
    for table in lake.TABLES:
        # One day at a time, so memory holds one day's series. A day with a file but no rows in
        # the store is compared too.
        filed = {f["day"]: f for f in info["files"] if f["table"] == table.name}
        days = set(_days(pg, table, release)) | {_day_number(day) for day in filed}
        total = gone = 0
        for day in sorted(days):
            if day in evicted:
                f = filed.get(_day(day))
                if f is None or evicted[day].get(table.name) != (
                    f["key"],
                    f["rows"],
                    f["bytes"],
                    f["sha256"],
                ):
                    raise Refused(
                        f"release {release.id} failed verification: its {table.name} file of {_day(day)},"
                        " whose rows were evicted, is not the one the store recorded"
                    )
                gone += f["rows"]
                continue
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
        if not rows - gone == total == stored:
            raise Refused(
                f"release {release.id} failed verification: {table.name} holds {rows} rows, the store"
                f" {stored}, the days compared {total}, the days evicted {gone}"
            )
    log.info("release %s verified: snapshot %d, %d files", release.id, snapshot, len(info["files"]))


def _evicted(pg: psycopg.Connection, release: Release) -> dict[int, dict[str, tuple]]:
    """The days whose rows of the release were evicted, with each table's file as the store
    recorded it (object, rows, length, SHA-256)."""
    found: dict[int, dict[str, tuple]] = {}
    rows = pg.execute(
        "SELECT f.day, f.table_name, f.object_key, f.rows, f.bytes, f.sha256 FROM ingestion.release_files f"
        " WHERE f.last_batch = %s AND EXISTS (SELECT 1 FROM ingestion.evictions e"
        " WHERE e.day = f.day AND e.through_batch >= %s AND e.restored_ns IS NULL)",
        [release.last, release.last],
    ).fetchall()
    for day, table, *recorded in rows:
        found.setdefault(day, {})[table] = tuple(recorded)
    return found


def _point(
    pg: psycopg.Connection,
    previous: int,
    release: Release,
    info: dict,
) -> None:
    """Record the release's files for readers and move B to it, in one transaction: a reader
    that sees B sees the files it needs. The release has been verified against the store."""
    with pg.transaction():
        _record(pg, info)
        moved = pg.execute(
            "UPDATE ingestion.heads SET verified = %s WHERE coalesce(verified, 0) = %s RETURNING 1",
            [release.last, previous],
        ).fetchone()
        if moved is None:
            raise Refused(
                f"B moved from batch {previous} during the run; release {release.id} was not pointed to"
            )
    log.info("B is batch %d (release %s)", release.last, release.id)


def _record(pg: psycopg.Connection, info: dict) -> None:
    """Record a verified release and its files in the store (`ingestion.releases`,
    `release_files`), which is all a reader of the archive reads of it. The distribution times of
    a late-events file's quotes come from the store: verification has shown the file holds
    exactly the store's rows of its table, batches and day, so neither an object nor a claim in
    the catalog decides where a reader looks for quotes."""
    pg.execute(
        "INSERT INTO ingestion.releases (last_batch, first_batch, release_id) VALUES (%s, %s, %s)",
        [info["last"], info["first"], info["release"]],
    )
    for f in info["files"]:
        quotes = _late_quotes(pg, info, _day_number(f["day"])) if f["table"] == "late_events" else None
        pg.execute(
            "INSERT INTO ingestion.release_files (last_batch, table_name, day, object_key, rows, bytes,"
            " sha256, quotes_first_ns, quotes_last_ns) VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s)",
            [info["last"], f["table"], _day_number(f["day"]), f["key"], f["rows"], f["bytes"], f["sha256"]]
            + (list(quotes) if quotes else [None, None]),
        )


def _late_quotes(pg: psycopg.Connection, info: dict, day: int) -> tuple[int, int] | None:
    """The first and last distribution time of the late quotes of the release's batches whose
    receipt falls on `day`: the quotes of its late_events file of that day."""
    start, end = lake.day_bounds(day)
    row = pg.execute(
        "SELECT min(distributed_ns), max(distributed_ns) FROM market.late_events WHERE stream = 'quote'"
        " AND batch_id BETWEEN %s AND %s AND chunk_time >= %s AND chunk_time < %s",
        [info["first"], info["last"], start, end],
    ).fetchone()
    return None if row is None or row[0] is None else (row[0], row[1])


def _record_missing(pg: psycopg.Connection, con: duckdb.DuckDBPyConnection, bucket: Bucket) -> None:
    """Record every release up to B that the store does not hold yet: those published before
    the store kept releases (migration 7). Each is verified against the store first, objects and
    rows, as of its own catalog snapshot: a catalog restored from another history must not be
    recorded for readers."""
    verified, _ = _heads(pg)
    row = pg.execute("SELECT coalesce(max(last_batch), 0) FROM ingestion.releases").fetchone()
    recorded = row[0] if row else 0
    if recorded >= verified:
        return
    newest = {info["last"]: (snapshot, info) for snapshot, info in lake.releases(con)}
    last = recorded
    while last < verified:
        found = next(
            ((s, i) for s, i in newest.values() if i["first"] == last + 1 and i["last"] <= verified), None
        )
        if found is None:
            raise Refused(
                f"the catalog holds no release from batch {last + 1}, below B (batch {verified});"
                " restore the catalog backup of the release B names"
            )
        snapshot, info = found
        _verify(pg, con, bucket, snapshot, info)
        with pg.transaction():
            _record(pg, info)
        log.info("release %s verified and recorded for readers", info["release"])
        last = info["last"]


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


def _release_sha256(info: dict) -> str:
    """What a release holds: the digest of its manifest of files (each named by content). The
    same batch range taken in again with other rows is another release under the same id."""
    return hashlib.sha256(json.dumps(info, sort_keys=True).encode()).hexdigest()


def _backup(
    pg: psycopg.Connection,
    con: duckdb.DuckDBPyConnection,
    bucket: Bucket,
    archive: ArchiveSettings,
    release: Release,
    now: datetime,
) -> None:
    """Copy every table of the catalog, columns and rows, from one snapshot of the database, to
    a folder of its own under the release, manifest last. A release is backed up when one of its
    manifests checks out with every file it lists and records this release's contents; a damaged
    attempt, or one of another release under the same id, is left and a new one made. The store
    records the backup's manifest (`ingestion.catalog_backups`): `markets-evict` evicts only while
    the release B names has one, and checks it out again."""
    latest = lake.latest_release(con)
    if latest is None or latest[1]["release"] != release.id:
        raise Refused(f"the catalog's newest release is not {release.id}; it cannot be backed up as that")
    contents = _release_sha256(latest[1])
    found = _backups(bucket, release.id, contents)
    if found:
        key, sha256, _ = found[0]
        _record_backup(pg, release, key, sha256)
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
    manifest.write_text(
        json.dumps(
            {"release": release.id, "release_sha256": contents, "tables": entries}, indent=1, sort_keys=True
        )
    )
    sha256, _ = file_digests(manifest)
    bucket.upload(f"{prefix}manifest.json", manifest, sha256, manifest.stat().st_size, put_at=now)
    shutil.rmtree(folder)
    _record_backup(pg, release, f"{prefix}manifest.json", sha256)
    log.info("catalog backed up for release %s: %d tables, under %s", release.id, len(entries), prefix)


def _record_backup(pg: psycopg.Connection, release: Release, key: str, sha256: str) -> None:
    """Record `key` (its SHA-256 `sha256`) as the release's catalog backup, unless it is already."""
    pg.execute(
        "INSERT INTO ingestion.catalog_backups AS b (last_batch, manifest_key, manifest_sha256)"
        " VALUES (%s, %s, %s) ON CONFLICT (last_batch) DO UPDATE"
        " SET manifest_key = excluded.manifest_key, manifest_sha256 = excluded.manifest_sha256,"
        " recorded_ns = (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000"
        " WHERE (b.manifest_key, b.manifest_sha256) IS DISTINCT FROM (excluded.manifest_key, excluded.manifest_sha256)",
        [release.last, key, sha256],
    )


def _backups(bucket: Bucket, release_id: str, contents: str | None = None) -> list[tuple[str, str, dict]]:
    """The release's backups whose manifest and files check out, newest first, each as its
    manifest's key, the manifest's SHA-256 and the manifest; with `contents`, only those of the
    release with that digest."""
    found = []
    keys = bucket.keys_under(f"{CATALOG_PREFIX}{release_id}/")
    for key in sorted((k for k in keys if k.endswith("/manifest.json")), reverse=True):
        try:
            sha256, manifest = checked_manifest(bucket, key, release_id)
        except (OSError, ValueError, KeyError, BotoCoreError, ClientError) as error:
            log.warning("catalog backup %s does not check out: %s", key, error)
            continue
        if contents is None or manifest.get("release_sha256") == contents:
            found.append((key, sha256, manifest))
    return found


def checked_manifest(bucket: Bucket, key: str, release_id: str) -> tuple[str, dict]:
    """The SHA-256 of the manifest at `key` and the manifest, if its bytes are those its upload
    recorded (x-amz-meta-sha256, length, ETag) and every file it lists is in the bucket as
    listed."""
    data = bucket.read(key)
    sha256 = hashlib.sha256(data).hexdigest()
    bucket.verify(key, sha256, len(data), hashlib.md5(data).hexdigest(), legacy=False)
    manifest = json.loads(data)
    if manifest["release"] != release_id:
        raise ValueError(f"names release {manifest['release']}")
    for table in manifest["tables"]:
        bucket.verify(table["key"], table["sha256"], table["bytes"], table["md5"], legacy=False)
    return sha256, manifest


def restore_catalog(settings: Settings, release_id: str) -> None:
    """Load a backup of a release into `archive.catalog_schema`, which must not hold any table:
    the newest that checks out and whose release, read back from the restored catalog, matches
    the store. A backup that does not (one made before the store was restored to an earlier
    point and took in other rows) is removed again and the next older one tried."""
    archive, s3 = settings.archive, settings.s3
    if archive is None or s3 is None:
        raise Refused("configure [archive] and [s3] to restore the catalog")
    bucket = Bucket(s3)
    with psycopg.connect(archive.database_url, autocommit=True) as pg, pg.cursor() as cur:
        if _catalog_tables(cur, archive.catalog_schema):
            raise Refused(f"schema {archive.catalog_schema} already holds tables; restore into an empty one")
    for _, _, manifest in _backups(bucket, release_id):
        _load_backup(archive, bucket, manifest)
        try:
            _check_restored(archive, s3, bucket)
        except Refused as error:
            log.warning("catalog backup of release %s does not match the store: %s", release_id, error)
            _drop_tables(archive, [table["name"] for table in manifest["tables"]])
            continue
        log.info("catalog of release %s restored into schema %s", release_id, archive.catalog_schema)
        return
    raise Refused(f"no catalog backup of release {release_id} checks out and matches the store")


def _load_backup(archive: ArchiveSettings, bucket: Bucket, manifest: dict) -> None:
    with psycopg.connect(archive.database_url) as pg, pg.cursor() as cur:
        schema = sql.Identifier(archive.catalog_schema)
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


def _check_restored(archive: ArchiveSettings, s3, bucket: Bucket) -> None:
    """Verify the restored catalog's newest release against the store, as a run would."""
    con = lake.connect(archive, s3)
    try:
        latest = lake.latest_release(con)
        if latest is None:
            raise Refused("the backup holds no release")
        with psycopg.connect(archive.database_url, autocommit=True) as pg:
            _verify(pg, con, bucket, *latest)
    finally:
        con.close()


def _drop_tables(archive: ArchiveSettings, names: list[str]) -> None:
    with psycopg.connect(archive.database_url) as pg:
        for name in names:
            pg.execute(
                sql.SQL("DROP TABLE IF EXISTS {}.{}").format(
                    sql.Identifier(archive.catalog_schema), sql.Identifier(name)
                )
            )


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
