"""markets-bench: how fast the API answers the explorer, as p50 and p95 per call.

`markets-bench generate` fills the configured database with synthetic days: for each feed, day
and minute of a session, one minute file in which every instrument quotes or trades once, taken
in through the collector's own path (ingest.store), so the rows, the serving summaries and the
per-minute aggregates are what real files would make. Its files are named `BNCH-...`; it refuses
a database that holds any other file, so it can never mix made-up rows into a deployment's.

`markets-bench run` replays the explorer's calls against a running API over HTTP and reports,
per call, p50 and p95 against its target (TARGETS), as a Markdown table and optionally as JSON.
It only reads, so it can run against any API, also while files are being taken in. With
`--load-days` it takes in further synthetic days itself while it measures.
"""

import argparse
import hashlib
import json
import logging
import math
import random
import sys
import threading
from collections.abc import Iterable
from dataclasses import dataclass, field
from datetime import UTC, date, datetime, timedelta
from pathlib import Path
from time import perf_counter
from typing import Protocol

import httpx
import psycopg
from psycopg.rows import tuple_row

from markets_core import db, dmd, ingest, logs
from markets_core.feeds import BY_ID, Feed
from markets_core.settings import load_or_exit

log = logging.getLogger("markets_core.bench")

# The explorer's calls and how fast each should answer, at p95, in milliseconds. Four tiers:
# a small table read, a page or one instrument, a whole day's first paint or a search, and a
# window inside a day, which sums the per-minute aggregates.
TARGETS: dict[str, int] = {
    "coverage": 10,
    "rows": 50,
    "rows_next": 50,
    "rows_last": 50,
    "rows_instrument": 50,
    "instruments_page": 50,
    "candles": 50,
    "feeds": 100,
    "day": 100,
    "instruments_search": 100,
    "window_summary": 250,
    "window_instruments": 250,
}

PREFIX = "BNCH"  # the venue part of a synthetic file's name
SESSION_START = 8 * 60  # minute of the UTC day the synthetic session opens
MAX_MINUTES = 24 * 60 - SESSION_START
PRE_HEADER = (
    "distributionTime;instrumentIdentificationCode;bidLimitPrice;bidLimitSize;offerLimitPrice;offerLimitSize"
)
POST_HEADER = (
    "publicationDateAndTime;tradingDateAndTime;instrumentIdentificationCode;mifidPrice;mifidQuantity;"
    "priceCurrency;venueOfExecution;transactionIdentificationCode;mifidFlags"
)


# --- The synthetic data -------------------------------------------------------------------------


def isin(i: int) -> str:
    """A made-up ISIN: country code ZZ, which no country has."""
    return f"ZZ{i:010d}"


def file_name(feed: Feed, day: date, minute: int) -> str:
    return f"{PREFIX}-{feed.kind}-{day.isoformat()}T{minute // 60:02d}_{minute % 60:02d}.csv"


def day_files(feed: Feed, day: date, instruments: int, minutes: int, seed: int) -> Iterable[tuple[str, str]]:
    """One synthetic day of `feed`: (name, text) per minute file, `minutes` of them from 08:00 UTC,
    each with one line per instrument. Prices walk randomly from a start per instrument; the same
    arguments give the same files. Every tenth instrument trades in EUR, the others in GBP."""
    rng = random.Random(f"{seed}/{feed.id}/{day}")
    prices = [rng.uniform(1, 500) for _ in range(instruments)]
    midnight = datetime(day.year, day.month, day.day, tzinfo=UTC)
    for m in range(SESSION_START, SESSION_START + minutes):
        lines = [PRE_HEADER if feed.kind == "pre" else POST_HEADER]
        for i in range(instruments):
            prices[i] = max(0.01, prices[i] * (1 + rng.gauss(0, 0.001)))
            at = (midnight + timedelta(minutes=m, microseconds=rng.randrange(60_000_000))).strftime(
                "%Y-%m-%dT%H:%M:%S.%fZ"
            )
            p = prices[i]
            if feed.kind == "pre":
                spread = p * rng.uniform(0.0002, 0.002)
                lines.append(
                    f"{at};{isin(i)};{p - spread / 2:.4f};{rng.randrange(1, 5000)};"
                    f"{p + spread / 2:.4f};{rng.randrange(1, 5000)}"
                )
            else:
                currency = "EUR" if i % 10 == 9 else "GBP"
                venue = "XOFF" if rng.random() < 0.2 else "XLON"
                lines.append(
                    f"{at};{at};{isin(i)};{p:.4f};{rng.randrange(1, 2000)};{currency};{venue};"
                    f"B-{day:%Y%m%d}-{m:04d}-{i:06d};,,,,,,"
                )
        yield file_name(feed, day, m), "\n".join(lines) + "\n"


