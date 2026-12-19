"""Upload pending originals independently of catalogue rounds and audit one day read-only."""

import argparse
import logging
import threading
from dataclasses import dataclass
from datetime import date, datetime
from pathlib import Path

import psycopg
from botocore.exceptions import BotoCoreError, ClientError
from psycopg import sql
from psycopg.rows import class_row, tuple_row

from markets_core import db, logs, originals
from markets_core.s3 import Bucket, local_md5
from markets_core.settings import Settings, load_or_exit

log = logging.getLogger("markets_core.uploads")


@dataclass(frozen=True)
class Record:
    source: str
    feed: str
    name: str
    day: date
    sha256: str | None
    bytes: int | None
    uploaded: bool
    remote_sha256: str | None
    put_at: datetime | None = None

    def local(self, root: Path) -> tuple[Path, str]:
        if not self.sha256 or self.bytes is None:
            raise ValueError("database has no original digest or size")
        path = originals.locate(root, self.feed, self.day.isoformat(), self.name, self.sha256)
        if path.stat().st_size != self.bytes:
            raise OSError("local size differs from database")
        return path, f"originals/{self.feed}/{self.day}/{path.name}"


_RECORDS = """
    SELECT source, feed, name, day, sha256, bytes, uploaded_at IS NOT NULL AS uploaded, remote_sha256,
        put_at
    FROM kept_originals
"""


def upload_pending(conn: psycopg.Connection, root: Path, bucket: Bucket, stop: threading.Event) -> None:
    """One bounded page at a time, without holding a transaction across S3 calls.
    Advance past failures too, so one bad file cannot starve the rest."""
    after = ("", "", "")
    while not stop.is_set():
        with conn.cursor(row_factory=class_row(Record)) as cur:
            rows = cur.execute(
                _RECORDS
                + """
                WHERE uploaded_at IS NULL AND sha256 IS NOT NULL AND (feed, name, sha256) > (%s, %s, %s)
                ORDER BY feed, name, sha256 LIMIT 100
                """,
                after,
            ).fetchall()
        if not rows:
            return
        for row in rows:
            if stop.is_set():
                return
            after = (row.feed, row.name, row.sha256)
            try:
                path, key = row.local(root)
                put_at = row.put_at
                if put_at is None:
                    put_at = _claim_first_put(conn, row)
                    if put_at is None:
                        continue
                remote = bucket.upload(
                    key, path, row.sha256, row.bytes, put_at=put_at, earlier_put=row.put_at is not None
                )
            except (OSError, ValueError, BotoCoreError, ClientError) as error:
                log.warning("%s %s %s: upload pending: %s", *after, error)
                continue
            _record_upload(conn, row, remote)


def _one(conn: psycopg.Connection, query: sql.Composable, params: tuple) -> tuple | None:
    with conn.cursor(row_factory=tuple_row) as cur:
        return cur.execute(query, params).fetchone()


def _claim_first_put(conn: psycopg.Connection, row: Record) -> datetime | None:
    """Record the first PUT, committed before it is sent so that a later 412 cannot pass for
    an older object. None when the row has moved (it loaded since the page was read) or another
    uploader claimed it first: that PUT may be in the bucket already, and only the next
    round, which reads its put_at, can tell."""
    claimed = _one(
        conn,
        sql.SQL(
            "UPDATE {} SET put_at = now()"
            " WHERE feed = %s AND name = %s AND sha256 = %s AND put_at IS NULL RETURNING put_at"
        ).format(sql.Identifier(row.source)),
        (row.feed, row.name, row.sha256),
    )
    return claimed[0] if claimed else None


# Where a row of each source may have moved meanwhile: ingest.store moves a failed original,
# with its upload state, to the published file or a correction once it loads.
_MOVED_TO = {"unloaded_originals": ("files", "file_versions")}


def _record_upload(conn: psycopg.Connection, row: Record, remote: str) -> None:
    for source in (row.source, *_MOVED_TO.get(row.source, ())):
        if _one(
            conn,
            sql.SQL(
                "UPDATE {} SET uploaded_at = now(), remote_sha256 = %s"
                " WHERE feed = %s AND name = %s AND sha256 = %s AND uploaded_at IS NULL RETURNING 1"
            ).format(sql.Identifier(source)),
            (remote, row.feed, row.name, row.sha256),
        ):
            return


def upload_loop(settings: Settings, stop: threading.Event) -> None:
    bucket = Bucket(settings.s3)
    while not stop.is_set():
        try:
            with db.connect(settings.database_url) as conn:
                upload_pending(conn, settings.originals_dir, bucket, stop)
        except psycopg.Error:
            log.exception("cannot process pending uploads")
        stop.wait(settings.round_seconds)


def check(conn: psycopg.Connection, root: Path, bucket: Bucket, day: date) -> list[str]:
    """Compare the union of the three inventories. Do not repair or mark anything uploaded."""
    problems = []
    with conn.cursor(row_factory=class_row(Record)) as cur:
        rows = cur.execute(_RECORDS + " WHERE day = %s", (day,)).fetchall()
    remote = bucket.keys(day.isoformat())
    local = set()
    for feed in root.iterdir():
        folder = feed / day.isoformat()
        if feed.is_symlink() or folder.is_symlink():
            problems.append(f"{folder}: unexpected symlink")
        elif folder.is_dir():
            local.update(
                f"originals/{feed.name}/{day}/{path.name}"
                for path in folder.iterdir()
                if not (path.name.startswith(".") and path.name.endswith(".part"))
            )
    for row in rows:
        try:
            path, key = row.local(root)
            local.discard(key)
            if not row.uploaded or row.remote_sha256 != row.sha256:
                problems.append(f"{key}: database upload missing or checksum differs")
            if key not in remote:
                problems.append(f"{key}: missing in S3")
            else:
                remote.remove(key)
                # The uploader required x-amz-meta-sha256 where it was due; read-only, this
                # cannot tell an object from before that metadata, so size and ETag suffice.
                bucket.verify(key, row.sha256, row.bytes, local_md5(path, row.sha256), legacy=True)
        except (OSError, ValueError, BotoCoreError, ClientError) as error:
            problems.append(f"{row.feed}/{row.name} {row.sha256}: {error}")
    problems.extend(f"{key}: unmatched local file" for key in sorted(local))
    problems.extend(f"{key}: unmatched S3 object" for key in sorted(remote))
    return problems


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Compare local originals, the database and S3 without writes."
    )
    parser.add_argument("day", type=date.fromisoformat, metavar="YYYY-MM-DD")
    day = parser.parse_args().day
    settings = load_or_exit()
    logs.setup(settings.secrets())
    if not settings.s3:
        parser.error("configure [s3] to compare originals")
    with db.connect(settings.database_url) as conn:
        problems = check(conn, settings.originals_dir, Bucket(settings.s3), day)
    for problem in problems:
        log.error("%s", problem)
    if problems:
        raise SystemExit(1)
    print(f"{day}: local originals, database and S3 agree")
