"""Each function of market_py against the made-up store of conftest.py (see examples/seed.rs for
the rows). Times are seconds after T0, 2026-01-05T10:00Z; the store's visible revision is batch
6 with no reviews.
"""

from datetime import UTC, datetime, timedelta
from decimal import Decimal

import pandas as pd
import pyarrow as pa
import pytest
import scratch

import market_py

T0 = datetime(2026, 1, 5, 10, 0, tzinfo=UTC)
END = T0 + timedelta(minutes=5)


def at(seconds: float) -> datetime:
    return T0 + timedelta(seconds=seconds)


def nanos(seconds: int) -> int:
    return int(T0.timestamp()) * 1_000_000_000 + seconds * 1_000_000_000


def revision(table: pa.Table | pa.Schema) -> tuple[int, int] | None:
    metadata = (table if isinstance(table, pa.Schema) else table.schema).metadata or {}
    if b"revision.batch" not in metadata:
        return None
    return int(metadata[b"revision.batch"]), int(metadata[b"revision.reviews"])


@pytest.fixture(scope="module")
def store(seeded: dict) -> market_py.Store:
    return market_py.Store(seeded["url"], password_env=seeded["password_env"])


@pytest.fixture(scope="module")
def trades(seeded: dict) -> list[int]:
    return [seeded["trades"]]


@pytest.fixture(scope="module")
def quotes(seeded: dict) -> list[int]:
    return [seeded["quotes"]]


@pytest.fixture(scope="module")
def mixed(seeded: dict) -> list[int]:
    """A book whose quote has its bid in EUR and its offer in USD."""
    return [seeded["mixed"]]


@pytest.fixture(scope="module")
def wide(seeded: dict) -> list[int]:
    """Trades at 10 (for 10) and at 200 (for 21 integer digits, wider than a decimal column)."""
    return [seeded["wide"]]


def prices(table: pa.Table, column: str = "price") -> list[Decimal]:
    return [value.normalize() for value in table.column(column).to_pylist()]


def test_events_are_point_in_time(store, trades):
    latest = market_py.events(store, trades, T0, END, knowledge="latest", kind="trades")
    assert prices(latest) == [Decimal("10.5"), Decimal(11), Decimal(12)]
    assert revision(latest) == (6, 0)
    assert latest.schema.metadata[b"read"] == b"events"
    assert latest.schema.field("price").type == pa.decimal128(38, 18)
    assert latest.schema.field("executed_at").type == pa.timestamp("ns", tz="UTC")
    # At 150 the cancellation was not available, and the third file's availability is an
    # estimate, excluded unless admitted.
    excluded = market_py.events(store, trades, T0, END, knowledge=at(150), kind="trades")
    assert prices(excluded) == [Decimal(10), Decimal(11)]
    assert all(t <= at(150) for t in excluded.column("available_at").to_pylist())
    admitted = market_py.events(
        store, trades, T0, END, knowledge=nanos(150), kind="trades", estimates="admit"
    )
    assert prices(admitted) == [Decimal(10), Decimal(11), Decimal(12)]
    assert admitted.column("available_by").to_pylist()[-1] == "dmd-minute-plus-delay/1"


def test_events_as_published_carry_their_status(store, trades):
    table = market_py.events(store, trades, T0, END, knowledge="latest", kind="trades", basis="as_published")
    assert table.column("status").to_pylist() == [
        "cancelled",
        "effective",
        "effective",
        "cancellation",
        "effective",
    ]
    assert table.column("lifecycle").to_pylist() == ["new", "new", "new", "cancel", "amend"]
    assert table.column("flags").to_pylist()[3] == ["CANC"]
    assert set(table.column("price_unit").to_pylist()) == {"EUR"}


def test_quote_events(store, quotes):
    table = market_py.events(store, quotes, T0, END, knowledge="latest", kind="quotes")
    assert prices(table, "bid_price") == [Decimal("9.9"), Decimal("9.95"), Decimal(10)]
    assert table.column("bid_unit").to_pylist() == ["book"] * 3
    assert table.column("offer_unit").to_pylist() == ["book"] * 3
    assert market_py.events(store, quotes, T0, END, knowledge=at(89), kind="quotes").num_rows == 0


