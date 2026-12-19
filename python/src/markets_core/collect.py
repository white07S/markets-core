"""The collector: takes in every DMD minute file of the configured feeds as it appears (and the
two days the site keeps, on first start), keeping each file's original bytes before loading it,
and names ISINs from OpenFIGI on the side.

Run with `markets-collect`; it runs until stopped.
"""

import json
import logging
import os
import tempfile
import threading
from bisect import bisect_right
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, date, datetime, timedelta
from pathlib import Path

import httpx
import psycopg
from psycopg.rows import tuple_row

from markets_core import db, dmd, logs, names, uploads
from markets_core.dmd import Client, DownloadError, FileRef, files
from markets_core.feeds import FEEDS, Feed
from markets_core.ingest import land, store
from markets_core.settings import Settings, load_or_exit

log = logging.getLogger("markets_core.collect")
ROUND = 400  # files per round, so that a backfill shows up as it goes


type FileKey = tuple[str, str]  # feed id, logical name


def _resume(path: Path) -> FileKey:
    """A missing or unreadable position must never hold up new files."""
    try:
        if path.parent.is_symlink():
            raise OSError("originals directory is a symbolic link")
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW), "rb") as f:
            match json.load(f):
                case [str(feed), str(name)]:
                    return feed, name
                case _:
                    raise ValueError("expected a feed and file name")
    except FileNotFoundError:
        pass  # first start
    except (OSError, ValueError) as e:
        log.warning("cannot resume rechecks from %s (%s), starting over", path, e)
    return "", ""


def _save_position(path: Path, after: FileKey) -> None:
    """Replace the last completed round's position atomically."""
    if path.parent.is_symlink() or path.is_symlink():
        raise OSError(f"{path}: refusing a symbolic link")
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".recheck-", suffix=".part")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(after, f)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    finally:
        Path(tmp).unlink(missing_ok=True)


def discover(
    conn: psycopg.Connection, client: Client, settings: Settings, today: date, after: FileKey
) -> tuple[list[tuple[Feed, FileRef]], FileKey]:
    """New minute files first, then a rotating slice of recent claims. Look up all listed
    days so an older claim outside the recheck window cannot look like a new file. A daily
    archive repeats its day's minute files, so it is only counted, never taken in."""
    catalogue = client.catalogue()
    listed = {}
    days = {}
    archives_listed = 0
    for feed in settings.feeds:
        for ref in files(catalogue, feed):
            if ref.daily_archive:
                archives_listed += 1
                continue
            key = (feed.id, ref.name)
            try:
                days[key] = date.fromisoformat(ref.date)
            except ValueError:
                log.warning("%s %s: invalid catalogue date %r", feed.id, ref.name, ref.date)
                continue
            listed[key] = (feed, ref)
    log.debug("archives_listed=%d, left out of the files to take in", archives_listed)
    with conn.cursor(row_factory=tuple_row) as cur:
        have = set(
            cur.execute(
                "SELECT feed, name FROM files WHERE feed = ANY(%s) AND day = ANY(%s)",
                [[f.id for f in settings.feeds], list(set(days.values()))],
            )
        )
    todo = [item for key, item in listed.items() if key not in have]
    todo.sort(key=lambda fr: (fr[1].date, fr[1].time or ""))

    earliest = today - timedelta(days=settings.recheck_days - 1)
    recent = sorted(key for key in listed.keys() & have if earliest <= days[key] <= today)
    start = bisect_right(recent, after)
    checks = (recent[start:] + recent[:start])[: settings.rechecks_per_round]
    todo.extend(listed[key] for key in checks)
    return todo, checks[-1] if checks else after


def take(settings: Settings, client: Client, feed: Feed, ref: FileRef) -> bool:
    """Return whether this file added rows to the published view."""
    original = land(settings.originals_dir, feed, ref, client.content(ref))
    with db.connect(settings.database_url) as conn:
        parsed = store(conn, original)
    if parsed is None:
        return False
    if parsed.problems:
        found = ", ".join(f"{kind} x{n}" for kind, n in sorted(parsed.problems.items()))
        log.warning("%s %s: %d rows; %s", feed.id, ref.name, len(parsed.rows), found)
    else:
        log.info("%s %s: %d rows", feed.id, ref.name, len(parsed.rows))
    return True


# The per-minute aggregate each kind of feed is read through.
AGGREGATE = {"pre": "quotes_1m", "post": "trades_1m"}


