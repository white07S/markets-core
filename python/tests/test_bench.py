"""markets-bench without a database or a network: the synthetic files, the replay against a fake
API, and the report and its gate. tests/test_database.py generates into a real database and
replays against the real API."""

import argparse
import time
from datetime import date

import httpx
import pytest

from markets_core import bench, ingest
from markets_core.feeds import BY_ID

PRE, POST = BY_ID["lse-pre"], BY_ID["lse-post"]


@pytest.mark.parametrize("feed", [PRE, POST])
def test_synthetic_files_parse_cleanly_one_line_per_instrument(feed):
    files = list(bench.day_files(feed, date(2026, 1, 5), instruments=7, minutes=3, seed=1))
    assert [name for name, _ in files] == [f"BNCH-{feed.kind}-2026-01-05T08_0{m}.csv" for m in range(3)]
    for name, text in files:
        parsed = ingest.parse(text, feed, name)
        assert len(parsed.rows) == 7 and not parsed.problems
        assert {r[2] if feed.kind == "pre" else r[4] for r in parsed.rows} == {
            bench.isin(i) for i in range(7)
        }
    assert files == list(bench.day_files(feed, date(2026, 1, 5), instruments=7, minutes=3, seed=1))
    assert files != list(bench.day_files(feed, date(2026, 1, 5), instruments=7, minutes=3, seed=2))


def test_trades_come_in_two_currencies_and_stay_in_their_minute():
    (name, text), *_ = bench.day_files(POST, date(2026, 1, 5), instruments=20, minutes=1, seed=0)
    parsed = ingest.parse(text, POST, name)
    assert {r[8] for r in parsed.rows} == {"GBP", "EUR"}
    assert all(r[0].startswith("2026-01-05T08:00:") for r in parsed.rows)


class FakeApi:
    """Answers the explorer's calls with the shapes the API gives, and records them."""

    def __init__(self, fail: str | None = None):
        self.fail = fail
        self.seen: list[httpx.URL] = []

    def __call__(self, request: httpx.Request) -> httpx.Response:
        self.seen.append(request.url)
        path = request.url.path
        if self.fail and path.endswith(self.fail):
            return httpx.Response(500, text="boom")
        if path == "/api/feeds":
            day = {"day": "2026-01-05", "first": "08:00:00", "last": "08:59:00"}
            return httpx.Response(
                200,
                json=[
                    {"id": "lse-pre", "kind": "pre", "days": [day]},
                    {"id": "lse-post", "kind": "post", "days": [day]},
                    {"id": "trq-uk-pre", "kind": "pre", "days": []},
                ],
            )
        if path.endswith("/day"):
            item = {"isin": "ZZ0000000001", "currency": "EUR" if "post" in path else None}
            return httpx.Response(200, json={"summary": {}, "coverage": {}, "instruments": {"items": [item]}})
        if path.endswith("/rows"):
            return httpx.Response(200, json={"parts": [], "next": "N", "prev": None, "last": "L"})
        return httpx.Response(200, json={})


def fake_client(api: FakeApi) -> httpx.Client:
    return httpx.Client(transport=httpx.MockTransport(api), base_url="http://api.example.com")


def test_the_replay_makes_every_call_for_each_feed_with_days():
    api = FakeApi()
    samples = bench.replay(fake_client(api), rounds=3, warmup=1)
    # Two feeds with days, three measured rounds; /feeds once a round.
    assert {name: len(t) for name, t in samples.times.items()} == {
        name: 3 if name == "feeds" else 6 for name in bench.TARGETS
    }
    assert not any(samples.errors.values())
    assert not any("trq-uk-pre/" in str(u) for u in api.seen)

    def asked(suffix: str) -> list[httpx.QueryParams]:
        return [u.params for u in api.seen if u.path.endswith(suffix)]

    assert {p.get("cursor") for p in asked("/rows")} == {None, "N", "L"}
    windows = asked("/summary")
    assert windows and all((p["start"], p["end"]) == ("08:00", "09:00") for p in windows)
    # Trade candles are asked for in the instrument's currency, quotes' without one.
    assert {p.get("currency") for p in asked("lse-post/candles")} == {"EUR"}
    assert {p.get("currency") for p in asked("lse-pre/candles")} == {None}


def test_a_failed_call_is_recorded_not_timed_and_fails_the_report():
    samples = bench.replay(fake_client(FakeApi(fail="/coverage")), rounds=2, warmup=0)
    assert samples.times["coverage"] == [] and len(samples.errors["coverage"]) == 4
    assert all("HTTP 500" in e for e in samples.errors["coverage"])
    result = bench.report(samples, fail_over=None)
    assert not result["ok"]
    assert "| coverage | 10 | 0 | - | - | - | - | 4 |" in bench.table(result)