def test_bars(store, trades, quotes):
    minutes = market_py.bars(store, trades, T0, END, knowledge="latest", kind="trades")
    assert minutes.column("start").to_pylist() == [T0, at(60)]
    assert minutes.column("reports").to_pylist() == [2, 1]
    assert prices(minutes, "close") == [Decimal(11), Decimal(12)]
    assert prices(minutes, "quantity") == [Decimal(150), Decimal(10)]
    five = market_py.bars(store, trades, T0, END, knowledge="latest", kind="trades", minutes=5)
    assert five.column("reports").to_pylist() == [3]
    assert prices(five, "open") == [Decimal("10.5")]
    # VWAP's parts: (10.5 × 100 + 11 × 50 + 12 × 10) / 160.
    assert prices(five, "price_quantity") == [Decimal(1720)]
    assert prices(five, "priced_quantity") == [Decimal(160)]
    at_cutoff = market_py.bars(store, trades, T0, END, knowledge=at(150), kind="trades", minutes=5)
    assert at_cutoff.column("reports").to_pylist() == [2]
    assert at_cutoff.schema.metadata[b"read"] == b"events"
    quote_bars = market_py.bars(store, quotes, T0, END, knowledge="latest", kind="quotes")
    assert quote_bars.column("updates").to_pylist() == [2, 1]
    with pytest.raises(market_py.RequestError, match="minutes"):
        market_py.bars(store, quotes, T0, END, knowledge="latest", kind="quotes", minutes=5)
    with pytest.raises(market_py.RequestError, match="resolution"):
        market_py.bars(store, trades, at(30), END, knowledge="latest", kind="trades")


def test_latest(store, trades, quotes):
    last = market_py.latest(store, trades, T0, END, knowledge="latest", kind="trades")
    # The amendment, published at 151, is the effective report published last.
    assert prices(last) == [Decimal("10.5")]
    assert last.column("published_at").to_pylist() == [at(151)]
    before = market_py.latest(store, trades, T0, END, knowledge=at(150), kind="trades")
    assert prices(before) == [Decimal(11)]
    book = market_py.latest(store, quotes, T0, END, knowledge="latest", kind="quotes")
    assert book.column("distributed_at").to_pylist() == [at(65)]


def test_snapshot(store, quotes):
    book = market_py.snapshot(store, quotes, at(55), knowledge=at(100), lookback=timedelta(minutes=1))
    assert prices(book, "bid_price") == [Decimal("9.95")]
    assert prices(book, "offer_price") == [Decimal("10.05")]
    # A quote at the instant itself is in the book.
    book = market_py.snapshot(store, quotes, at(65), knowledge="latest", lookback=timedelta(seconds=1))
    assert prices(book, "bid_price") == [Decimal(10)]
    # Before the quotes' file was available, the book is unknown.
    unknown = market_py.snapshot(store, quotes, at(55), knowledge=at(80), lookback=timedelta(minutes=1))
    assert unknown.num_rows == 0


def test_replay_streams_the_same_rows_as_one_request(store, trades, quotes):
    for series, kind, basis in [
        (trades, "trades", "as_published"),
        (trades, "trades", "effective"),
        (quotes, "quotes", "effective"),
    ]:
        whole = market_py.events(store, series, T0, END, knowledge="latest", kind=kind, basis=basis)
        reader = market_py.replay(
            store, series, T0, END, knowledge="latest", kind=kind, basis=basis, chunk=timedelta(seconds=30)
        )
        assert isinstance(reader, pa.RecordBatchReader)
        assert revision(reader.schema) == (6, 0)
        streamed = reader.read_all()
        assert streamed.num_rows == whole.num_rows
        assert streamed.select(["file_version", "line"]).equals(whole.select(["file_version", "line"]))
    empty = market_py.replay(store, trades, T0, END, knowledge=at(50), kind="trades").read_all()
    assert empty.num_rows == 0


def test_a_pinned_version_repeats_the_answer(store, trades):
    pinned = market_py.events(store, trades, T0, END, knowledge="latest", kind="trades", version=(6, 0))
    assert revision(pinned) == (6, 0)
    earlier = market_py.events(store, trades, T0, END, knowledge="latest", kind="trades", version=(1, 0))
    assert prices(earlier) == [Decimal(10), Decimal(11)]
    with pytest.raises(market_py.NotVisibleError):
        market_py.events(store, trades, T0, END, knowledge="latest", kind="trades", version=(99, 0))


def test_requests_are_refused_before_reading(store, trades):
    with pytest.raises(TypeError, match="knowledge"):
        market_py.events(store, trades, T0, END, kind="trades")
    with pytest.raises(market_py.RequestError, match="knowledge"):
        market_py.events(store, trades, T0, END, knowledge="now", kind="trades")
    with pytest.raises(market_py.RequestError, match="time zone"):
        market_py.events(store, trades, datetime(2026, 1, 5), END, knowledge="latest", kind="trades")
    with pytest.raises(market_py.RequestError, match="range"):
        market_py.events(store, trades, END, T0, knowledge="latest", kind="trades")
    with pytest.raises(market_py.RequestError, match="kind"):
        market_py.events(store, trades, T0, END, knowledge="latest", kind="bars")
    with pytest.raises(market_py.RequestError, match="series"):
        market_py.events(store, [], T0, END, knowledge="latest", kind="trades")
    with pytest.raises(market_py.UnknownSeriesError):
        market_py.events(store, [999_999], T0, END, knowledge="latest", kind="trades")
    assert issubclass(market_py.UnknownSeriesError, market_py.MarketError)


