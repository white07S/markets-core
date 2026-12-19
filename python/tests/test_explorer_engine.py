"""The explorer against a store only `markets-engine` writes, compared with the same files taken in
by the collector (`markets-collect`'s tables): the parity fixtures of the Rust parser
(rust/crates/market-ingest/tests/fixtures/dmd), one database holding both.

The files are kept once, in one landing area, by the collector's own path (ingest.land and
ingest.store); the engine is then started on that same area and takes every kept file in on its
own (the documented way to bring kept originals into the engine), with a stand-in catalogue that
lists nothing. The API is then asked the same views twice: reading the collector's tables, and
reading the engine's store under a login granted `markets_read` and nothing else.

A day view is compared field by field. Every difference is listed in `DIFFERENCES` with why the
engine's answer differs by design; any other difference, or a listed one that no longer holds,
fails the test.

Needs MARKETS_TEST_DATABASE_URL (a TimescaleDB server where the four `markets_*` roles do not
exist; it creates and drops the database `markets_explorer_test`, those roles and two logins) and
MARKETS_TEST_ENGINE (the path of a built `markets-engine`). These tests are marked `engine`: CI's
`explorer` job runs them, after building the engine, and the `python` job leaves them out. With the
database named, a missing engine fails them rather than skipping them.
"""

import json
import math
import os
import shutil
import signal
import subprocess
import threading
import time
import urllib.request
from datetime import date
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import psycopg
import pytest
from fastapi.testclient import TestClient
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from psycopg.rows import dict_row

from markets_core import dmd, ingest, migrate
from markets_core.api import create_app
from markets_core.feeds import BY_ID
from markets_core.settings import ROOT, load

pytestmark = pytest.mark.engine

URL = os.environ.get("MARKETS_TEST_DATABASE_URL")
ENGINE = os.environ.get("MARKETS_TEST_ENGINE")
FIXTURES = ROOT / "rust" / "crates" / "market-ingest" / "tests" / "fixtures" / "dmd"
DATABASE = "markets_explorer_test"
ROLES = ("markets_ingest", "markets_read", "markets_publish", "markets_evict")
ENGINE_LOGIN, READER = "markets_explorer_engine", "markets_explorer_reader"
PASSWORD = "example-password"
DAY = date(2026, 1, 5)
FEEDS = sorted({p.parent.name for p in FIXTURES.glob("*/*.csv")})


def admin() -> psycopg.Connection:
    return psycopg.connect(URL, autocommit=True, connect_timeout=10)


def drop(c: psycopg.Connection) -> None:
    c.execute(f"DROP DATABASE IF EXISTS {DATABASE} WITH (FORCE)")
    for role in (ENGINE_LOGIN, READER, *ROLES):
        c.execute(f"DROP ROLE IF EXISTS {role}")


class EmptyCatalogue(BaseHTTPRequestHandler):
    """The DMD site, listing no file: the engine takes in only what the landing area keeps."""

    def do_GET(self) -> None:
        body = json.dumps({"result": {"initialPayloadResponse": {"fileDetails": {}}}}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args) -> None:
        pass

    def do_POST(self) -> None:
        """OpenFIGI's mapping API (names.openfigi_url): every ISIN an equity named `EXAMPLE <isin>`."""
        jobs = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        answers = [
            {
                "data": [
                    {
                        "name": f"EXAMPLE {job['idValue']}",
                        "marketSector": "Equity",
                        "securityType2": "Common Stock",
                    }
                ]
            }
            for job in jobs
        ]
        body = json.dumps(answers).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def free_port() -> int:
    server = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
    port = server.server_address[1]
    server.server_close()
    return port


