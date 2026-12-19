"""Evict the event rows of old UTC days from the store, one day at a time, once verified
releases of the archive hold every one of them.

A day is a candidate when it is older than `evict.keep_days` and a release records a file of it
(`ingestion.release_files`) whose rows are not evicted yet. For each candidate, oldest first:

1. **Plan**, from the store: B (the release head) and the releases up to it are recorded; every
   event row of the day is in a batch up to B; and each release's rows of the day are as many
   as its recorded file of the day holds, for each event table. A day with a row after B is
   kept: a later release will hold it. So is a day the store holds back
   (`market.eviction_hold`): a release holding rows of it was verified less than
   `evict.overlap_days` ago, an open reconciliation defect touches it (a file version held for
   review, an unresolved identifier, a period whose coverage is expected or a gap), or it was
   restored and the projector has not caught up since.
2. **Verify** the release files again, each one: the object is downloaded and must have the
   length and SHA-256 recorded, S3 must state the same (HEAD), its rows must be in the store's
   replay order, and per series its rows and their digest must be the store's rows of its
   release's batches on that day.
   This reads, and checks, the exact object version the release recorded as retained.
3. **Drop**, in one READ COMMITTED transaction (a REPEATABLE READ snapshot could predate the
   lock and miss a row committed while it waited): lock the release head's row exclusively
   (every reader of the recent store and every writer takes it too, so none is in a snapshot
   that could still need the rows), check that B has not moved, plan the day again and find it
   unchanged, compare the store's rows with what was verified, HEAD every recorded version again
   for its digest and its Object Lock retention, then `market.evict_day` checks the plan's
   conditions once more, the recorded retention included, drops the day's chunks and records
   the eviction. A crash anywhere leaves the day whole or gone, never in part.

Before any day, the catalog backup the store records for the release B names
(`ingestion.catalog_backups`) must check out in S3, its manifest and every file it lists; without
one recorded, every day is kept.

What keeps the archive's copy is S3 Object Lock, which `markets-archive` puts on each file's
verified version and records (`archive.retain_days`); the eviction role cannot write that record,
and eviction neither sets nor relies on a retention of its own. A day whose files have no
recorded retained version is kept.

`--dry-run` runs every one of these checks and rolls the drop back: it says for each day what
would go and why it is safe, or why it is kept. A release that fails verification stops the run
with exit status 1: nothing more is evicted until it is resolved.

The run refuses to start unless it is logged in with the `markets_evict` role alone: neither a
superuser nor a member of the role that owns the event tables.

`--restore DAY` is the way back, for a day whose rows the store needs again (a correction to it
stops the projector, `ProjectError::Evicted`): each release file of the day is read in the version
the archive retained and checked as in step 2 against its record, its rows are put back in one
READ COMMITTED transaction under the same lock (`market.restore_day` checks they are as many per
release as recorded, of the day and of the evictions' batches), and the rows then in the store are
compared, series by series, with the files' before it commits. The day's evictions are marked
restored; the projector goes on from the batch it refused. The day is evicted again, as any
other, once a release holds every row of it and the projector has passed the batches ingested
when it was restored. `--dry-run` rolls the restore back.

Back-fill before the first eviction: a release can be recorded in the store (`markets-archive`
does it for releases published before the store kept them) only while its rows are still in the
store to be verified against, so eviction refuses to run while B names an unrecorded release.
"""

import argparse
import bisect
import logging
import shutil
from collections.abc import Callable
from dataclasses import dataclass, field, replace
from datetime import UTC, date, datetime, timedelta
from pathlib import Path

import duckdb
import psycopg
from botocore.exceptions import BotoCoreError, ClientError
from psycopg import sql

from markets_core import lake, logs
from markets_core.archive import HEAVY_JOB_LOCK, Refused, checked_manifest, limit_memory
from markets_core.s3 import Bucket, file_digests
from markets_core.settings import ArchiveSettings, EvictSettings, Settings, load_or_exit

log = logging.getLogger("markets_core.evict")

APPLICATION_NAME = "markets-evict"
TABLES = {table.name: table for table in lake.TABLES}
EPOCH = datetime(1970, 1, 1, tzinfo=UTC)