@dataclass
class Loaded:
    """What a generator took in so far; `first` is set once a file is in."""

    files: int = 0
    rows: int = 0
    first: threading.Event = field(default_factory=threading.Event, repr=False, compare=False)

    def add(self, rows: int) -> None:
        self.files += 1
        self.rows += rows
        self.first.set()


class NotSynthetic(RuntimeError):
    """The database holds files markets-bench did not make, or already holds a day it would."""


def check_target(conn: psycopg.Connection, feeds: list[Feed], days: list[date]) -> None:
    """Refuses a database holding any file not named by markets-bench, or any file of the feeds
    and days to be generated: synthetic rows never go next to real ones, nor twice into a day."""
    cur = conn.cursor(row_factory=tuple_row)
    other = cur.execute(
        "SELECT feed, name FROM files WHERE name NOT LIKE %s LIMIT 1", [f"{PREFIX}-%"]
    ).fetchone()
    if other:
        raise NotSynthetic(
            f"the database holds files markets-bench did not make (such as {other[0]} {other[1]});"
            " generate into a database of its own"
        )
    held = cur.execute(
        "SELECT feed, day FROM files WHERE feed = ANY(%s) AND day = ANY(%s) ORDER BY day, feed LIMIT 1",
        [[f.id for f in feeds], days],
    ).fetchone()
    if held:
        raise NotSynthetic(f"{held[0]} already holds {held[1]}; choose other days")


def generate(
    conn: psycopg.Connection,
    feeds: list[Feed],
    days: list[date],
    instruments: int,
    minutes: int,
    seed: int = 0,
    stop: threading.Event | None = None,
    loaded: Loaded | None = None,
) -> Loaded:
    """Takes in `days` × `feeds` synthetic days (`day_files`) through ingest.store, then brings the
    per-minute aggregates up to date over them. Stops between two files once `stop` is set.
    `loaded` counts as it goes, for a caller in another thread. `conn` must be in autocommit."""
    check_target(conn, feeds, days)
    loaded = loaded if loaded is not None else Loaded()
    files = (
        (d, feed, *f) for d in days for feed in feeds for f in day_files(feed, d, instruments, minutes, seed)
    )
    for d, feed, name, text in files:
        if stop is not None and stop.is_set():
            break
        content = text.encode()
        m = ingest.NAME.fullmatch(name)
        ref = dmd.FileRef(name, name, d.isoformat(), f"{m[3]}:{m[4]}")
        original = ingest.Original(feed, ref, content, hashlib.sha256(content).hexdigest(), datetime.now(UTC))
        parsed = ingest.store(conn, original)
        loaded.add(len(parsed.rows) if parsed else 0)
    log.info("synthetic days taken in: %d files, %d rows", loaded.files, loaded.rows)
    if days:
        # The aggregates' own policy refreshes only recent days; generated history is refreshed here.
        for view in ("quotes_1m", "trades_1m"):
            conn.execute(
                f"CALL refresh_continuous_aggregate('{view}', %s::timestamptz, %s::timestamptz)",
                [_midnight(min(days)), _midnight(max(days) + timedelta(days=1))],
            )
    return loaded


def _midnight(d: date) -> datetime:
    return datetime(d.year, d.month, d.day, tzinfo=UTC)


def next_days(conn: psycopg.Connection, feeds: list[Feed], n: int) -> list[date]:
    """The `n` days after the newest synthetic day of `feeds`, or the `n` days ending yesterday
    (UTC) when there is none."""
    newest = (
        conn.cursor(row_factory=tuple_row)
        .execute(
            "SELECT max(day) FROM files WHERE feed = ANY(%s) AND name LIKE %s",
            [[f.id for f in feeds], f"{PREFIX}-%"],
        )
        .fetchone()[0]
    )
    first = newest + timedelta(days=1) if newest else datetime.now(UTC).date() - timedelta(days=n)
    return [first + timedelta(days=i) for i in range(n)]