def run_engine(tmp: Path, url: str, landing: Path) -> None:
    """`markets-engine migrate` as the database's owner, then the engine under a login holding
    `markets_ingest` only, until it is ready (every kept file committed and projected) and has
    named every ISIN it took in (through the stand-in's OpenFIGI), then stopped."""
    catalogue = ThreadingHTTPServer(("127.0.0.1", 0), EmptyCatalogue)
    threading.Thread(target=catalogue.serve_forever, daemon=True).start()
    port = free_port()
    parts = conninfo_to_dict(url)
    admin_password = parts.pop("password", None)

    def config(name: str, login: dict) -> Path:
        path = tmp / name
        path.write_text(
            f"[database]\nurl = '{make_conninfo(**login)}'\npassword_env = 'EXPLORER_TEST_PASSWORD'\n"
            f"[collector]\nfeeds = {json.dumps(FEEDS)}\nround_seconds = 1\n"
            f"dmd_url = 'http://127.0.0.1:{catalogue.server_address[1]}/api/web'\n"
            f"[originals]\ndir = '{landing}'\n[engine]\nport = {port}\n"
            f"[names]\nopenfigi_url = 'http://127.0.0.1:{catalogue.server_address[1]}/v3/mapping'\n"
        )
        return path

    owner = os.environ | {"MARKETS_CONFIG": str(config("owner.toml", parts))}
    owner["EXPLORER_TEST_PASSWORD"] = admin_password or "unused"
    try:
        done = subprocess.run(
            [ENGINE, "migrate"], check=False, env=owner, capture_output=True, text=True, timeout=120
        )
        assert done.returncode == 0, done.stderr
        with psycopg.connect(url, autocommit=True) as c:
            c.execute(f"CREATE ROLE {ENGINE_LOGIN} LOGIN PASSWORD '{PASSWORD}' IN ROLE markets_ingest")
        login = parts | {"user": ENGINE_LOGIN}
        env = os.environ | {"MARKETS_CONFIG": str(config("engine.toml", login))}
        env["EXPLORER_TEST_PASSWORD"] = PASSWORD
        log = tmp / "engine.log"
        with log.open("wb") as err:
            engine = subprocess.Popen([ENGINE], env=env, stderr=err)
            try:
                deadline = time.monotonic() + 120
                while not ready(port) or not named(url):
                    assert engine.poll() is None, log.read_text()[-4000:]
                    assert time.monotonic() < deadline, log.read_text()[-4000:]
                    time.sleep(0.2)
            finally:
                engine.send_signal(signal.SIGTERM)
                assert engine.wait(60) == 0, log.read_text()[-4000:]
    finally:
        catalogue.shutdown()


def named(url: str) -> bool:
    """Whether the engine has named every ISIN it queued."""
    with psycopg.connect(url, autocommit=True) as c:
        queued, done = c.execute(
            "SELECT count(*), count(*) FILTER (WHERE next_attempt IS NULL) FROM ingestion.name_queue"
        ).fetchone()
    return queued > 0 and queued == done


def ready(port: int) -> bool:
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/readyz", timeout=2) as r:
            return r.status == 200
    except OSError:
        return False


@pytest.fixture(scope="module")
def store(tmp_path_factory):
    """The database: the fixtures taken in by the collector, then by the engine from the same
    landing area. Yields the owner's URL and the reader's (granted `markets_read` only)."""
    if URL is None:
        pytest.skip("MARKETS_TEST_DATABASE_URL is not set")
    assert URL, "MARKETS_TEST_DATABASE_URL is empty"
    assert ENGINE, "MARKETS_TEST_ENGINE must name a built markets-engine for the engine tests"
    tmp = tmp_path_factory.mktemp("explorer")
    with admin() as c:
        held = c.execute("SELECT rolname FROM pg_roles WHERE rolname = ANY(%s)", [list(ROLES)]).fetchall()
        assert not held, f"the server already has the roles {held}: use one of its own"
        drop(c)
        c.execute(f"CREATE DATABASE {DATABASE}")
    url = make_conninfo(**(conninfo_to_dict(URL) | {"dbname": DATABASE}))
    landing = tmp / "originals"
    try:
        with psycopg.connect(url, autocommit=True, row_factory=dict_row) as c:
            c.execute("SET client_min_messages = warning")
            migrate.migrate(c, None)
            migrate.pause_jobs(
                c,
                [
                    r["job_id"]
                    for r in c.execute("SELECT job_id FROM timescaledb_information.jobs WHERE job_id >= 1000")
                ],
            )
            for csv in sorted(FIXTURES.glob("*/*.csv")):
                m = ingest.NAME.fullmatch(csv.name)
                ref = dmd.FileRef(csv.name, csv.name, m[2], f"{m[3]}:{m[4]}")
                ingest.store(c, ingest.land(landing, BY_ID[csv.parent.name], ref, csv.read_bytes()))
            for view in ("quotes_1m", "trades_1m"):
                c.execute(f"CALL refresh_continuous_aggregate('{view}', NULL, NULL)")
        run_engine(tmp, url, landing)
        with psycopg.connect(url, autocommit=True) as c:
            c.execute("SET client_min_messages = warning")
            migrate.grant_reading(c)  # markets-migrate after markets-engine migrate
            # The collector's names, as its own lookups would have given them from the same
            # stand-in: the two stores then name every instrument alike.
            c.execute(
                "INSERT INTO instruments (isin, status, name)"
                " SELECT isin, 'ok', 'EXAMPLE ' || isin FROM ingestion.name_queue"
                " ON CONFLICT (isin) DO UPDATE SET status = 'ok', name = excluded.name"
            )
            c.execute(f"CREATE ROLE {READER} LOGIN PASSWORD '{PASSWORD}' IN ROLE markets_read")
        reader = make_conninfo(**(conninfo_to_dict(url) | {"user": READER, "password": PASSWORD}))
        yield url, reader, tmp
    finally:
        with admin() as c:
            drop(c)
        shutil.rmtree(tmp, ignore_errors=True)