def test_every_column_has_a_name_of_its_own(store, trades, quotes):
    tables = [
        market_py.events(store, trades, T0, END, knowledge="latest", kind="trades"),
        market_py.events(store, quotes, T0, END, knowledge="latest", kind="quotes"),
        market_py.bars(store, trades, T0, END, knowledge="latest", kind="trades"),
        market_py.bars(store, quotes, T0, END, knowledge="latest", kind="quotes"),
        market_py.latest(store, quotes, T0, END, knowledge="latest", kind="quotes"),
        market_py.snapshot(store, quotes, at(65), knowledge="latest", lookback=60_000_000_000),
    ]
    for table in tables:
        assert len(set(table.column_names)) == len(table.column_names), table.column_names
    # A trade bar's report times and its priced reports' times are apart.
    bars = market_py.bars(store, trades, T0, END, knowledge="latest", kind="trades").to_pydict()
    assert bars["first_at"] == [at(10), at(70)]
    assert bars["priced_first_at"] == [at(10), at(70)]
    assert bars["priced_last_at"] == [at(20), at(70)]


def test_a_cutoff_keeps_its_nanoseconds(store, quotes):
    # The quotes' file was available one nanosecond after 90.
    just_after = pd.Timestamp(T0) + pd.Timedelta(seconds=90, nanoseconds=1)
    assert just_after.nanosecond == 1
    for cutoff, rows in [
        (just_after, 3),
        (just_after - pd.Timedelta(nanoseconds=1), 0),
        (nanos(90) + 1, 3),
        (nanos(90), 0),
    ]:
        table = market_py.events(store, quotes, T0, END, knowledge=cutoff, kind="quotes")
        assert table.num_rows == rows, cutoff
    # A span keeps them too: a lookback of a second and a nanosecond from 51 reaches 50.
    for lookback, rows in [(pd.Timedelta(seconds=1, nanoseconds=1), 1), (pd.Timedelta(seconds=1), 0)]:
        book = market_py.snapshot(store, quotes, at(51), knowledge="latest", lookback=lookback)
        assert book.num_rows == rows, lookback


def test_each_side_of_a_quote_keeps_its_unit(store, mixed):
    table = market_py.events(store, mixed, T0, END, knowledge="latest", kind="quotes").to_pydict()
    assert table["bid_unit"] == ["EUR"]
    assert table["offer_unit"] == ["USD"]
    assert (table["bid_notation"], table["offer_notation"]) == (["MONE"], ["PERC"])
    assert "price_unit" not in table
    bars = market_py.bars(store, mixed, T0, END, knowledge="latest", kind="quotes").to_pydict()
    assert (bars["bid_unit"], bars["offer_unit"]) == (["EUR"], ["USD"])
    assert (bars["bid_notation"], bars["offer_notation"]) == (["MONE"], ["PERC"])


def test_a_later_chunk_that_fails_raises_a_market_error(store, wide):
    with pytest.raises(market_py.MarketError, match="does not fit"):
        market_py.events(store, wide, T0, END, knowledge="latest", kind="trades")
    # The first chunk holds the trade at 10 and is read when the replay starts; the trade at
    # 200 is in a later one.
    reader = market_py.replay(
        store, wide, T0, END, knowledge="latest", kind="trades", chunk=timedelta(minutes=1)
    )
    assert reader.read_next_batch().num_rows == 1
    with pytest.raises(market_py.MarketError, match="does not fit"):
        reader.read_all()


def test_estimates_are_checked_with_latest_knowledge(store, trades):
    with pytest.raises(market_py.RequestError, match="estimates"):
        market_py.events(store, trades, T0, END, knowledge="latest", kind="trades", estimates="bogus")
    # With "latest" every row counts, its availability estimated or not.
    table = market_py.events(store, trades, T0, END, knowledge="latest", kind="trades", estimates="exclude")
    assert "dmd-minute-plus-delay/1" in table.column("available_by").to_pylist()


def test_a_drop_without_the_create_token_drops_nothing(server, store, trades):
    # A token no create of this run used: the scratch database is not this one's to drop.
    with pytest.raises(scratch.SeedError, match="not made by this run"):
        scratch.seed("drop", server, "0123456789abcdef0123456789abcdef")
    assert market_py.events(store, trades, T0, END, knowledge="latest", kind="trades").num_rows == 3