@dataclass(frozen=True)
class File:
    """A release's file of one event table and UTC day, as the store records it."""

    first: int
    last: int
    release: str
    table: str
    key: str
    rows: int
    bytes: int
    sha256: str
    # Filled by verification: the object's MD5 (for HEAD) and its rows per series.
    md5: str = ""
    series: dict[int, tuple[int, int]] = field(default_factory=dict, compare=False)
    # The version `markets-archive` retained, its Object Lock mode and the end of its retention.
    version_id: str | None = None
    lock_mode: str | None = None
    retained_until: datetime | None = None

    def recorded(self) -> tuple:
        """What the store records of it."""
        return (
            self.first,
            self.last,
            self.release,
            self.table,
            self.key,
            self.rows,
            self.bytes,
            self.sha256,
            self.version_id,
            self.lock_mode,
            self.retained_until,
        )


@dataclass
class Outcome:
    """What happened to one day, and why."""

    day: int
    action: str  # "evicted", "would evict", "restored", "would restore", "kept" or "failed"
    reason: str
    rows: dict[str, int] = field(default_factory=dict)
    files: list[File] = field(default_factory=list)
    head: int | None = None

    def lines(self) -> list[str]:
        when = _iso(self.day)
        if self.action in ("kept", "failed"):
            return [f"{when}: {self.action}: {self.reason}"]
        counts = ", ".join(f"{self.rows.get(name, 0)} {name}" for name in TABLES)
        label = "safe" if self.action in ("evicted", "would evict") else "checked"
        lines = [f"{when}: {self.action} {counts} rows", f"  {label}: {self.reason}"]
        for f in self.files:
            lines.append(
                f"  {f.table}: {f.rows} rows of batches {f.first}-{f.last} in release {f.release},"
                f" {f.key} ({f.bytes} bytes, SHA-256 {f.sha256[:16]}…), verified for {len(f.series)} series,"
                f" version {f.version_id} retained ({f.lock_mode}) until {f.retained_until:%Y-%m-%dT%H:%M:%SZ}"
            )
        return lines


class Keep(Exception):
    """The day stays for now, for the reason given; not a failure."""


def run(
    settings: Settings,
    now: datetime,
    *,
    dry_run: bool = False,
    day: date | None = None,
    report: Callable[[Outcome], None] = lambda outcome: None,
    clock: Callable[[], datetime] = lambda: datetime.now(UTC),
) -> list[Outcome]:
    """Evict (or with `dry_run`, check without dropping) every candidate day, or only `day`.
    `now` chooses the days; `clock` is the object store's and the database's time, for
    retention. Each outcome is passed to `report` as it is decided. Raises Refused when a day
    fails: the run stops there."""
    evict, archive, s3 = settings.evict, settings.archive, settings.s3
    if evict is None or archive is None or s3 is None:
        raise Refused("configure [evict], [archive] and [s3] to evict")
    bucket = Bucket(s3)
    newest = _day_number(now.astimezone(UTC).date()) - evict.keep_days
    outcomes = []
    with psycopg.connect(evict.database_url, autocommit=True, application_name=APPLICATION_NAME) as pg:
        locked = pg.execute("SELECT pg_try_advisory_lock(hashtextextended(%s, 0))", [HEAVY_JOB_LOCK])
        if not locked.fetchone()[0]:
            raise Refused("another heavy job holds the lock; run again when it has finished")
        _check_role(pg)
        if day is not None:
            asked = _day_number(day)
            if asked > newest:
                raise Refused(
                    f"{day} is within evict.keep_days ({evict.keep_days}); the last day to evict is {_iso(newest)}"
                )
            days = [asked]
        else:
            days = _candidates(pg, newest)
        backup = _backup_hold(pg, bucket) if days else None
        for number in days:
            if backup is not None:
                outcome = Outcome(number, "kept", backup)
                outcomes.append(outcome)
                report(outcome)
                continue
            # S3 must keep each version for a day at least beyond the drop, as the store does.
            outcome = _one_day(pg, bucket, archive, evict, number, dry_run, clock() + timedelta(days=1))
            outcomes.append(outcome)
            report(outcome)
            if outcome.action == "failed":
                raise Refused(f"{_iso(number)}: {outcome.reason}")
    return outcomes