def client(tmp: Path, url: str, reader: str | None) -> TestClient:
    """The API on the collector's tables with the owner's login, or (`reader`) on the engine's
    store with the reader's: passwords through the environment, as a deployment gives them."""
    owner = conninfo_to_dict(url)
    env = {"OWNER_PASSWORD": owner.pop("password", None) or "unused"}
    text = f"[database]\nurl = '{make_conninfo(**owner)}'\npassword_env = 'OWNER_PASSWORD'\n"
    text += f"[collector]\nfeeds = {json.dumps(FEEDS)}\n"
    if reader is not None:
        login = conninfo_to_dict(reader)
        env["READER_PASSWORD"] = login.pop("password")
        text += (
            f"[api]\nstore = 'engine'\nurl = '{make_conninfo(**login)}'\npassword_env = 'READER_PASSWORD'\n"
        )
    path = tmp / ("engine.api.toml" if reader else "collector.api.toml")
    path.write_text(text)
    return TestClient(create_app(load(path, env)))


@pytest.fixture(scope="module")
def apis(store):
    """The API on the collector's tables (as before), and on the engine's store as a reader."""
    url, reader, tmp = store
    with client(tmp, url, None) as collector, client(tmp, url, reader) as engine:
        yield collector, engine


# --- Comparing two answers -------------------------------------------------------------------

# Fields only the engine's answers have.
ENGINE_ONLY = {"revision", "series", "scheme", "notations"}


def flatten(view, path: str = "") -> dict[str, object]:
    """A view as `path: value`. Lists of keyed things are keyed: instruments by ISIN (and
    currency), currencies and venues by name, activity by minute; an engine instrument whose
    ISIN and currency another series shares gets its venues in the key too."""
    out: dict[str, object] = {}
    if isinstance(view, dict):
        for k, v in view.items():
            if k not in ENGINE_ONLY:
                out |= flatten(v, f"{path}.{k}" if path else k)
        return out
    if isinstance(view, list) and path.endswith("items"):
        keys = [f"{i['isin']}|{i['currency']}" if "currency" in i else i["isin"] for i in view]
        for i, key in zip(view, keys, strict=True):
            out |= flatten(i, f"{path}[{key}|{i['venues']}]" if keys.count(key) > 1 else f"{path}[{key}]")
        return out
    if isinstance(view, list) and path.endswith(("by_currency", "by_venue", "activity", "gaps")):
        for i in view:
            key = i.get("currency", i.get("venue", i.get("t", i.get("from"))))
            out |= flatten(i, f"{path}[{key}]")
        return out
    out[path] = view
    return out


def same(a, b) -> bool:
    if isinstance(a, float | int) and isinstance(b, float | int) and not isinstance(a, bool):
        return math.isclose(a, b, rel_tol=1e-12, abs_tol=1e-12)
    return a == b


