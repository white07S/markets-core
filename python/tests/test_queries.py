from contextlib import contextmanager
from datetime import UTC, date, datetime, time
from zoneinfo import ZoneInfo

import pytest

from markets_core import queries
from markets_core.feeds import BY_ID
from markets_core.queries import (
    LAST,
    Cursor,
    RowKey,
    _cells,
    _every_minute,
    coverage_of,
    cursor_token,
    parse_cursor,
    window,
)


def test_a_window_is_the_whole_day_unless_bounded():
    s, e = window(date(2026, 1, 5), None, None)
    assert (s.isoformat(), e.isoformat()) == ("2026-01-05T00:00:00+00:00", "2026-01-06T00:00:00+00:00")
    s, e = window(date(2026, 1, 5), "08:00", "09:30")
    assert (s.hour, e.hour, e.minute) == (8, 9, 30)
    s, e = window(date(2026, 1, 5), "10:00", "09:00")
    assert s == e  # an inverted window is empty, not negative


def test_quiet_minutes_count_as_zero():
    t = datetime(2026, 1, 5, 8, 0, tzinfo=UTC)
    out = _every_minute([{"t": t, "n": 5}, {"t": t.replace(minute=3), "n": 2}])
    assert [r["n"] for r in out] == [5, 0, 0, 2]


def test_a_raw_line_becomes_one_cell_per_column():
    assert _cells("a;;c", 4) == ["a", None, "c", None]


def test_minutes_are_counted_in_utc_across_a_clock_change():
    """The database session's zone turns the clocks back between these two UTC minutes."""
    london = ZoneInfo("Europe/London")
    before = datetime(2026, 10, 25, 0, 59, tzinfo=UTC).astimezone(london)  # 01:59 BST
    after = datetime(2026, 10, 25, 1, 0, tzinfo=UTC).astimezone(london)  # 01:00 GMT
    out = _every_minute([{"t": before, "n": 3}, {"t": after, "n": 4}])
    assert [(r["t"].astimezone(UTC).strftime("%H:%M"), r["n"]) for r in out] == [("00:59", 3), ("01:00", 4)]


def test_the_last_day_of_the_calendar_is_refused():
    with pytest.raises(ValueError, match="out of range"):
        window(date.max, None, None)


def test_a_day_without_gaps_expects_its_first_to_its_last_file():
    c = coverage_of({time(8, 0): True, time(8, 1): False, time(8, 2): True})
    assert c == {
        "first": time(8, 0),
        "last": time(8, 2),
        "expected": 3,
        "seen": 2,
        "empty": 1,
        "missing": 0,
        "gaps": [],
    }


def test_runs_of_missing_minutes_are_gaps_and_counted():
    c = coverage_of({time(7, 58): True, time(8, 0): True, time(8, 4): False, time(8, 5): True})
    assert c["gaps"] == [{"from": time(7, 59), "to": time(7, 59)}, {"from": time(8, 1), "to": time(8, 3)}]
    assert (c["expected"], c["seen"], c["empty"], c["missing"]) == (8, 3, 1, 4)
    assert c["seen"] + c["empty"] + c["missing"] == c["expected"]


def test_a_gap_can_run_across_the_hour_and_a_day_may_have_one_file_or_none():
    c = coverage_of({time(23, 58): True, time(0, 0): True})
    assert c["gaps"] == [{"from": time(0, 1), "to": time(23, 57)}] and c["missing"] == 23 * 60 + 57
    assert coverage_of({time(12, 0): False})["expected"] == 1
    assert coverage_of({}) == {
        "first": None, "last": None, "expected": 0, "seen": 0, "empty": 0, "missing": 0, "gaps": []
    }  # fmt: skip


class Recording:
    """A stand-in connection that notes when statements are sent and results read, and when a
    pipeline is open."""

    def __init__(self):
        self.events = []
        self.piped = False

    @contextmanager
    def pipeline(self):
        self.piped = True
        yield
        self.piped = False

    def execute(self, sql, params=None):
        self.events.append(("send", self.piped))
        return self

    def fetchone(self):
        self.events.append(("read", self.piped))
        return {"n": 0, "header": []}

    def fetchall(self):
        self.events.append(("read", self.piped))
        return []


@pytest.mark.parametrize("feed", ["lse-pre", "lse-post"])
def test_a_whole_day_sends_every_statement_in_one_pipeline_and_reads_after_it(feed):
    """Psycopg waits for the server when a result is read inside a pipeline, and again for the
    Sync when the pipeline closes: reading only after it closes keeps the day to one wait."""
    conn = Recording()
    out = queries.day(conn, BY_ID[feed], date(2026, 1, 5), 10)
    sends = [piped for event, piped in conn.events if event == "send"]
    reads = [piped for event, piped in conn.events if event == "read"]
    assert sends and all(sends)
    assert reads and not any(reads)
    assert set(out) == {"summary", "coverage", "instruments"}
    assert out["instruments"]["sort"] == ("updates" if feed == "lse-pre" else "notional")


def test_a_cursor_comes_back_as_it_was_handed_out():
    key = RowKey(datetime(2026, 1, 5, 10, 0, 1, 123456, tzinfo=UTC), "XLON-pre-2026-01-05T10_00.csv", 2)
    for c in (Cursor(False, key), Cursor(True, key), LAST):
        token = cursor_token(c)
        assert token.isascii() and "=" not in token and "/" not in token and "+" not in token
        assert parse_cursor(token) == c
    # The same instant in another zone is the same place.
    paris = key._replace(at=key.at.astimezone(ZoneInfo("Europe/Paris")))
    assert parse_cursor(cursor_token(Cursor(False, paris))).key.at == key.at


@pytest.mark.parametrize(
    "body",
    [
        b"not json",
        b"[]",
        b'{"b":false,"k":null}',  # the first page has no cursor
        b'{"b":true,"k":null,"x":1}',
        b'{"b":1,"k":null}',
        b'{"b":false,"k":["2026-01-05T10:00:00","f",1]}',  # no zone
        b'{"b":false,"k":["2026-01-05T10:00:00+00:00","f",true]}',
        b'{"b":false,"k":["2026-01-05T10:00:00+00:00","f",-1]}',
        b'{"b":false,"k":["2026-01-05T10:00:00+00:00","f",2147483648]}',
        b'{"b":false,"k":["2026-01-05T10:00:00+00:00","f"]}',
        b'{"b":false,"k":["yesterday","f",1]}',
        b'{"b":false,"k":["2026-01-05T10:00:00+00:00","f\\u0000",1]}',  # no text column holds a NUL
        b'{"b":false,"k":["2026-01-05T10:00:00+00:00","f\\ud800",1]}',  # a lone surrogate is not UTF-8
    ],
)
def test_anything_but_a_cursor_is_refused(body):
    from base64 import urlsafe_b64encode

    with pytest.raises(ValueError):
        parse_cursor(urlsafe_b64encode(body).decode())


def test_a_token_that_is_not_base64_is_refused():
    with pytest.raises(ValueError):
        parse_cursor("\u00e9")
