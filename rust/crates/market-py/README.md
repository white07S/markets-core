# market-py

The Python face of markets-core for research: `latest`, `bars`, `events`, `snapshot` and
`replay`, answered by [`market-query`](../market-query/README.md) and returned as
[pyarrow](https://arrow.apache.org/docs/python/) tables, usable from Polars, pandas or DuckDB
without a Python object per row. Built with PyO3 and maturin into one wheel for CPython 3.11 and
later (`abi3`).

Nothing is computed here: which rows count at a cutoff, how corrections resolve and how bars
are built are `market-query`'s and `market-engine`'s. The bindings turn arguments into a
request, run it with the interpreter released, and lay the answer out in columns.

## Install

```sh
cd rust/crates/market-py
uv build --wheel --out-dir dist     # or: maturin build --release --out dist
pip install dist/market_py-*.whl
```

CI builds the wheel on every pull request and keeps it as the artifact `market-py-wheel`.

## Use

```python
from datetime import UTC, datetime, timedelta
import market_py

store = market_py.Store(
    "postgresql://research@db.example.com:5432/markets", password_env="MARKETS_DATABASE_PASSWORD"
)
start, end = datetime(2026, 1, 5, 8, tzinfo=UTC), datetime(2026, 1, 5, 16, 30, tzinfo=UTC)
decision = datetime(2026, 1, 5, 16, 45, tzinfo=UTC)

bars = market_py.bars(store, [7, 8], start, end, knowledge=decision, kind="trades", minutes=5)
trades = market_py.events(store, [7], start, end, knowledge=decision, kind="trades", basis="as_published")
book = market_py.snapshot(store, [7], decision, knowledge=decision, lookback=timedelta(minutes=5))
for batch in market_py.replay(store, [7], start, end, knowledge="latest", kind="quotes"):
    ...

# The same answer again, whatever has been committed since:
meta = bars.schema.metadata
again = market_py.bars(
    store,
    [7, 8],
    start,
    end,
    knowledge=decision,
    kind="trades",
    minutes=5,
    version=(int(meta[b"revision.batch"]), int(meta[b"revision.reviews"])),
)
```

`market_py.pyi` documents every signature.

| Function | Answer |
| --- | --- |
| `events(store, series, start, end, *, knowledge, kind, basis="effective")` | Trade reports or quotes in `[start, end)`, one row each, in time order. `basis="effective"`: the trades that count once corrections are resolved, by execution time; `"as_published"`: every report by publication time, cancellations and amendments included, each with its `status`. |
| `bars(store, series, start, end, *, knowledge, kind, minutes=1)` | Effective trade bars of `minutes` minutes (a whole number dividing a day; the range on its boundaries), or quote minute bars, by series, start and key (unit, notation, venue). VWAP is `price_quantity / priced_quantity`. |
| `latest(store, series, start, end, *, knowledge, kind, basis="effective")` | Per series, the last quote in the range, or the effective trade published last. |
| `snapshot(store, series, at, *, knowledge, lookback)` | Per series, the book at the instant `at`: its last quote distributed in `(at - lookback, at]`. |
| `replay(store, series, start, end, *, knowledge, kind, basis="effective", chunk=1 hour)` | `events` as a `pyarrow.RecordBatchReader`, read a `chunk` of time at a time. The first chunk names the revision and every later one is pinned to it, so the stream is one answer however long it takes to read. A chunk that fails raises the same exceptions as the other functions, when it is read. |

**Point in time.** `knowledge` is required: an instant, so only rows whose file was available
(`available_at`) by then count and a correction published later withdraws nothing before it, or
`"latest"`, said explicitly. `estimates="exclude"` (the default) admits only availabilities
that were observed; `"admit"` also takes those estimated by a rule, which may be early. With
`"latest"` every row counts, its availability observed or estimated: `estimates` is checked but
has nothing to decide.

**Arguments.** `series` is a list of series ids. Instants are `datetime`s with a time zone (a
naive one is refused) or integers of nanoseconds since the epoch, UTC; spans are `timedelta`s
or integers of nanoseconds. A pandas `Timestamp` or `Timedelta` keeps its nanoseconds. `version=(batch, reviews)` pins the revision an earlier answer named.

**Columns.** Times are `timestamp[ns, UTC]`. Prices, sizes, quantities and sums are
`decimal128(38, 18)` (`market_py.DECIMAL_SCALE`), exact: a value with more than 18 digits after
the point or 20 before it is refused, never rounded. Codes (`status`, `lifecycle`, units,
notations, `missing_price`) are the store's. Each book side has its own unit and notation
(`bid_unit`, `bid_notation`, `offer_unit`, `offer_notation`): a quote may give them apart. A
quote bar's `price_unit` and `notation` are its key (the bid's, else the offer's); a trade
bar's `first_at` and `last_at` are its first and last report's, `priced_first_at` and
`priced_last_at` those of its first and last report with a price. Each row of `events`, `latest` and `snapshot`
carries its `batch`, `available_at`, `available_by` (`observed`, or the estimating rule as
`name/version`), `file_version` and `line`.

**Metadata.** Each schema's metadata holds `revision.batch` and `revision.reviews` (absent when
no batch was visible) and `read` (`serving` when bars came from the projector's tables,
`events` otherwise; both give the same bars).

**Errors.** `RequestError` (refused before anything is read), `UnknownSeriesError`,
`NotVisibleError` (a pinned version not visible yet), `SourceError` (the store could not be
read; retrying may succeed), all subclasses of `MarketError`. A missing or wrong argument type
is a `TypeError`.

## The connection

`Store(url, *, password_env=None)` opens one session; calls from several threads take turns on
it. The URL is a PostgreSQL URL without a password (`postgresql://user@host:5432/dbname`, with
libpq-style options such as `connect_timeout` or `options=-c role=markets_read`); the password
comes from the environment variable `password_env` names. The login needs the `markets_read`
role. The session has no TLS yet: a server that requires it refuses the connection, so reach a
remote store through a tunnel. A deployment's own `markets.toml` gives the URL
(`database.url`) and the variable (`database.password_env`).

## Not yet

- The archive (routes B and C): `market-query` answers from the recent store only.
- Seeding a book from before `lookback`, and the run record (release, tail, calendar, code
  revision and output digest) beyond the revision in the metadata.
- Quote bars longer than a minute (`market-query` has none).
- TLS.

## Tests

`tests/` (pytest) calls each function against a scratch database the crate's example `seed`
creates, fills with made-up data through the ledger and the projector, and drops. They run when
`MARKETS_TEST_DATABASE_URL` names a PostgreSQL server with TimescaleDB, as in CI. `seed` reads
that variable itself, so the password never appears on a command line or in pytest's output;
it refuses a server where the database `market_py_test` or the `markets_*` roles exist, tags
what it creates with a token of the run, and the teardown drops only what carries that token,
on the server the run started with.

```sh
cd rust/crates/market-py
uv sync --locked --no-install-project
uv build --wheel --out-dir dist && uv pip install dist/market_py-*.whl
MARKETS_TEST_DATABASE_URL=postgresql://postgres:postgres@127.0.0.1:5432/postgres uv run --no-sync pytest
```