def differences(collector: dict, engine: dict) -> dict[str, tuple]:
    """Every path whose value differs, as (collector's, engine's); an instrument, currency, venue
    or minute on one side only is one entry, named by its key, with None on the other side."""
    a, b = flatten(collector), flatten(engine)
    out: dict[str, tuple] = {}
    for path in sorted(a.keys() | b.keys()):
        if path in a and path in b:
            if not same(a[path], b[path]):
                out[path] = (a[path], b[path])
            continue
        whole = path[: path.index("]") + 1] if "]" in path else path
        if whole not in out:
            side = {
                k.removeprefix(whole + "."): v
                for k, v in (a if path in a else b).items()
                if k.startswith(whole)
            }
            side = side.get(whole, side)
            if isinstance(side, dict) and "isin" in side:  # an instrument: what defines it
                side = {k: side[k] for k in ("trades", "updates", "volume", "vwap", "venues") if k in side}
            out[whole] = (side, None) if path in a else (None, side)
    return out


def views(apis, feed: str, path: str) -> tuple[dict, dict]:
    collector, engine = apis
    a = collector.get(f"/api/feeds/{feed}/{path}")
    b = engine.get(f"/api/feeds/{feed}/{path}")
    assert a.status_code == 200, a.text
    assert b.status_code == 200, b.text
    assert "markets-revision" not in a.headers
    assert b.headers["markets-revision"] == "6.0"
    return a.json(), b.json()


# --- Differences by design -------------------------------------------------------------------
#
# Why the engine's answer differs, per kind (DESIGN.md sections 3 and 6, the store's README):
#
# E  Trade figures are effective trades by execution time: a cancellation takes its trade out, an
#    amendment replaces it, and a report executed on another day counts on that day. The
#    collector counts every report as published, by publication time.
# N  Notional is cash turnover: Σ price × quantity of reports in monetary notation (MONE) only.
#    The collector multiplied every price by its quantity, percentages and yields included, and
#    reports that give no notation.
# P  A report without a publication time counts at its execution time; the collector placed it at
#    its file's minute.
# S  Instruments are series: an instrument priced in percent with no currency is a series of its
#    own (no currency is inferred), and a book or MIC of execution is part of a series' key.
# T  Times are the original clock floored to the microsecond, and a quote in the last nanosecond
#    of a minute stays in that minute; the collector's timestamps rounded it into the next.
# L  An instrument's `last` is the execution time of its last effective trade (the ranking is by
#    execution); the collector's is its last report's publication time.

