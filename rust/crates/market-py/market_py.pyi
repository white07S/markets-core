"""Point-in-time research access to markets-core's recent store, returning Arrow.

Every function takes a knowledge cutoff (`knowledge=`): an instant, so only rows whose file was
available by then count and corrections published later withdraw nothing, or `"latest"`, said
explicitly (every row counts then, its availability observed or estimated). Instants are
`datetime`s with a time zone or integers of nanoseconds since the epoch (UTC); spans are
`timedelta`s or integers of nanoseconds; a pandas `Timestamp` or `Timedelta` keeps its
nanoseconds. Ranges are half-open,
`[start, end)`.

Each table's schema metadata names the revision it is as of (`revision.batch`,
`revision.reviews`; absent when nothing was visible) and what was read (`read`). Pass
`version=(batch, reviews)` to ask the same again.
"""

from datetime import datetime, timedelta
from typing import Literal, TypeAlias

import pyarrow as pa

Instant: TypeAlias = datetime | int
Span: TypeAlias = timedelta | int
Knowledge: TypeAlias = Literal["latest"] | Instant
Kind: TypeAlias = Literal["trades", "quotes"]
Basis: TypeAlias = Literal["effective", "as_published"]
Estimates: TypeAlias = Literal["exclude", "admit"]

DECIMAL_SCALE: int
"""Digits after the point of every exact column, `decimal128(38, DECIMAL_SCALE)`."""

class MarketError(Exception): ...
class RequestError(MarketError): ...
class UnknownSeriesError(MarketError): ...
class NotVisibleError(MarketError): ...
class SourceError(MarketError): ...

class Store:
    """The recent store, through one session with read access (the `markets_read` role)."""

    def __init__(self, url: str, *, password_env: str | None = None) -> None: ...

def events(
    store: Store,
    series: list[int],
    start: Instant,
    end: Instant,
    *,
    knowledge: Knowledge,
    kind: Kind,
    basis: Basis = "effective",
    estimates: Estimates = "exclude",
    version: tuple[int, int] | None = None,
) -> pa.Table:
    """Trade reports (on `basis`) or quotes in `[start, end)`, one row each, in time order."""

def bars(
    store: Store,
    series: list[int],
    start: Instant,
    end: Instant,
    *,
    knowledge: Knowledge,
    kind: Kind,
    minutes: int = 1,
    estimates: Estimates = "exclude",
    version: tuple[int, int] | None = None,
) -> pa.Table:
    """Effective trade bars of `minutes` minutes, or quote minute bars, by series, start, key."""

def latest(
    store: Store,
    series: list[int],
    start: Instant,
    end: Instant,
    *,
    knowledge: Knowledge,
    kind: Kind,
    basis: Basis = "effective",
    estimates: Estimates = "exclude",
    version: tuple[int, int] | None = None,
) -> pa.Table:
    """The last quote, or the effective trade published last, of each series in the range."""

def snapshot(
    store: Store,
    series: list[int],
    at: Instant,
    *,
    knowledge: Knowledge,
    lookback: Span,
    estimates: Estimates = "exclude",
    version: tuple[int, int] | None = None,
) -> pa.Table:
    """The book of each series at `at`: its last quote distributed in `(at - lookback, at]`."""

def replay(
    store: Store,
    series: list[int],
    start: Instant,
    end: Instant,
    *,
    knowledge: Knowledge,
    kind: Kind,
    basis: Basis = "effective",
    chunk: Span | None = None,
    estimates: Estimates = "exclude",
    version: tuple[int, int] | None = None,
) -> pa.RecordBatchReader:
    """`events` as a stream, read a `chunk` (an hour by default) at a time, as of one revision.

    A chunk that fails raises `MarketError` or a subclass when it is read."""