def _check_role(pg: psycopg.Connection) -> None:
    """Refuse a login that can do more than evict: the drop must go through the eviction role's
    checks, never the owner's or a superuser's rights."""
    superuser, evicts, owns = pg.execute(
        "SELECT r.rolsuper, pg_has_role(current_user, 'markets_evict', 'USAGE'),"
        " pg_has_role(current_user, (SELECT relowner FROM pg_class WHERE oid = 'market.quote_events'::regclass),"
        " 'USAGE') FROM pg_roles r WHERE r.rolname = current_user"
    ).fetchone()
    if superuser or owns or not evicts:
        raise Refused(
            "markets-evict must log in with the markets_evict role only (evict.url), not as a superuser"
            " or the owner of the event tables"
        )


def _backup_hold(pg: psycopg.Connection, bucket: Bucket) -> str | None:
    """Why every day stays for want of a catalog backup of the release B names, or None. The store
    records which backup that is; its manifest must be the bytes recorded, and it and every file
    it lists must check out in S3 (`markets-archive --restore-catalog` loads them). Raises Refused
    when the recorded backup does not check out."""
    row = pg.execute(
        "SELECT r.release_id, b.manifest_key, b.manifest_sha256 FROM ingestion.heads h"
        " JOIN ingestion.releases r ON r.last_batch = h.verified"
        " LEFT JOIN ingestion.catalog_backups b ON b.last_batch = h.verified"
    ).fetchone()
    if row is None:
        return None  # no release B names is recorded: each day's plan says why it is kept
    release, key, sha256 = row
    if key is None:
        return f"no catalog backup of release {release}, which B names, is recorded; run markets-archive"
    try:
        found, _ = checked_manifest(bucket, key, release)
    except (OSError, ValueError, KeyError, BotoCoreError, ClientError) as error:
        raise Refused(
            f"the catalog backup of release {release} ({key}) does not check out: {error}"
        ) from None
    if found != sha256:
        raise Refused(
            f"the catalog backup of release {release}: {key} is not the manifest the store recorded"
        )
    return None


def _candidates(pg: psycopg.Connection, newest: int) -> list[int]:
    """The days up to `newest` of which a release records a file whose rows are not evicted yet
    (by an eviction in force: a restored day's rows are back)."""
    rows = pg.execute(
        "SELECT DISTINCT f.day FROM ingestion.release_files f WHERE f.day <= %s AND f.last_batch >"
        " coalesce((SELECT max(e.through_batch) FROM ingestion.evictions e"
        " WHERE e.day = f.day AND e.restored_ns IS NULL), 0)"
        " ORDER BY 1",
        [newest],
    ).fetchall()
    return [row[0] for row in rows]


def _one_day(
    pg: psycopg.Connection,
    bucket: Bucket,
    archive: ArchiveSettings,
    evict: EvictSettings,
    day: int,
    dry_run: bool,
    retained_by: datetime,
) -> Outcome:
    try:
        head, files, rows = _plan(pg, day, evict.overlap_days)
        files = _verify(pg, bucket, archive, day, files)
        _check_retention(bucket, files, retained_by)
        dropped = _drop(pg, bucket, evict, day, (head, files, rows), retained_by, dry_run)
    except Keep as kept:
        return Outcome(day, "kept", str(kept))
    except Refused as refused:
        return Outcome(day, "failed", str(refused))
    except (OSError, BotoCoreError, ClientError, duckdb.Error) as error:
        return Outcome(day, "failed", f"the release files could not be verified: {error}")
    reason = (
        f"B is batch {head}; every row of the day is in a batch up to it, each release's rows of the"
        " day are those of its file, verified again just now in the version the archive retained, and"
        f" S3 keeps every such version under Object Lock until {retained_by:%Y-%m-%dT%H:%M:%SZ} at least"
    )
    return Outcome(day, "would evict" if dry_run else "evicted", reason, dropped, files, head)


def _releases(pg: psycopg.Connection, head: int) -> list[tuple[int, int, str]]:
    return pg.execute(
        "SELECT first_batch, last_batch, release_id FROM ingestion.releases WHERE last_batch <= %s"
        " ORDER BY last_batch",
        [head],
    ).fetchall()


def _stored(pg: psycopg.Connection, table: str, day: int) -> list[tuple[int, int]]:
    """The batches with rows of the table on the day, and how many each has."""
    start, end = lake.day_bounds(day)
    return pg.execute(
        f"SELECT batch_id, count(*) FROM market.{table} WHERE chunk_time >= %s AND chunk_time < %s"
        " GROUP BY 1 ORDER BY 1",
        [start, end],
    ).fetchall()