DIFFERENCES: dict[str, dict[str, tuple]] = {
    "echo-eu-post": {
        "instruments.items[ZZ0000000040|EUR]": (
            {"trades": 3, "volume": 100010.0, "vwap": 0.25, "venues": "SINT XOFF"},
            None,
        ),  # S: a series per MIC of execution
        "instruments.items[ZZ0000000040|EUR|SINT]": (
            None,
            {"trades": 1, "volume": 100000.0, "vwap": 0.25, "venues": "SINT"},
        ),  # S: a series per MIC of execution
        "instruments.items[ZZ0000000040|EUR|XOFF]": (
            None,
            {"trades": 2, "volume": 10.0, "vwap": None, "venues": "XOFF"},
        ),  # S: a series per MIC of execution
        "instruments.items[ZZ0000000040|None].last": ("2026-01-05T10:04:10Z", "2026-01-05T10:03:10Z"),  # L
        "instruments.items[ZZ0000000073|EUR].change_pct": (0.0, None),  # E: T-1001, executed on 1 July 2025
        "instruments.items[ZZ0000000073|EUR].first_price": (19.5, None),  # E: T-1001, executed on 1 July 2025
        "instruments.items[ZZ0000000073|EUR].high": (19.5, None),  # E: T-1001, executed on 1 July 2025
        "instruments.items[ZZ0000000073|EUR].last": (
            "2026-01-05T10:02:10Z",
            "2026-01-05T10:01:10.123456Z",
        ),  # L
        "instruments.items[ZZ0000000073|EUR].last_price": (19.5, None),  # E: T-1001, executed on 1 July 2025
        "instruments.items[ZZ0000000073|EUR].low": (19.5, None),  # E: T-1001, executed on 1 July 2025
        "instruments.items[ZZ0000000073|EUR].notional": (136.5, None),  # N, E
        "instruments.items[ZZ0000000073|EUR].trades": (2, 1),  # E: T-1001, executed on 1 July 2025
        "instruments.items[ZZ0000000073|EUR].volume": (1507.0, 1500.0),  # E: T-1001, executed on 1 July 2025
        "instruments.items[ZZ0000000073|EUR].vwap": (19.5, None),  # E: T-1001, executed on 1 July 2025
        "instruments.total": (3, 4),  # S
        "summary.by_currency[EUR].notional": (25136.5, None),  # N, E
        "summary.by_currency[EUR].trades": (5, 4),  # E: T-1001, executed on 1 July 2025
        "summary.by_venue[XOFF].trades": (5, 4),  # E: T-1001, executed on 1 July 2025
        "summary.instruments": (2, 4),  # S
        "summary.quantity": (101517.0, 101510.0),  # E: T-1001, executed on 1 July 2025
    },
    "echo-uk-post": {
        "instruments.items[QZ1234567890|USD].last": ("2026-01-05T10:03:01Z", "2026-01-05T09:59:00Z"),  # L
        "instruments.items[ZZ0000000016|GBP].last": ("2026-01-05T10:03:02Z", "2026-01-05T10:02:59Z"),  # L
        "instruments.items[ZZ0000000065|GBP].last": ("2026-01-05T10:03:03Z", "2026-01-05T09:58:00Z"),  # L
        "instruments.items[ZZ0000000065|GBP].trades": (2, 1),  # E: E-0001 amended
        "instruments.items[ZZ0000000065|None].last": ("2026-01-05T10:03:05Z", "2026-01-05T10:01:00Z"),  # L
        "summary.by_currency[GBP].trades": (3, 2),  # E: E-0001 amended
        "summary.by_venue[XOFF].trades": (5, 4),  # E: E-0001 amended
        "summary.instruments": (3, 4),  # S: ZZ0000000065 in GBP and in no currency
    },
    "lse-post": {
        "instruments.items[ZZ0000000016|EUR].notional": (330.0, None),  # N
        "instruments.items[ZZ0000000016|GBP].notional": (2223.0, 606.25),  # N
        "instruments.items[ZZ0000000016|GBP].trades": (6, 4),  # E: T-0002 cancelled; P: T-0006
        "instruments.items[ZZ0000000016|GBP].volume": (301.0, 250.0),  # E: T-0002 cancelled; P: T-0006
        "instruments.items[ZZ0000000016|GBP].vwap": (
            11.059701492537313,
            10.708333333333334,
        ),  # E: T-0002 cancelled; P: T-0006
        "instruments.items[ZZ0000000057|GBP].notional": (1990.0, None),  # N
        "summary.activity[2026-01-05T10:01:00Z].n": (9, 8),  # P: T-0006
        "summary.by_currency[EUR].notional": (330.0, None),  # N
        "summary.by_currency[GBP].notional": (4213.0, 606.25),  # N
        "summary.by_currency[GBP].trades": (8, 6),  # E: T-0002 cancelled; P: T-0006
        "summary.by_venue[XLON].trades": (9, 7),  # E: T-0002 cancelled; P: T-0006
        "summary.instruments": (2, 3),  # S: ZZ0000000016 on two books
        "summary.quantity": (3331.0, 3280.0),  # E: T-0002 cancelled; P: T-0006
        "summary.rows": (9, 8),  # P: T-0006
    },
    "lse-pre": {
        "instruments.items[ZZ0000000016].last": ("2026-01-05T10:01:00Z", "2026-01-05T10:00:59.999999Z"),  # T
        "summary.activity[2026-01-05T10:00:00Z].n": (4, 5),  # T
        "summary.activity[2026-01-05T10:01:00Z].n": (2, 1),  # T
    },
    "trq-eu-post": {
        "instruments.items[ZZ0000000040|EUR]": (
            {"trades": 2, "volume": 200.0, "vwap": 20.25, "venues": "TQEA TQEX"},
            None,
        ),  # S: a series per MIC of execution
        "instruments.items[ZZ0000000040|EUR|TQEA]": (
            None,
            {"trades": 1, "volume": 100.0, "vwap": None, "venues": "TQEA"},
        ),  # S: a series per MIC of execution
        "instruments.items[ZZ0000000040|EUR|TQEX]": (
            None,
            {"trades": 1, "volume": 100.0, "vwap": 20.25, "venues": "TQEX"},
        ),  # S: a series per MIC of execution
        "instruments.items[ZZ0000000073|EUR]": (
            {"trades": 1, "volume": 7.0, "vwap": 19.5, "venues": "TQEM"},
            None,
        ),  # E: T-1001, executed on 1 July 2025
        "summary.by_currency[EUR].notional": (2161.5, 2025.0),  # E: T-1001, executed on 1 July 2025
        "summary.by_currency[EUR].trades": (3, 2),  # E: T-1001, executed on 1 July 2025
        "summary.by_venue[TQEM]": (
            {"venue": "TQEM", "trades": 1},
            None,
        ),  # E: T-1001, executed on 1 July 2025
        "summary.instruments": (2, 3),  # S
        "summary.quantity": (207.0, 200.0),  # E: T-1001, executed on 1 July 2025
    },
}