# --- The replay ---------------------------------------------------------------------------------


@dataclass
class Samples:
    """What one run measured: per call, the seconds each answer took, and the failures; how many
    feed-days the measured rounds visited; and, when a load ran, how many measured rounds it
    spanned from their first call to their last."""

    times: dict[str, list[float]] = field(default_factory=lambda: {name: [] for name in TARGETS})
    errors: dict[str, list[str]] = field(default_factory=lambda: {name: [] for name in TARGETS})
    rounds: int = 0
    visits: int = 0
    rounds_under_load: int | None = None


class Load(Protocol):
    """Writing that a replay measures under: started when the measured rounds begin, active
    while it is still writing."""

    def start(self) -> None: ...

    def active(self) -> bool: ...


def _hhmm(minute: int) -> str:
    return f"{minute // 60:02d}:{minute % 60:02d}"


class Replay:
    """The explorer's calls, as a person opening days in it makes them, against one API."""

    def __init__(self, client: httpx.Client, samples: Samples, measure: bool = True):
        self.client = client
        self.samples = samples
        self.measure = measure

    def get(self, name: str, path: str, params: dict | None = None) -> dict | list | None:
        """One call, timed: the answer's JSON, or None when it failed (recorded)."""
        started = perf_counter()
        try:
            response = self.client.get(f"/api{path}", params=params)
            body = response.json() if response.is_success else None
            took = perf_counter() - started
        except (httpx.HTTPError, ValueError) as e:
            self.samples.errors[name].append(f"{path}: {type(e).__name__}")
            return None
        if body is None:
            self.samples.errors[name].append(f"{path}: HTTP {response.status_code}")
            return None
        if self.measure:
            self.samples.times[name].append(took)
        return body

    def feeds(self) -> list[dict]:
        return self.get("feeds", "/feeds") or []

    def visit(self, feed: dict, day: dict) -> None:
        """One feed and day: the whole day (one call), then what the explorer asks next: another
        page and order of instruments, a search, an hour's window, the coverage, one instrument's
        candles and rows, and rows paged by cursor from the first page to the next and the last."""
        f, d = feed["id"], day["day"]
        base = f"/feeds/{f}"
        whole = self.get("day", f"{base}/day", {"day": d, "limit": 100})
        top = (whole or {}).get("instruments", {}).get("items") or [{}]
        isin, currency = top[0].get("isin"), top[0].get("currency")
        other_sort = "spread_bps" if feed["kind"] == "pre" else "vwap"
        self.get(
            "instruments_page",
            f"{base}/instruments",
            {"day": d, "sort": other_sort, "desc": "false", "limit": 100, "offset": 100},
        )
        self.get(
            "instruments_search", f"{base}/instruments", {"day": d, "q": (isin or "ZZ")[-5:], "limit": 100}
        )
        first = _minute_of(day.get("first")) or 0
        window = {"day": d, "start": _hhmm(first), "end": _hhmm(min(first + 60, 24 * 60))}
        self.get("window_summary", f"{base}/summary", window)
        self.get("window_instruments", f"{base}/instruments", window | {"limit": 100})
        self.get("coverage", f"{base}/coverage", {"day": d})
        one = {"day": d} | ({"isin": isin} if isin else {})
        if feed["kind"] == "post":
            one["currency"] = currency or ""
        if isin:
            self.get("candles", f"{base}/candles", one | {"interval": "1m"})
            self.get("rows_instrument", f"{base}/rows", one | {"limit": 100})  # as the explorer's panel
        page = self.get("rows", f"{base}/rows", {"day": d, "limit": 200}) or {}
        if page.get("next"):
            self.get("rows_next", f"{base}/rows", {"day": d, "limit": 200, "cursor": page["next"]})
        if page.get("last"):
            self.get("rows_last", f"{base}/rows", {"day": d, "limit": 200, "cursor": page["last"]})


def _minute_of(hhmmss: str | None) -> int | None:
    if not hhmmss:
        return None
    h, m = hhmmss.split(":")[:2]
    return int(h) * 60 + int(m)


