from datetime import UTC, date, datetime

from markets_core.queries import _cells, _every_minute, window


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
