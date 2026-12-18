"""The collector: takes in every DMD minute file of the configured feeds as it appears (and the
two days the site keeps, on first start), keeping each file's original bytes before loading it,
and names ISINs from OpenFIGI on the side.

Run with `markets-collect`; it runs until stopped.
"""

import logging
import threading
from concurrent.futures import ThreadPoolExecutor

import httpx
import psycopg

from markets_core import db, dmd, logs, names, originals
from markets_core.dmd import Client, DownloadError, FileRef, files
from markets_core.feeds import Feed
from markets_core.ingest import store
from markets_core.settings import Settings, load_or_exit

log = logging.getLogger("markets_core.collect")
ROUND = 400  # files per round, so that a backfill shows up as it goes


def missing(conn: psycopg.Connection, client: Client, feeds: tuple[Feed, ...]) -> list[tuple[Feed, FileRef]]:
    """The minute files in the catalogue not yet taken in, oldest first."""
    have = {(f, n) for f, n in conn.execute("SELECT feed, name FROM files WHERE day >= current_date - 3")}
    catalogue = client.catalogue()
    todo = [
        (f, r) for f in feeds for r in files(catalogue, f) if not r.archive and (f.id, r.name) not in have
    ]
    return sorted(todo, key=lambda fr: (fr[1].date, fr[1].time or ""))


def take(settings: Settings, client: Client, feed: Feed, ref: FileRef) -> None:
    content = client.content(ref)
    _, sha256 = originals.keep(settings.originals_dir, feed.id, ref.date, ref.name, content)
    with db.connect(settings.database_url) as conn:
        parsed = store(conn, feed, ref.name, dmd.text(ref, content), sha256)
    if parsed is None:
        log.info("%s %s: already in", feed.id, ref.name)
    elif parsed.problems:
        found = ", ".join(f"{kind} x{n}" for kind, n in sorted(parsed.problems.items()))
        log.warning("%s %s: %d rows; %s", feed.id, ref.name, len(parsed.rows), found)
    else:
        log.info("%s %s: %d rows", feed.id, ref.name, len(parsed.rows))


def refresh(conn: psycopg.Connection, done: list[tuple[Feed, FileRef]]) -> None:
    """Brings the per-minute aggregates up to date for the minutes just taken in, so that the
    explorer reads them and not the rows. (Trades are bucketed by publication, which can fall in
    the next minute after the file's; two minutes of margin cover it.)"""
    for kind, view in (("pre", "quotes_1m"), ("post", "trades_1m")):
        minutes = [f"{r.date}T{r.time}:00Z" for f, r in done if f.kind == kind]
        if minutes:
            conn.execute(
                f"CALL refresh_continuous_aggregate('{view}', %s::timestamptz,"
                " %s::timestamptz + INTERVAL '2 minutes')",
                [min(minutes), max(minutes)],
            )


def files_loop(settings: Settings, stop: threading.Event) -> None:
    client = Client(dmd.http_client(settings.user_agent))
    with ThreadPoolExecutor(settings.concurrency) as pool:
        while not stop.is_set():
            try:
                with db.connect(settings.database_url) as conn:
                    todo = missing(conn, client, settings.feeds)
                for i in range(0, len(todo), ROUND):
                    batch = todo[i : i + ROUND]
                    log.info("%d files to take in, %d in this round", len(todo) - i, len(batch))
                    futures = [pool.submit(take, settings, client, feed, ref) for feed, ref in batch]
                    done = []
                    for (feed, ref), f in zip(batch, futures, strict=True):
                        try:
                            f.result()
                            done.append((feed, ref))
                        except DownloadError as e:  # happens now and then; no traceback needed
                            log.warning("%s; it is tried again on the next round", e)
                        except Exception:
                            log.exception(
                                "%s %s failed; it is tried again on the next round", feed.id, ref.name
                            )
                    with db.connect(settings.database_url) as conn:
                        refresh(conn, done)
            except Exception:
                log.exception("the round failed")
            stop.wait(settings.round_seconds)


def names_loop(settings: Settings, stop: threading.Event) -> None:
    http = httpx.Client(headers={"User-Agent": settings.user_agent})
    while not stop.is_set():
        try:
            with db.connect(settings.database_url) as conn:
                n = names.resolve_some(conn, http, settings.openfigi_key)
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

    for loop in (files_loop, names_loop):
        threading.Thread(target=run, args=(loop,), daemon=True).start()
    try:
        ended.wait()  # the loops run until stopped, so a loop that returns has failed
    finally:
        stop.set()
    raise SystemExit("markets-collect: a collector loop stopped (see the log); exiting")


if __name__ == "__main__":
    main()