def replay(
    client: httpx.Client, rounds: int, warmup: int = 1, seed: int = 0, load: Load | None = None
) -> Samples:
    """`warmup` unmeasured rounds, then `rounds` measured ones. A round asks for the feeds, then
    visits one day of each feed that holds any, chosen at random (`seed`) from those listed when
    the run began; a failure of that first listing is recorded like any other. `load`, if given,
    is started just before the first measured round, and each measured round is counted as
    under load when the load was active both before its first call and after its last."""
    samples = Samples(rounds=rounds)
    rng = random.Random(seed)
    listed = Replay(client, samples, measure=False).feeds()
    with_days = [f for f in listed if f.get("days")]
    for r in range(warmup + rounds):
        measured = r >= warmup
        if measured and r == warmup and load is not None:
            load.start()
            samples.rounds_under_load = 0
        loaded_before = load is not None and load.active()
        player = Replay(client, samples, measure=measured)
        player.feeds()
        for feed in with_days:
            player.visit(feed, rng.choice(feed["days"]))
            samples.visits += measured
        if measured and loaded_before and load.active():
            samples.rounds_under_load += 1
    return samples


# --- The report ---------------------------------------------------------------------------------


def percentile(values: list[float], p: float) -> float:
    """The nearest-rank percentile: the smallest value with at least p% of the values at or below it."""
    ordered = sorted(values)
    return ordered[max(0, math.ceil(p / 100 * len(ordered)) - 1)]


def report(samples: Samples, fail_over: float | None, require_every_call: bool = False) -> dict:
    """Per call: the number of answers, p50, p95 and the slowest in ms, its target, whether p95
    is within it, and the failures. `ok` is false, with the reasons in `failure`, when a call
    failed; when no feed-day was visited (nothing listed, or the listing failed); with
    `fail_over`, when a p95 exceeds that many times its target (the gate CI uses); with
    `require_every_call`, when a call was never measured; and when a load ran but did not span
    every measured round. Limits are compared with the unrounded times."""
    calls, failure = [], []
    for name, target in TARGETS.items():
        times = [t * 1000 for t in samples.times[name]]
        p95 = percentile(times, 95) if times else None
        calls.append(
            {
                "call": name,
                "target_ms": target,
                "n": len(times),
                "p50_ms": round(percentile(times, 50), 2) if times else None,
                "p95_ms": None if p95 is None else round(p95, 2),
                "max_ms": round(max(times), 2) if times else None,
                "within_target": None if p95 is None else p95 <= target,
                "errors": samples.errors[name],
            }
        )
        if samples.errors[name]:
            failure.append(f"{name}: {len(samples.errors[name])} failed")
        if fail_over is not None and p95 is not None and p95 > fail_over * target:
            failure.append(f"{name}: p95 {p95:.2f} ms is over {fail_over:g} times its target of {target} ms")
    if samples.visits == 0:
        failure.append("no feed-day was visited: the API listed no feed with days, or the listing failed")
    unmeasured = [c["call"] for c in calls if c["n"] == 0]
    if require_every_call and unmeasured:
        failure.append(f"never measured: {', '.join(unmeasured)}")
    if samples.rounds_under_load is not None and samples.rounds_under_load < samples.rounds:
        failure.append(
            f"the load spanned {samples.rounds_under_load} of {samples.rounds} measured rounds;"
            " give it more days, or measure fewer rounds"
        )
    return {
        "ok": not failure,
        "failure": failure,
        "fail_over": fail_over,
        "rounds": samples.rounds,
        "visits": samples.visits,
        "rounds_under_load": samples.rounds_under_load,
        "unmeasured": unmeasured,
        "calls": calls,
    }


def table(result: dict) -> str:
    """The report as a Markdown table, readable in a terminal and in a CI summary."""
    out = [
        "| call | target ms | n | p50 ms | p95 ms | max ms | p95 within target | errors |",
        "|---|--:|--:|--:|--:|--:|---|--:|",
    ]
    for c in result["calls"]:
        within = {None: "-", True: "yes", False: "no"}[c["within_target"]]
        cells = [c[k] if c[k] is not None else "-" for k in ("p50_ms", "p95_ms", "max_ms")]
        out.append(
            f"| {c['call']} | {c['target_ms']} | {c['n']} | {cells[0]} | {cells[1]} | {cells[2]} | {within}"
            f" | {len(c['errors'])} |"
        )
    return "\n".join(out)


# --- The command --------------------------------------------------------------------------------