@pytest.mark.parametrize("feed", FEEDS)
def test_a_day_view_from_the_engine_is_the_collectors_but_for_the_listed_differences(apis, feed):
    collector, engine = views(apis, feed, f"day?day={DAY}&limit=500")
    assert engine["revision"] == {"batch": 6, "reviews": 0}
    for part in ("summary", "coverage", "instruments"):
        assert engine[part]["revision"] == engine["revision"]
    found = differences(collector, engine)
    if os.environ.get("EXPLORER_TEST_DUMP"):
        Path(os.environ["EXPLORER_TEST_DUMP"], f"{feed}.json").write_text(
            json.dumps(found, indent=1, default=str)
        )
    assert found == DIFFERENCES.get(feed, {}), json.dumps(found, indent=1, default=str)
    # The coverage and the columns are the same for every feed: one minute file each.
    assert collector["coverage"] == {k: v for k, v in engine["coverage"].items() if k != "revision"}
    assert collector["summary"]["columns"] == engine["summary"]["columns"]


def test_a_window_shorter_than_a_day_reads_the_minutes(apis):
    """From the minute rows, not the day's: the same counts as the collector's where the files
    agree (the quotes), and the window's minutes only."""
    collector, engine = views(apis, "lse-pre", f"summary?day={DAY}&start=10:00&end=10:01")
    assert engine["revision"] == {"batch": 6, "reviews": 0}
    assert (engine["rows"], engine["instruments"]) == (5, 3)  # the 10:00:59.999999999 quote included (T)
    assert (collector["rows"], collector["instruments"]) == (4, 3)
    assert [a["t"] for a in engine["activity"]] == ["2026-01-05T10:00:00Z"]
    _, ranked = views(apis, "lse-pre", f"instruments?day={DAY}&start=10:01&end=10:02")
    assert [(i["isin"], i["updates"]) for i in ranked["items"]] == [("ZZ0000000040", 1)]


def all_rows(api: TestClient, feed: str, query: str = "") -> tuple[int, list[list]]:
    """Every row of the day, page by page forwards; checks the pages backwards give the same."""
    page = api.get(f"/api/feeds/{feed}/rows?day={DAY}&limit=2{query}").json()
    pages = [page]
    while page["next"]:
        page = api.get(f"/api/feeds/{feed}/rows?day={DAY}&limit=2{query}&cursor={page['next']}").json()
        pages.append(page)
    back = [api.get(f"/api/feeds/{feed}/rows?day={DAY}&limit=2{query}&cursor={page['last']}").json()]
    while back[-1]["prev"]:
        back.append(
            api.get(f"/api/feeds/{feed}/rows?day={DAY}&limit=2{query}&cursor={back[-1]['prev']}").json()
        )
    rows = [r for p in pages for part in p["parts"] for r in part["rows"]]
    assert rows == [r for p in reversed(back) for part in p["parts"] for r in part["rows"]]
    return pages[0]["total"], rows


@pytest.mark.parametrize("feed", FEEDS)
def test_the_rows_of_a_day_are_the_lines_published_that_day(apis, feed):
    """Paged forwards and backwards, every line once with its file's columns: the collector's
    lines, but for the one report without a publication time, which counts at its execution
    (P), and lines the collector kept that the engine's parser refused."""
    collector, engine = apis
    total, rows = all_rows(engine, feed)
    v1_total, v1_rows = all_rows(collector, feed)
    assert total == len(rows)
    moved = {"lse-post": [r for r in v1_rows if r[3] == "T-0006"]}.get(feed, [])
    assert sorted(map(json.dumps, rows)) == sorted(json.dumps(r) for r in v1_rows if r not in moved)
    assert v1_total == len(v1_rows)