def test_an_unreachable_api_is_an_error_per_call():
    def refuse(request):
        raise httpx.ConnectError("refused", request=request)

    client = httpx.Client(transport=httpx.MockTransport(refuse), base_url="http://api.example.com")
    samples = bench.replay(client, rounds=1, warmup=0)
    # The first listing, then the round's own.
    assert samples.errors["feeds"] == ["/feeds: ConnectError"] * 2
    assert not any(samples.times.values())


def test_percentiles_are_nearest_rank():
    values = [float(v) for v in range(1, 21)]  # 1 .. 20
    assert bench.percentile(values, 50) == 10
    assert bench.percentile(values, 95) == 19
    assert bench.percentile(values, 100) == 20
    assert bench.percentile([7.0], 95) == 7


def samples_at(ms: float) -> bench.Samples:
    s = bench.Samples(rounds=10, visits=20)
    for name in bench.TARGETS:
        s.times[name] = [ms / 1000] * 20
    return s


def test_the_gate_fails_only_beyond_its_factor_of_each_target():
    # 20 ms: over the 10 ms target of coverage, within every other.
    result = bench.report(samples_at(20), fail_over=None)
    by_call = {c["call"]: c for c in result["calls"]}
    assert result["ok"]
    assert by_call["coverage"]["within_target"] is False and by_call["day"]["within_target"] is True
    assert by_call["coverage"]["p95_ms"] == 20
    assert bench.report(samples_at(20), fail_over=2)["ok"]
    assert not bench.report(samples_at(20), fail_over=1.5)["ok"]


def test_the_default_feeds_are_the_first_pre_and_post_trade_feeds_configured():
    trq_pre, trq_post = BY_ID["trq-uk-pre"], BY_ID["trq-uk-post"]
    assert bench._feeds(None, [PRE, trq_pre, trq_post, POST]) == [PRE, trq_post]
    assert bench._feeds(None, [POST]) == [POST]
    assert bench._feeds(["trq-uk-pre"], [PRE]) == [trq_pre]
    with pytest.raises(SystemExit, match="unknown feed nope"):
        bench._feeds(["nope"], [PRE])


def test_minutes_beyond_the_day_are_refused(capsys):
    with pytest.raises(SystemExit):
        bench.main(["generate", "--days", "1", "--minutes", str(bench.MAX_MINUTES + 1)])
    assert "at most 960" in capsys.readouterr().err


class FirstFeedsFail(FakeApi):
    """Answers 503 to the first /feeds, then as FakeApi."""

    def __call__(self, request):
        if request.url.path == "/api/feeds" and not any(u.path == "/api/feeds" for u in self.seen):
            self.seen.append(request.url)
            return httpx.Response(503, text="starting")
        return super().__call__(request)


def test_a_failed_discovery_fails_the_run_though_later_calls_answer():
    samples = bench.replay(fake_client(FirstFeedsFail()), rounds=3, warmup=0)
    result = bench.report(samples, fail_over=None)
    assert not result["ok"]
    assert samples.errors["feeds"] == ["/feeds: HTTP 503"]


class NoDays(FakeApi):
    def __call__(self, request):
        if request.url.path == "/api/feeds":
            self.seen.append(request.url)
            return httpx.Response(200, json=[{"id": "lse-pre", "kind": "pre", "days": []}])
        return super().__call__(request)


def test_an_api_without_days_fails_the_run():
    result = bench.report(bench.replay(fake_client(NoDays()), rounds=3, warmup=0), fail_over=None)
    assert not result["ok"] and result["visits"] == 0


class OnePage(FakeApi):
    """Rows that fit one page: no next page to ask for."""

    def __call__(self, request):
        if request.url.path.endswith("/rows"):
            self.seen.append(request.url)
            return httpx.Response(200, json={"parts": [], "next": None, "prev": None, "last": "L"})
        return super().__call__(request)


def test_every_call_can_be_required():
    samples = bench.replay(fake_client(OnePage()), rounds=2, warmup=0)
    assert samples.times["rows_next"] == []
    assert bench.report(samples, fail_over=None)["ok"]
    result = bench.report(samples, fail_over=None, require_every_call=True)
    assert not result["ok"] and result["unmeasured"] == ["rows_next"]