def _feeds(ids: list[str] | None, configured: Iterable[Feed]) -> list[Feed]:
    """The feeds named, or the first pre-trade and the first post-trade feed configured."""
    if ids:
        unknown = [i for i in ids if i not in BY_ID]
        if unknown:
            raise SystemExit(f"markets-bench: unknown feed {', '.join(unknown)}; known: {', '.join(BY_ID)}")
        return [BY_ID[i] for i in ids]
    configured = list(configured)
    picked = [next((f for f in configured if f.kind == kind), None) for kind in ("pre", "post")]
    return [f for f in picked if f is not None]


def _positive(value: str) -> int:
    n = int(value)
    if n < 1:
        raise argparse.ArgumentTypeError("must be 1 or more")
    return n


def _minutes(value: str) -> int:
    n = _positive(value)
    if n > MAX_MINUTES:
        raise argparse.ArgumentTypeError(f"at most {MAX_MINUTES} (the session opens at 08:00 UTC)")
    return n


def _non_negative(value: str) -> int:
    n = int(value)
    if n < 0:
        raise argparse.ArgumentTypeError("must be 0 or more")
    return n


def _factor(value: str) -> float:
    """A gate's factor: a finite number above 0, so the gate can fail (nan never compares)."""
    try:
        f = float(value)
    except ValueError:
        raise argparse.ArgumentTypeError("must be a number above 0") from None
    if not (math.isfinite(f) and f > 0):
        raise argparse.ArgumentTypeError("must be a finite number above 0")
    return f


def _api_url(value: str) -> str:
    """The API's base URL. Never echoed in an error, and refused when it holds a user, password,
    query or fragment: the URL is logged with each request, so a credential would be shown."""
    try:
        url = httpx.URL(value)
    except httpx.InvalidURL:
        raise argparse.ArgumentTypeError("not a URL") from None
    if url.scheme not in ("http", "https") or not url.host:
        raise argparse.ArgumentTypeError("must be an http:// or https:// URL with a host")
    if url.userinfo or url.query or url.fragment:
        raise argparse.ArgumentTypeError("must not hold a user, a password, a query or a fragment")
    return value


def _parser() -> argparse.ArgumentParser:
    shape = argparse.ArgumentParser(add_help=False)
    shape.add_argument(
        "--instruments", type=_positive, default=100, help="instruments per feed (default 100)"
    )
    shape.add_argument(
        "--minutes",
        type=_minutes,
        default=60,
        help="minute files per feed and day, from 08:00 UTC (default 60)",
    )
    shape.add_argument(
        "--feeds",
        nargs="+",
        metavar="FEED",
        help="feeds to fill (default: the first pre-trade and post-trade feed of markets.toml)",
    )
    shape.add_argument("--seed", type=int, default=0, help="the same seed gives the same data (default 0)")

    parser = argparse.ArgumentParser(
        prog="markets-bench", description="Measure how fast the API answers the explorer's calls."
    )
    commands = parser.add_subparsers(dest="command", required=True)
    gen = commands.add_parser(
        "generate",
        parents=[shape],
        help="fill the configured database with synthetic days",
        description="Take synthetic days into the database markets.toml names, through the collector's "
        "path. Refuses a database holding files it did not make.",
    )
    gen.add_argument("--days", type=_positive, required=True, help="days per feed")
    gen.add_argument(
        "--first-day",
        type=date.fromisoformat,
        help="the first day (YYYY-MM-DD); default: the days ending yesterday, UTC",
    )

    run = commands.add_parser(
        "run",
        parents=[shape],
        help="replay the explorer's calls against an API and report p50 and p95",
        description="Replay the explorer's calls against a running API and report p50 and p95 per call. "
        "Exits 1 when a call fails, or (--fail-over) when a p95 is too far over its target.",
    )
    run.add_argument(
        "--url",
        type=_api_url,
        default="http://127.0.0.1:8000",
        help="the API (default http://127.0.0.1:8000)",
    )
    run.add_argument("--rounds", type=_positive, default=20, help="measured rounds (default 20)")
    run.add_argument("--warmup", type=_non_negative, default=1, help="unmeasured rounds first (default 1)")
    run.add_argument("--json", type=Path, metavar="PATH", help="also write the report as JSON here")
    run.add_argument(
        "--fail-over",
        type=_factor,
        metavar="FACTOR",
        help="exit 1 when a call's p95 exceeds FACTOR times its target (1 = the target itself)",
    )
    run.add_argument(
        "--load-days",
        type=_positive,
        metavar="N",
        help="meanwhile take in N further synthetic days into the database markets.toml names",
    )
    run.add_argument(
        "--require-every-call",
        action="store_true",
        help="exit 1 when a call was never measured (such as rows_next when every day fits one page)",
    )
    run.add_argument("--timeout", type=float, default=30, help="seconds one call may take (default 30)")
    return parser


