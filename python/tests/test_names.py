import httpx

from markets_core import names


def test_a_name_comes_from_the_home_market_first():
    listings = [
        {"exchCode": "GY", "ticker": "AAA"},
        {"exchCode": "US", "ticker": "BBB"},
        {"exchCode": "LN", "ticker": "CCC"},
    ]
    assert names.pick("US0000000AA1", listings)["ticker"] == "BBB"
    assert names.pick("ZZ0000000001", listings)["ticker"] == "CCC"  # no home listing: London
    assert names.pick("ZZ0000000001", listings[:1])["ticker"] == "AAA"


def test_lookup_names_known_isins_marks_unknown_ones_and_waits_out_a_limit(monkeypatch):
    calls = []

    def answer(request: httpx.Request) -> httpx.Response:
        calls.append(request)
        if len(calls) == 1:
            return httpx.Response(429, headers={"ratelimit-reset": "0"})
        return httpx.Response(
            200,
            json=[
                {
                    "data": [
                        {"name": "EXAMPLE PLC", "ticker": "EXM", "exchCode": "LN", "figi": "BBG000000001"}
                    ]
                },
                {"warning": "No identifier found."},
            ],
        )

    slept = []
    monkeypatch.setattr(names.time, "sleep", slept.append)
    http = httpx.Client(transport=httpx.MockTransport(answer))
    rows = names.lookup(http, ["GB0000000001", "ZZ0000000002"], key="test-key")
    assert slept == [1]  # the reset OpenFIGI announced (0 s), plus one
    assert rows[0][:5] == ("GB0000000001", "ok", "EXAMPLE PLC", "EXM", "LN")
    assert rows[1][:2] == ("ZZ0000000002", "unknown")
    assert len(calls) == 2 and calls[1].headers["X-OPENFIGI-APIKEY"] == "test-key"


def test_a_key_allows_bigger_and_faster_batches():
    assert (names.batch_size(""), names.batch_size("k")) == (10, 100)
    assert names.pause("k") < names.pause("")