def test_one_instruments_rows_are_asked_a_page_as_the_explorer_does():
    api = FakeApi()
    bench.replay(fake_client(api), rounds=1, warmup=0)
    sizes = {u.params["limit"] for u in api.seen if u.path.endswith("/rows") and "isin" in u.params}
    assert sizes == {"100"}


def test_the_gate_compares_p95_before_rounding():
    s = bench.Samples(rounds=10, visits=20)
    s.times["coverage"] = [0.020004] * 20  # 20.004 ms: over twice the 10 ms target
    assert not bench.report(s, fail_over=2)["ok"]


class FakeLoad:
    """A load that is started by the replay and stays active for `calls` requests after."""

    def __init__(self, api: FakeApi, calls: int):
        self.api, self.calls, self.started_after = api, calls, None
        self.files = 0

    def start(self) -> None:
        self.started_after = len(self.api.seen)

    def active(self) -> bool:
        return self.started_after is not None and len(self.api.seen) - self.started_after < self.calls


def test_the_load_starts_when_measuring_does_and_overlap_is_counted_per_round():
    api = FakeApi()
    # Discovery and one warm-up round (feeds, then two visits of 11 calls) come before the load.
    load = FakeLoad(api, calls=30)
    samples = bench.replay(fake_client(api), rounds=3, warmup=1, load=load)
    assert load.started_after == 1 + 1 + 2 * 11
    # A round is 23 calls: the first is wholly under load, the second only begins under it.
    assert samples.rounds_under_load == 1
    result = bench.report(samples, fail_over=None)
    assert not result["ok"] and result["failure"] == [
        "the load spanned 1 of 3 measured rounds; give it more days, or measure fewer rounds"
    ]


def test_a_load_over_every_measured_round_passes():
    api = FakeApi()
    samples = bench.replay(fake_client(api), rounds=3, warmup=1, load=FakeLoad(api, calls=10_000))
    assert samples.rounds_under_load == 3 and bench.report(samples, fail_over=None)["ok"]


class FakeConn:
    def close(self) -> None:
        pass


def loader_with(monkeypatch, write) -> bench.Loader:
    """A Loader whose generate is `write(stop, loaded)`: no database."""
    monkeypatch.setattr(bench, "check_target", lambda conn, feeds, days: None)
    monkeypatch.setattr(
        bench, "generate", lambda conn, feeds, days, inst, minutes, seed, stop, loaded: write(stop, loaded)
    )
    args = argparse.Namespace(instruments=1, minutes=1, seed=0)
    return bench.Loader(FakeConn(), [PRE], [date(2026, 1, 5)], args)


def test_a_load_counts_only_once_it_has_taken_a_file_in(monkeypatch):
    def write(stop, loaded):
        time.sleep(0.2)  # the writer's own checks, before its first file
        loaded.add(rows=5)
        stop.wait(10)

    loader = loader_with(monkeypatch, write)
    assert not loader.active()
    loader.start()  # returns once the first file is in
    assert loader.active() and loader.loaded.files == 1
    assert loader.finish().rows == 5


def test_a_load_that_takes_nothing_in_spans_no_round(monkeypatch):
    # Alive for a while, but it never takes a file in: no round was measured under load.
    loader = loader_with(monkeypatch, lambda stop, loaded: time.sleep(0.3))
    samples = bench.replay(fake_client(FakeApi()), rounds=1, warmup=0, load=loader)
    assert loader.finish().files == 0
    assert samples.rounds_under_load == 0 and not bench.report(samples, fail_over=None)["ok"]


@pytest.mark.parametrize(
    "url",
    ["http://user:secret-pw@127.0.0.1:8000", "http://127.0.0.1:8000/?token=secret-pw", "ftp://127.0.0.1"],
)
def test_an_api_url_with_credentials_or_not_http_is_refused_without_echoing_it(url, capsys):
    with pytest.raises(SystemExit) as exit:
        bench.main(["run", "--url", url])
    assert exit.value.code == 2
    err = capsys.readouterr().err
    assert "--url" in err and "secret-pw" not in err


@pytest.mark.parametrize(
    ("option", "value"),
    [
        ("--warmup", "-2"),
        ("--fail-over", "nan"),
        ("--fail-over", "inf"),
        ("--fail-over", "0"),
        ("--fail-over", "-1"),
    ],
)
def test_a_negative_warmup_or_a_gate_that_cannot_fail_is_refused(option, value, capsys):
    with pytest.raises(SystemExit) as exit:
        bench.main(["run", option, value])
    assert exit.value.code == 2 and option in capsys.readouterr().err
