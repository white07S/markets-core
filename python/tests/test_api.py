from contextlib import nullcontext
from dataclasses import replace
from datetime import UTC, datetime, time

from fastapi.testclient import TestClient

from markets_core import queries
from markets_core.api import create_app
from markets_core.feeds import BY_ID
from markets_core.settings import ROOT, load

BASE = load(ROOT / "examples" / "minimal.toml", {})


class FakePool:
    def connection(self):
        return nullcontext(None)


def client(**settings) -> TestClient:
    return TestClient(create_app(replace(BASE, **settings), pool=FakePool()))


def test_healthz_answers_ok():
    answer = client().get("/healthz")
    assert answer.status_code == 200 and answer.text == "ok\n"


def test_a_window_reaches_the_query_with_both_bounds(monkeypatch):
    seen = {}

    def fake(conn, feed, start, end):
        seen["window"] = (feed.id, start.strftime("%H:%M"), end.strftime("%H:%M"))
        return {}

    monkeypatch.setattr(queries, "summary", fake)
    r = client().get("/api/feeds/lse-pre/summary?day=2026-01-05&start=14:00&end=15:30")
    assert r.status_code == 200 and seen["window"] == ("lse-pre", "14:00", "15:30")


def test_only_the_configured_feeds_are_listed_and_served(monkeypatch):
    monkeypatch.setattr(queries, "days", lambda conn: {"lse-post": [{"day": "2026-01-05"}]})
    c = client(feeds=(BY_ID["lse-post"],))
    assert [f["id"] for f in c.get("/api/feeds").json()] == ["lse-post"]
    assert c.get("/api/feeds/lse-pre/summary?day=2026-01-05").status_code == 404


def test_a_bad_window_or_interval_is_refused():
    c = client()
    assert c.get("/api/feeds/lse-pre/summary?day=2026-01-05&start=25:00").status_code == 422
    assert c.get("/api/feeds/lse-pre/summary?day=9999-12-31").status_code == 422
    assert c.get("/api/feeds/lse-pre/candles?day=2026-01-05&isin=ZZ0000000001&interval=2m").status_code == 400


def test_the_explorer_and_a_deployments_theme_are_served(tmp_path):
    web = tmp_path / "dist"
    (web / "assets").mkdir(parents=True)
    (web / "index.html").write_text("<!doctype html><title>explorer</title>")
    (web / "theme.css").write_text("/* none */")
    own = tmp_path / "own.css"
    own.write_text(":root { --accent: #000; }")

    built = client(web_dir=web)
    assert "explorer" in built.get("/feeds/anything").text
    assert built.get("/theme.css").text == "/* none */"

    themed = client(web_dir=web, theme_css=own)
    r = themed.get("/theme.css")
    assert r.text == ":root { --accent: #000; }" and r.headers["content-type"].startswith("text/css")


def test_the_glossary_explains_flags_and_venues():
    g = client().get("/api/glossary").json()
    assert g["flags"]["CANC"] == "Cancellation" and "XLON" in g["mics"] and g["notes"]


def test_trade_candles_are_asked_for_in_one_currency(monkeypatch):
    seen = []
    monkeypatch.setattr(queries, "candles", lambda conn, f, isin, ccy, s, e, iv: seen.append(ccy) or [])
    c = client()
    base = "/api/feeds/lse-post/candles?day=2026-01-05&isin=ZZ0000000001"
    assert c.get(base).status_code == 400
    assert c.get(base + "&currency=EUR").status_code == 200
    assert c.get(base + "&currency=").status_code == 200  # trades that state no currency
    assert c.get("/api/feeds/lse-pre/candles?day=2026-01-05&isin=ZZ0000000001").status_code == 200
    assert seen == ["EUR", "", None]


def test_rows_are_paged_by_the_cursor_of_an_earlier_answer(monkeypatch):
    seen = []

    def fake(conn, feed, start, end, isin, limit, cursor, currency):
        seen.append(cursor)
        return {}

    monkeypatch.setattr(queries, "rows", fake)
    key = queries.RowKey(datetime(2026, 1, 5, 10, 0, 1, 7, tzinfo=UTC), "XLON-pre-2026-01-05T10_00.csv", 3)
    token = queries.cursor_token(queries.Cursor(False, key))
    c = client()
    assert c.get("/api/feeds/lse-pre/rows?day=2026-01-05").status_code == 200
    assert c.get(f"/api/feeds/lse-pre/rows?day=2026-01-05&cursor={token}").status_code == 200
    assert seen == [None, queries.Cursor(False, key)]
    # A file name the database could not take as a parameter is refused here, not failed on there.
    odd = [queries.cursor_token(queries.Cursor(False, key._replace(file=f))) for f in ("a\x00b", "a\ud800b")]
    for bad in ("3", "x" * 1025, queries.cursor_token(queries.Cursor(False, None)), *odd):
        assert c.get(f"/api/feeds/lse-pre/rows?day=2026-01-05&cursor={bad}").status_code == 422
    assert len(seen) == 2


def test_coverage_is_served_per_feed_and_day(monkeypatch):
    seen = []

    def fake(conn, feed, day):
        seen.append((feed.id, day.isoformat()))
        return queries.coverage_of({time(10, 0): True, time(10, 3): False})

    monkeypatch.setattr(queries, "coverage", fake)
    c = client()
    r = c.get("/api/feeds/lse-post/coverage?day=2026-01-05")
    assert r.status_code == 200 and seen == [("lse-post", "2026-01-05")]
    assert r.json() == {
        "first": "10:00:00",
        "last": "10:03:00",
        "expected": 4,
        "seen": 1,
        "empty": 1,
        "missing": 2,
        "gaps": [{"from": "10:01:00", "to": "10:02:00"}],
    }
    assert c.get("/api/feeds/lse-post/coverage").status_code == 422
    assert c.get("/api/feeds/lse-post/coverage?day=2026-13-01").status_code == 422
    assert c.get("/api/feeds/no-such/coverage?day=2026-01-05").status_code == 404


def test_coverage_of_the_last_day_of_the_calendar_is_refused():
    assert client().get("/api/feeds/lse-post/coverage?day=9999-12-31").status_code == 422


def test_a_whole_day_is_served_in_one_call(monkeypatch):
    seen = []
    monkeypatch.setattr(
        queries, "day", lambda conn, feed, day, limit: seen.append((feed.id, str(day), limit)) or {}
    )
    c = client()
    assert c.get("/api/feeds/lse-pre/day?day=2026-01-05").status_code == 200
    assert c.get("/api/feeds/lse-post/day?day=2026-01-05&limit=25").status_code == 200
    assert seen == [("lse-pre", "2026-01-05", 100), ("lse-post", "2026-01-05", 25)]
    assert c.get("/api/feeds/lse-pre/day?day=2026-01-05&limit=501").status_code == 422
    assert c.get("/api/feeds/lse-pre/day").status_code == 422
    assert c.get("/api/feeds/no-such/day?day=2026-01-05").status_code == 404


def test_a_whole_day_of_the_last_day_of_the_calendar_is_refused():
    assert client().get("/api/feeds/lse-post/day?day=9999-12-31").status_code == 422