def _plan(pg: psycopg.Connection, day: int, overlap_days: int) -> tuple[int, list[File], dict[str, int]]:
    """B, the release files that hold the day's rows, and the rows per table. Raises Keep for a
    day that is not released yet or that the store holds back (`market.eviction_hold`), Refused
    for a store whose records do not hold together."""
    row = pg.execute("SELECT verified FROM ingestion.heads").fetchone()
    head = row[0] if row else None
    if head is None:
        raise Keep("no release is verified yet (B is empty)")
    releases = _releases(pg, head)
    if not releases or releases[-1][1] != head:
        raise Refused(
            f"B is batch {head}, but the store does not record the releases up to it; run markets-archive"
            " to record them (back-fill) before evicting"
        )
    lasts = [last for _, last, _ in releases]
    recorded = {
        (table, last): (key, rows, size, sha256, version, mode, until)
        for last, table, key, rows, size, sha256, version, mode, until in pg.execute(
            "SELECT last_batch, table_name, object_key, rows, bytes, sha256, version_id, lock_mode,"
            " retained_until_ns FROM ingestion.release_files"
            " WHERE day = %s AND last_batch <= %s",
            [day, head],
        ).fetchall()
    }
    files, counts = [], {}
    for table in TABLES:
        batches = _stored(pg, table, day)
        counts[table] = sum(n for _, n in batches)
        if batches and batches[-1][0] > head:
            raise Keep(f"market.{table} holds rows of batch {batches[-1][0]}, after B (batch {head})")
        held: dict[int, int] = {}
        for batch, n in batches:
            at = bisect.bisect_left(lasts, batch)
            held[lasts[at]] = held.get(lasts[at], 0) + n
        for first, last, release in releases:
            if last not in held:
                continue
            filed = recorded.get((table, last))
            if filed is None or filed[1] != held[last]:
                raise Refused(
                    f"release {release} records {'no file' if filed is None else f'{filed[1]} rows'} of"
                    f" market.{table} on this day, the store holds {held[last]} rows of its batches"
                )
            key, count, size, sha256, version, mode, until = filed
            if version is None:
                raise Keep(
                    f"{key} has no version recorded under Object Lock retention; run markets-archive with"
                    " archive.retain_days set"
                )
            retained = datetime.fromtimestamp(until // 1_000_000_000, UTC)
            files.append(
                File(first, last, release, table, key, count, size, sha256, "", {}, version, mode, retained)
            )
    if not any(counts.values()):
        raise Keep("the store holds no event rows of the day")
    hold = pg.execute("SELECT market.eviction_hold(%s, %s)", [day, overlap_days]).fetchone()[0]
    if hold is not None:
        raise Keep(hold)
    return head, files, counts


def _store_digests(pg: psycopg.Connection, f: File, day: int) -> dict[int, tuple[int, int]]:
    start, end = lake.day_bounds(day)
    rows = pg.execute(
        lake.postgres_digest_query(TABLES[f.table]),
        {"first": f.first, "last": f.last, "start": start, "end": end},
    ).fetchall()
    return {series: (n, int(digest)) for series, n, digest in rows}


def _duckdb(archive: ArchiveSettings, folder: Path) -> duckdb.DuckDBPyConnection:
    """DuckDB for reading downloaded release files, with the archive's threads and memory."""
    return duckdb.connect(
        config={
            "threads": archive.duckdb_threads,
            "memory_limit": f"{archive.duckdb_memory_mib}MiB",
            "temp_directory": str(folder / "duckdb-tmp"),
            "autoinstall_known_extensions": False,
            "autoload_known_extensions": False,
        }
    )


def _fetch(bucket: Bucket, con: duckdb.DuckDBPyConnection, f: File, path: Path, day: int) -> File:
    """Download the version of `f` the archive retained to `path` and check it against its
    record: length and SHA-256, S3's HEAD of that version the same, rows in the store's replay
    order, as many as recorded and all of the release's batches on `day`. Returns `f` with its
    MD5 and its rows and their digest per series; raises Refused on the first difference."""
    bucket.download(f.key, path, f.version_id)
    sha256, md5 = file_digests(path)
    size = path.stat().st_size
    if (size, sha256) != (f.bytes, f.sha256):
        raise Refused(
            f"{f.key} has {size} bytes and SHA-256 {sha256}; release {f.release} recorded {f.bytes} bytes and {f.sha256}"
        )
    bucket.verify(f.key, f.sha256, f.bytes, md5, legacy=False, version_id=f.version_id)
    table = TABLES[f.table]
    misplaced = lake.out_of_order(con, table, str(path))
    if misplaced:
        raise Refused(f"{f.key} has {misplaced} rows out of replay order")
    total, found = lake.file_digests(con, table, str(path), f.first, f.last, day)
    held = sum(n for n, _ in found.values())
    if not total == held == f.rows:
        raise Refused(
            f"{f.key} holds {total} rows, {held} of them of release {f.release}'s batches on this day;"
            f" the release recorded {f.rows}"
        )
    return replace(f, md5=md5, series=found)


def _verify(
    pg: psycopg.Connection, bucket: Bucket, archive: ArchiveSettings, day: int, files: list[File]
) -> list[File]:
    """Each file as its release recorded it and as the store holds its rows; raises Refused on
    the first difference. Returns the files with their MD5 and rows per series."""
    folder = archive.work_dir / "evict"
    shutil.rmtree(folder, ignore_errors=True)  # what an interrupted run left
    folder.mkdir(parents=True)
    con = _duckdb(archive, folder)
    verified = []
    try:
        for f in files:
            path = folder / f"{f.table}-{f.last}.parquet"
            fetched = _fetch(bucket, con, f, path, day)
            expected = _store_digests(pg, f, day)
            differ = sorted(
                k for k in expected.keys() | fetched.series.keys() if expected.get(k) != fetched.series.get(k)
            )
            if differ:
                raise Refused(
                    f"{f.key} differs from the store's rows of release {f.release} on this day"
                    f" (series {', '.join(map(str, differ[:5]))})"
                )
            verified.append(fetched)
            path.unlink()
    finally:
        con.close()
        shutil.rmtree(folder, ignore_errors=True)
    return verified


def _check_retention(bucket: Bucket, files: list[File], retained_by: datetime) -> None:
    """S3 states, for the very version each file recorded, the recorded Object Lock mode and a
    retention lasting until `retained_by` at least."""
    for f in files:
        mode, until = bucket.retention(f.key, f.version_id)
        if mode != f.lock_mode or until is None or until < retained_by:
            raise Refused(
                f"{f.key}: version {f.version_id} is not under {f.lock_mode} retention until"
                f" {retained_by:%Y-%m-%dT%H:%M:%SZ} (S3 says {mode} until {until})"
            )


def _drop(
    pg: psycopg.Connection,
    bucket: Bucket,
    evict: EvictSettings,
    day: int,
    plan: tuple[int, list[File], dict[str, int]],
    retained_by: datetime,
    dry_run: bool,
) -> dict[str, int]:
    """Under the lock on the release head, check everything again and drop the day; a dry run
    rolls the drop back. Returns the rows dropped per table."""
    head, files, rows = plan
    dropped: dict[str, int] = {}
    try:
        with pg.transaction():
            # Whatever the login's default: each statement then sees every commit before it.
            pg.execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            pg.execute(f"SET LOCAL lock_timeout = '{int(evict.lock_timeout_seconds)}s'")
            now = pg.execute("SELECT market.lock_for_eviction()").fetchone()[0]
            if now != head:
                raise Keep(
                    f"B moved from batch {head} to {now} during the run; the day is checked again next run"
                )
            again, again_files, again_rows = _plan(pg, day, evict.overlap_days)
            if (again, [f.recorded() for f in again_files], again_rows) != (
                head,
                [f.recorded() for f in files],
                rows,
            ):
                raise Keep("the day's rows or releases changed during the run; it is checked again next run")
            for f in files:
                if _store_digests(pg, f, day) != f.series:
                    raise Refused(
                        f"the store's rows of release {f.release} in market.{f.table} changed during the run"
                    )
                bucket.verify(f.key, f.sha256, f.bytes, f.md5, legacy=False, version_id=f.version_id)
            _check_retention(bucket, files, retained_by)
            dropped = dict(
                pg.execute(
                    "SELECT evicted_table, evicted_rows FROM market.evict_day(%s, %s, %s)",
                    [day, head, evict.overlap_days],
                ).fetchall()
            )
            if dry_run:
                raise psycopg.Rollback()
    except psycopg.errors.LockNotAvailable:
        raise Keep(
            f"readers or writers held the store for evict.lock_timeout_seconds ({evict.lock_timeout_seconds}s);"
            " the day is tried again next run"
        ) from None
    except psycopg.errors.ObjectNotInPrerequisiteState as refused:
        raise Refused(f"the store refused: {refused.diag.message_primary}") from None
    if not dry_run:
        log.info("%s evicted through batch %d: %s", _iso(day), head, dropped)
    return dropped


def restore(
    settings: Settings,
    day: date,
    *,
    dry_run: bool = False,
    report: Callable[[Outcome], None] = lambda outcome: None,
) -> Outcome:
    """Put the event rows of the evicted UTC day `day` back into the store from its releases'
    files (or with `dry_run`, check everything and roll back). The outcome is passed to `report`;
    raises Refused when the day cannot be restored, and nothing changes then."""
    evict, archive, s3 = settings.evict, settings.archive, settings.s3
    if evict is None or archive is None or s3 is None:
        raise Refused("configure [evict], [archive] and [s3] to restore a day")
    bucket = Bucket(s3)
    number = _day_number(day)
    with psycopg.connect(evict.database_url, autocommit=True, application_name=APPLICATION_NAME) as pg:
        locked = pg.execute("SELECT pg_try_advisory_lock(hashtextextended(%s, 0))", [HEAVY_JOB_LOCK])
        if not locked.fetchone()[0]:
            raise Refused("another heavy job holds the lock; run again when it has finished")
        _check_role(pg)
        outcome = _restore_day(pg, bucket, archive, evict, number, dry_run)
    report(outcome)
    if outcome.action == "failed":
        raise Refused(f"{_iso(number)}: {outcome.reason}")
    return outcome


def _restore_day(
    pg: psycopg.Connection,
    bucket: Bucket,
    archive: ArchiveSettings,
    evict: EvictSettings,
    day: int,
    dry_run: bool,
) -> Outcome:
    folder = archive.work_dir / "restore"
    shutil.rmtree(folder, ignore_errors=True)  # what an interrupted run left
    folder.mkdir(parents=True)
    con = _duckdb(archive, folder)
    try:
        through, files = _evicted_files(pg, day)
        fetched = []
        for f in files:
            path = folder / f"{f.table}-{f.last}.parquet"
            fetched.append((_fetch(bucket, con, f, path, day), path))
        restored = _put_back(pg, con, evict, day, fetched, dry_run)
    except Refused as refused:
        return Outcome(day, "failed", str(refused))
    except (OSError, BotoCoreError, ClientError, duckdb.Error) as error:
        return Outcome(day, "failed", f"the release files could not be read: {error}")
    finally:
        con.close()
        shutil.rmtree(folder, ignore_errors=True)
    reason = (
        f"the day's evictions reach batch {through}; every release file of the day up to it was read in the"
        " version the archive retained and is as its release recorded it, and the rows now in the store are"
        " those files' rows, series by series"
    )
    return Outcome(
        day, "would restore" if dry_run else "restored", reason, restored, [f for f, _ in fetched], through
    )


def _evicted_files(pg: psycopg.Connection, day: int) -> tuple[int, list[File]]:
    """The last batch the day's evictions in force reach, and the release files of the day up to
    it, which hold every row of the day they dropped."""
    row = pg.execute(
        "SELECT max(through_batch) FROM ingestion.evictions WHERE day = %s AND restored_ns IS NULL", [day]
    ).fetchone()
    through = row[0] if row else None
    if through is None:
        raise Refused("the day is not evicted")
    rows = pg.execute(
        "SELECT r.first_batch, r.last_batch, r.release_id, f.table_name, f.object_key, f.rows, f.bytes,"
        " f.sha256, f.version_id, f.lock_mode, f.retained_until_ns"
        " FROM ingestion.release_files f JOIN ingestion.releases r ON r.last_batch = f.last_batch"
        " WHERE f.day = %s AND f.last_batch <= %s AND f.rows > 0 ORDER BY f.last_batch, f.table_name",
        [day, through],
    ).fetchall()
    files = []
    for first, last, release, table, key, count, size, sha256, version, mode, until in rows:
        if version is None:
            raise Refused(f"{key} has no retained version recorded; the day cannot be restored from it")
        retained = datetime.fromtimestamp(until // 1_000_000_000, UTC)
        files.append(
            File(first, last, release, table, key, count, size, sha256, "", {}, version, mode, retained)
        )
    if not files:
        raise Refused(f"no release file of the day up to batch {through} is recorded")
    return through, files


def _put_back(
    pg: psycopg.Connection,
    con: duckdb.DuckDBPyConnection,
    evict: EvictSettings,
    day: int,
    files: list[tuple[File, Path]],
    dry_run: bool,
) -> dict[str, int]:
    """Stage the files' rows, have the store move them into their tables and mark the day
    restored, and compare the rows then in the store with the files', all in one transaction;
    a dry run rolls it back. Returns the rows restored per table."""
    restored: dict[str, int] = {}
    try:
        with pg.transaction():
            # As for a drop: each statement sees every commit before it, under the lock.
            pg.execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            pg.execute(f"SET LOCAL lock_timeout = '{int(evict.lock_timeout_seconds)}s'")
            for f, path in files:
                _stage(pg, con, f, path)
            restored = dict(
                pg.execute(
                    "SELECT restored_table, restored_rows FROM market.restore_day(%s)", [day]
                ).fetchall()
            )
            for f, _ in files:
                if _store_digests(pg, f, day) != f.series:
                    raise Refused(f"the rows restored from {f.key} are not the file's rows")
            if dry_run:
                raise psycopg.Rollback()
    except psycopg.errors.LockNotAvailable:
        raise Refused(
            f"readers or writers held the store for evict.lock_timeout_seconds ({evict.lock_timeout_seconds}s);"
            " nothing was restored, run it again"
        ) from None
    except psycopg.errors.ObjectNotInPrerequisiteState as refused:
        raise Refused(f"the store refused: {refused.diag.message_primary}") from None
    if not dry_run:
        log.info("%s restored: %s", _iso(day), restored)
    return restored


def _stage(pg: psycopg.Connection, con: duckdb.DuckDBPyConnection, f: File, path: Path) -> None:
    """Copy every row of the file into `ingestion.restoring`, for `market.restore_day`. Values
    keep the text the archive wrote them as (amounts with their scale); times are read as whole
    microseconds, as the store keeps them."""
    columns = TABLES[f.table].columns
    times = [i for i, c in enumerate(columns) if c.kind == "time"]
    select = ", ".join(f"epoch_us({c.name})" if c.kind == "time" else c.name for c in columns)
    names = sql.SQL(", ").join(sql.Identifier(name) for name in ("table_name", *(c.name for c in columns)))
    rows = con.execute(f"SELECT {select} FROM read_parquet(?)", [str(path)])
    with (
        pg.cursor() as cur,
        cur.copy(sql.SQL("COPY ingestion.restoring ({}) FROM STDIN").format(names)) as copy,
    ):
        while chunk := rows.fetchmany(10_000):
            for row in chunk:
                values = list(row)
                for i in times:
                    values[i] = EPOCH + timedelta(microseconds=values[i])
                copy.write_row([f.table, *values])


def _iso(day: int) -> str:
    return date.fromordinal(date(1970, 1, 1).toordinal() + day).isoformat()


def _day_number(day: date) -> int:
    return (day - date(1970, 1, 1)).days


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Evict old UTC days of event rows from the store once verified releases hold them."
    )
    parser.add_argument("--dry-run", action="store_true", help="plan and verify, drop or restore nothing")
    which = parser.add_mutually_exclusive_group()
    which.add_argument("--day", type=date.fromisoformat, metavar="YYYY-MM-DD", help="only this UTC day")
    which.add_argument(
        "--restore",
        type=date.fromisoformat,
        metavar="YYYY-MM-DD",
        help="put this evicted UTC day's rows back into the store from its release files",
    )
    args = parser.parse_args()
    settings = load_or_exit()
    logs.setup(settings.secrets())
    if settings.evict is None or settings.archive is None or settings.s3 is None:
        parser.error("configure [evict], [archive] and [s3] to evict")
    limit_memory(settings.archive)

    secrets = settings.secrets()

    def report(outcome: Outcome) -> None:
        # A reason may quote an S3 or database error, which may quote a credential.
        print(logs.redact("\n".join(outcome.lines()), secrets), flush=True)

    try:
        if args.restore:
            restore(settings, args.restore, dry_run=args.dry_run, report=report)
            return
        outcomes = run(settings, datetime.now(UTC), dry_run=args.dry_run, day=args.day, report=report)
    except Refused as error:
        log.error("%s", error)
        raise SystemExit(1) from None
    except (OSError, psycopg.Error) as error:
        log.error("the run stopped; nothing more was evicted: %s", error)
        raise SystemExit(1) from None
    if not outcomes:
        print("no day to evict")