def test_one_series_rows_in_one_currency(apis):
    _, engine = apis
    ranked = engine.get(
        f"/api/feeds/lse-post/instruments?day={DAY}&q=ZZ0000000016&sort=isin&desc=false"
    ).json()
    gbp = next(i for i in ranked["items"] if i["currency"] == "GBP")
    total, rows = all_rows(engine, "lse-post", f"&series={gbp['series']}&currency=GBP")
    # As published: the cancellation counts as a row; T-0006 is on 31 December (P).
    assert total == len(rows) and {r[3] for r in rows} >= {"T-0001", "T-0002", "T-0005"}
    assert all(r[10] == "GBP" and r[8] == "ZZ0000000016" for r in rows)
    assert not all_rows(engine, "lse-post", f"&series={gbp['series']}&currency=EUR")[1]


def test_candles_of_a_series(apis):
    _, engine = apis
    ranked = engine.get(f"/api/feeds/lse-post/instruments?day={DAY}&q=ZZ0000000057").json()
    (bond,) = ranked["items"]
    r = engine.get(f"/api/feeds/lse-post/candles?day={DAY}&series={bond['series']}&currency=GBP")
    assert r.status_code == 200 and r.headers["markets-revision"] == "6.0"
    assert [(c["t"], c["open"], c["close"]) for c in r.json()] == [("2026-01-05T10:01:00Z", 99.5, 99.5)]
    quotes = engine.get(f"/api/feeds/lse-pre/instruments?day={DAY}&q=ZZ0000000016").json()["items"][0]
    bars = engine.get(f"/api/feeds/lse-pre/candles?day={DAY}&series={quotes['series']}&interval=5m").json()
    assert [(b["t"], b["open"], b["volume"]) for b in bars] == [("2026-01-05T10:00:00Z", 100.25, 3.0)]
    assert (
        engine.get(f"/api/feeds/lse-post/candles?day={DAY}&isin=ZZ0000000057&currency=GBP").status_code == 400
    )
    assert engine.get(f"/api/feeds/lse-post/candles?day={DAY}&series={bond['series']}").status_code == 400
    # Another feed's series has no bars here.
    assert (
        engine.get(f"/api/feeds/lse-post/candles?day={DAY}&series={quotes['series']}&currency=GBP").json()
        == []
    )


def test_a_cursor_of_one_store_is_refused_by_the_other(apis):
    collector, engine = apis
    a = collector.get(f"/api/feeds/lse-post/rows?day={DAY}&limit=2").json()
    b = engine.get(f"/api/feeds/lse-post/rows?day={DAY}&limit=2").json()
    assert collector.get(f"/api/feeds/lse-post/rows?day={DAY}&cursor={b['next']}").status_code == 422
    assert engine.get(f"/api/feeds/lse-post/rows?day={DAY}&cursor={a['next']}").status_code == 422


def test_the_days_before_the_boundary_come_from_the_collector_under_the_reader_login(store):
    """With `api.collector_before`, one API under the reader's login: 31 December (the engine
    has a report there, the collector none) and earlier from the collector's tables, granted to
    `markets_read` by markets-migrate; 5 January and later from the engine's store."""
    _, reader, tmp = store
    login = conninfo_to_dict(reader)
    password = login.pop("password")
    path = tmp / "boundary.toml"
    path.write_text(
        f"[database]\nurl = '{make_conninfo(**login)}'\npassword_env = 'P'\n"
        f"[collector]\nfeeds = {json.dumps(FEEDS)}\n[api]\nstore = 'engine'\ncollector_before = '{DAY}'\n"
    )
    with TestClient(create_app(load(path, {"P": password}))) as api:
        feeds = {f["id"]: f for f in api.get("/api/feeds").json()}
        assert [d["day"] for d in feeds["lse-post"]["days"]] == ["2026-01-05"]  # not 31 December
        assert feeds["lse-post"]["days"][0]["revision"] == {"batch": 6, "reviews": 0}
        r = api.get("/api/feeds/lse-post/day?day=2025-12-31")
        assert r.status_code == 200 and "markets-revision" not in r.headers and "revision" not in r.json()
        assert r.json()["summary"]["rows"] == 0
        assert api.get(f"/api/feeds/lse-post/day?day={DAY}").json()["revision"] == {"batch": 6, "reviews": 0}
    path.write_text(path.read_text().replace(f"'{DAY}'", "'2026-01-06'"))
    with TestClient(create_app(load(path, {"P": password}))) as api:
        days = {f["id"]: f["days"] for f in api.get("/api/feeds").json()}
        assert [(d["day"], d["files"], d["rows"]) for d in days["lse-post"]] == [("2026-01-05", 1, 9)]
        assert "revision" not in days["lse-post"][0]