class Loader:
    """Takes in further synthetic days (`generate`) in a thread, from `start` until it has taken
    in all of them or `finish` stops it between two files."""

    def __init__(
        self, conn: psycopg.Connection, feeds: list[Feed], days: list[date], args: argparse.Namespace
    ):
        check_target(conn, feeds, days)  # refuse before measuring, not in the thread
        self.loaded = Loaded()
        self._stop, self._done = threading.Event(), threading.Event()

        def work() -> None:
            try:
                generate(
                    conn, feeds, days, args.instruments, args.minutes, args.seed, self._stop, self.loaded
                )
                self._done.set()
            finally:  # an error is printed by the thread, and `finish` fails the run
                conn.close()

        self._thread = threading.Thread(target=work, name="markets-bench-load", daemon=True)

    def start(self) -> None:
        """Starts the thread and returns once its first file is in, or once it has ended without
        one, so that measuring begins while files are actually being taken in."""
        self._thread.start()
        while not self.loaded.first.wait(0.05) and self._thread.is_alive():
            pass

    def active(self) -> bool:
        """Taking files in: at least one is in, and the thread has not ended."""
        return self.loaded.first.is_set() and self._thread.is_alive()

    def finish(self) -> Loaded:
        self._stop.set()
        if self._thread.ident is not None:
            self._thread.join()
        if not self._done.is_set():
            raise SystemExit("markets-bench: taking in the synthetic days failed (above)")
        return self.loaded


def _loader(args: argparse.Namespace) -> Loader:
    settings = load_or_exit()
    logs.setup(settings.secrets())
    # httpx logs every request's URL at INFO: noise between the tables, and no place for a URL.
    logging.getLogger("httpx").setLevel(logging.WARNING)
    feeds = _feeds(args.feeds, settings.feeds)
    conn = db.connect(settings.database_url)
    try:
        return Loader(conn, feeds, next_days(conn, feeds, args.load_days), args)
    except NotSynthetic as e:
        conn.close()
        raise SystemExit(f"markets-bench: {e}") from None


def main(argv: list[str] | None = None) -> None:
    args = _parser().parse_args(argv)
    if args.command == "generate":
        settings = load_or_exit()
        logs.setup(settings.secrets())
        feeds = _feeds(args.feeds, settings.feeds)
        first = args.first_day or datetime.now(UTC).date() - timedelta(days=args.days)
        days = [first + timedelta(days=i) for i in range(args.days)]
        with db.connect(settings.database_url) as conn:
            try:
                loaded = generate(conn, feeds, days, args.instruments, args.minutes, args.seed)
            except NotSynthetic as e:
                raise SystemExit(f"markets-bench: {e}") from None
        print(
            f"{loaded.files} files, {loaded.rows} rows: {', '.join(f.id for f in feeds)}, {days[0]} to {days[-1]}"
        )
        return

    loader = _loader(args) if args.load_days else None
    with httpx.Client(base_url=args.url, timeout=args.timeout) as client:
        samples = replay(client, args.rounds, args.warmup, args.seed, loader)
    result = report(samples, args.fail_over, args.require_every_call) | {"warmup": args.warmup}
    if loader is not None:
        # What was taken in by the end of the last measured round; the load started with the first.
        during = Loaded(loader.loaded.files, loader.loaded.rows)
        loader.finish()
        result["loaded_meanwhile"] = {"files": during.files, "rows": during.rows}
    print(table(result))
    if loader is not None:
        print(
            f"\nTaken in while measuring: {during.files} files, {during.rows} rows;"
            f" the load spanned {samples.rounds_under_load} of {samples.rounds} measured rounds."
        )
    for reason in result["failure"]:
        print(f"markets-bench: {reason}", file=sys.stderr)
    if args.json:
        args.json.write_text(json.dumps(result, indent=2) + "\n")
    if not result["ok"]:
        sys.exit(1)


if __name__ == "__main__":
    main()