def refresh_pending(conn: psycopg.Connection) -> None:
    """Brings the per-minute aggregates up to date over every file they do not cover yet
    (`files.aggregated_at` null), so that the explorer reads them and not the rows, and marks those
    files covered. One aggregate at a time: a refresh that fails leaves its own files pending for
    the next call, without holding back the other's. (Trades are bucketed by publication, which can
    fall in the next minute after the file's; two minutes of margin cover it.)"""
    cur = conn.cursor(row_factory=tuple_row)
    for kind, view in AGGREGATE.items():
        feeds = [f.id for f in FEEDS if f.kind == kind]
        # The files are named, not re-selected when marked: one taken in meanwhile is not covered.
        start, end, ids, names = cur.execute(
            "SELECT min((day + coalesce(minute, time '00:00')) AT TIME ZONE 'UTC'),"
            " max((day + coalesce(minute, time '23:59')) AT TIME ZONE 'UTC'), array_agg(feed), array_agg(name)"
            " FROM files WHERE aggregated_at IS NULL AND feed = ANY(%s)",
            [feeds],
        ).fetchone()
        if start is None:
            continue
        cur.execute(
            f"CALL refresh_continuous_aggregate('{view}', %s::timestamptz, %s::timestamptz + INTERVAL '2 minutes')",
            [start, end],
        )
        cur.execute(
            "UPDATE files f SET aggregated_at = now() FROM unnest(%s::text[], %s::text[]) AS p(feed, name)"
            " WHERE f.feed = p.feed AND f.name = p.name",
            [ids, names],
        )


def refresh_logged(conn: psycopg.Connection) -> None:
    """`refresh_pending`, logged when it fails rather than stopping the round: the files stay
    pending and the next call tries again."""
    try:
        refresh_pending(conn)
    except psycopg.Error:
        log.exception("refreshing the aggregates failed; will retry")


def files_loop(settings: Settings, stop: threading.Event) -> None:
    client = Client(dmd.http_client(settings.user_agent), settings.dmd_url)
    position = settings.originals_dir / ".recheck.json"
    after = _resume(position)
    with ThreadPoolExecutor(settings.concurrency) as pool:
        while not stop.is_set():
            try:
                with db.connect(settings.database_url) as conn:
                    refresh_logged(conn)  # also what an earlier round failed to refresh
                    todo, last = discover(conn, client, settings, datetime.now(UTC).date(), after)
                for i in range(0, len(todo), ROUND):
                    batch = todo[i : i + ROUND]
                    log.info("%d files to take in, %d in this round", len(todo) - i, len(batch))
                    futures = [pool.submit(take, settings, client, feed, ref) for feed, ref in batch]
                    done = []
                    for (feed, ref), f in zip(batch, futures, strict=True):
                        try:
                            if f.result():
                                done.append((feed, ref))
                        except DownloadError as e:  # happens now and then; no traceback needed
                            log.warning("%s; will retry when next scheduled", e)
                        except Exception:
                            log.exception("%s %s failed; will retry when next scheduled", feed.id, ref.name)
                    if done:
                        with db.connect(settings.database_url) as conn:
                            refresh_logged(conn)
                # Advance past individual failures so one bad file cannot stall the rotation.
                if last != after:
                    after = last
                    try:
                        _save_position(position, after)
                    except OSError:
                        log.exception("cannot save recheck position to %s", position)
            except Exception:
                log.exception("the round failed")
            stop.wait(settings.round_seconds)


def names_loop(settings: Settings, stop: threading.Event) -> None:
    http = httpx.Client(headers={"User-Agent": settings.user_agent})
    while not stop.is_set():
        try:
            with db.connect(settings.database_url) as conn:
                n = names.resolve_some(conn, http, settings.openfigi_key, url=settings.openfigi_url)
            if n:
                log.info("named %d instruments", n)
        except Exception:
            log.exception("naming failed")
        stop.wait(5)


def main() -> None:
    settings = load_or_exit()
    logs.setup(settings.secrets())
    logging.getLogger("httpx").setLevel(logging.WARNING)
    log.info("feeds: %s; originals in %s", ", ".join(f.id for f in settings.feeds), settings.originals_dir)
    stop, ended = threading.Event(), threading.Event()

    def run(loop) -> None:
        try:
            loop(settings, stop)
        finally:
            ended.set()

    loops = [files_loop, names_loop]
    if settings.s3:
        loops.append(uploads.upload_loop)
    for loop in loops:
        threading.Thread(target=run, args=(loop,), daemon=True).start()
    try:
        ended.wait()  # the loops run until stopped, so a loop that returns has failed
    finally:
        stop.set()
    raise SystemExit("markets-collect: a collector loop stopped (see the log); exiting")


if __name__ == "__main__":
    main()