def test_the_reader_login_reads_and_cannot_write(store):
    _, reader, _ = store
    with psycopg.connect(reader, autocommit=True) as c:
        for table in ("serving_v2.feed_day", "market.trade_reports", "ingestion.heads", "files", "quotes"):
            ok = c.execute(
                "SELECT has_table_privilege(%s, 'SELECT'), has_table_privilege(%s, 'INSERT')", [table, table]
            ).fetchone()
            assert ok == (True, False), table


def test_the_rows_of_an_evicted_day_are_refused(store, apis):
    """An eviction in force for the day: its rows are in the archive only, which the explorer
    does not read; the day's figures still come from the serving tables."""
    url, _, _ = store
    _, engine = apis
    day = (DAY - date(1970, 1, 1)).days
    with psycopg.connect(url, autocommit=True) as c, c.transaction():
        c.execute(
            "INSERT INTO ingestion.releases (last_batch, first_batch, release_id) VALUES (6, 1, 'r-1-6')"
        )
        c.execute(
            "INSERT INTO ingestion.evictions (day, through_batch, evicted_ns, quote_rows, trade_rows, late_rows)"
            " VALUES (%s, 6, 0, 1, 0, 0)",
            [day],
        )
    try:
        r = engine.get(f"/api/feeds/lse-pre/rows?day={DAY}")
        assert r.status_code == 409 and "evicted" in r.text
        assert engine.get(f"/api/feeds/lse-pre/day?day={DAY}").json()["summary"]["rows"] == 6
    finally:
        with psycopg.connect(url, autocommit=True) as c, c.transaction():
            c.execute("DELETE FROM ingestion.evictions")
            c.execute("DELETE FROM ingestion.releases")


def test_an_engine_only_database_names_its_instruments_from_the_reference_data(store):
    """Without the collector's tables (here: without the right to read its `instruments`), every
    instrument still has the name the engine recorded (ref.isin_names_as_of)."""
    url, _, tmp = store
    with psycopg.connect(url, autocommit=True) as c:
        c.execute("REVOKE SELECT ON instruments FROM markets_read")
    try:
        _, reader, _ = store
        with client(tmp, url, reader) as engine:
            for feed in FEEDS:
                items = engine.get(f"/api/feeds/{feed}/day?day={DAY}").json()["instruments"]["items"]
                assert items, feed
                assert all(i["name"] == f"EXAMPLE {i['isin']}" for i in items if i["scheme"] == "isin"), items
                assert all(i["ticker"] is None for i in items), items
            # A search finds an instrument by its name.
            found = engine.get(f"/api/feeds/lse-pre/instruments?day={DAY}&q=EXAMPLE ZZ0000000016").json()
            assert found["items"] and {i["isin"] for i in found["items"]} == {"ZZ0000000016"}
    finally:
        with psycopg.connect(url, autocommit=True) as c:
            c.execute("GRANT SELECT ON instruments TO markets_read")


def test_without_either_table_there_are_no_names_and_it_still_answers(store):
    """Neither the collector's names nor the reference data's readable: no names, no failure."""
    url, _, tmp = store
    with psycopg.connect(url, autocommit=True) as c:
        c.execute("REVOKE SELECT ON instruments FROM markets_read")
        c.execute("REVOKE SELECT ON ref.instrument_detail FROM markets_read")
    try:
        _, reader, _ = store
        with client(tmp, url, reader) as engine:
            items = engine.get(f"/api/feeds/lse-pre/day?day={DAY}").json()["instruments"]["items"]
            assert items and all(i["name"] is None for i in items)
    finally:
        with psycopg.connect(url, autocommit=True) as c:
            c.execute("GRANT SELECT ON instruments TO markets_read")
            c.execute("GRANT SELECT ON ref.instrument_detail TO markets_read")
