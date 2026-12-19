# Latency

`markets-bench` measures how fast the API answers the calls the explorer makes, and reports p50
and p95 per call against a target. It has two parts:

- `markets-bench generate` fills a database with synthetic days, so the benchmark can run at a
  chosen size before real history has grown to it.
- `markets-bench run` replays the explorer's calls against a running API over HTTP and prints a
  table (Markdown), optionally also JSON.

The run only reads, so it can be pointed at any API, including one whose collector is taking
files in at the time.

## The calls and their targets

A round of the replay asks for the feeds, then for each feed that holds days opens one of them,
chosen at random, and does what a person in the explorer does next. Each call is timed on its
own, from sending the request to having the whole answer parsed as JSON, so the time includes
HTTP and serialisation, not only the database.

| Call | Request | What the explorer is doing | Target, p95 |
|---|---|---|--:|
| `coverage` | `/feeds/{feed}/coverage?day=` | the day's coverage, asked again as files arrive | 10 ms |
| `rows` | `/feeds/{feed}/rows?day=&limit=200` | the first page of rows as published | 50 ms |
| `rows_next` | `…/rows?cursor=<next>` | the next page, by cursor | 50 ms |
| `rows_last` | `…/rows?cursor=<last>` | the last page of the day, by cursor | 50 ms |
| `rows_instrument` | `…/rows?isin=&currency=` | one instrument's rows | 50 ms |
| `instruments_page` | `/feeds/{feed}/instruments?sort=&desc=false&offset=100` | the second page, in another order | 50 ms |
| `candles` | `/feeds/{feed}/candles?isin=&interval=1m` | one instrument's chart | 50 ms |
| `feeds` | `/feeds` | the feeds and the days each holds | 100 ms |
| `day` | `/feeds/{feed}/day?day=&limit=100` | opening a day: summary, coverage and the first page of instruments in one call | 100 ms |
| `instruments_search` | `/feeds/{feed}/instruments?q=` | searching the day's instruments | 100 ms |
| `window_summary` | `/feeds/{feed}/summary?start=&end=` | an hour's window: totals and activity | 250 ms |
| `window_instruments` | `/feeds/{feed}/instruments?start=&end=` | the same window's instruments | 250 ms |

The tiers follow what each call reads. Coverage reads one small table. Pages, cursors and one
instrument's candles and rows are index lookups whose cost should not grow with history. A
whole day comes from the serving summaries, one row per instrument. A window shorter than a day
sums the per-minute aggregates, a row per instrument and minute, so it is the most expensive.
The targets are in `markets_core.bench.TARGETS`.

## Generating data

Run it against a database of its own, never a deployment's: `generate` takes its days in through
the collector's own path (parsing, the rows, the serving summaries, the per-minute aggregates),
and refuses a database that holds any file it did not make. Its files are named `BNCH-…`, its
instruments have made-up ISINs (`ZZ0000000000`, …), and it also refuses a feed and day it
already holds.

With a `markets.toml` whose `database.url` names that database (see the README's
Configuration), in `python/`:

```sh
uv run markets-migrate
uv run markets-bench generate --days 30 --instruments 500 --minutes 510
```

| Option | Meaning | Default |
|---|---|---|
| `--days N` | days per feed, required | |
| `--first-day YYYY-MM-DD` | the first of them | the N days ending yesterday (UTC) |
| `--instruments M` | instruments per feed; each quotes or trades once in every minute | 100 |
| `--minutes K` | minute files per feed and day, from 08:00 UTC (at most 960) | 60 |
| `--feeds FEED…` | the feeds to fill | the first pre-trade and the first post-trade feed of `collector.feeds` |
| `--seed S` | the same seed gives the same data | 0 |

A run makes days × feeds × minutes files and days × feeds × minutes × instruments rows: 30 days
of two feeds, 510 minutes and 500 instruments are 30,600 files and about 15 million rows. Every
tenth instrument trades in EUR and the others in GBP, so trades come in two currencies. After
the last file, `generate` refreshes the per-minute aggregates over the days it made, since their
own policy only refreshes recent days.

`retention.days` applies to synthetic rows as to any other: generate days within it, or leave
it unset in the benchmark's configuration.

## Running the benchmark

Start the API on that database (`uv run markets-api`), then:

```sh
uv run markets-bench run --url http://127.0.0.1:8000 --rounds 50 --json bench.json
```

| Option | Meaning | Default |
|---|---|---|
| `--url URL` | the API | `http://127.0.0.1:8000` |
| `--rounds N` | measured rounds | 20 |
| `--warmup N` | unmeasured rounds before them | 1 |
| `--json PATH` | also write the report as JSON | |
| `--fail-over FACTOR` | exit 1 when a call's p95 exceeds FACTOR times its target; `1` holds every call to its target | none |
| `--load-days N` | take in N further synthetic days meanwhile (below) | none |
| `--timeout S` | seconds one call may take before it counts as failed | 30 |

It prints one row per call:

```
| call | target ms | n | p50 ms | p95 ms | max ms | p95 within target | errors |
|---|--:|--:|--:|--:|--:|---|--:|
| coverage | 10 | … | … | … | … | yes | 0 |
…
```

`n` is the number of answers timed: one per feed with days and round, and one per round for
`feeds`. A call is skipped when what it follows from is missing: `rows_next` when the first page
was the whole day, `candles` and `rows_instrument` when the day has no instruments. A call that
fails (an HTTP error status, a timeout, an answer that is not JSON) is counted under `errors`
and not timed, and makes the run exit 1. So does a run in which nothing could be timed.

Percentiles are nearest-rank: p95 of 40 answers is the 38th fastest. With few answers it
moves a lot from run to run; use more rounds for numbers you want to compare.

The JSON holds the same per call (`call`, `target_ms`, `n`, `p50_ms`, `p95_ms`, `max_ms`,
`within_target`, `errors` as a list of messages), and `ok`, `fail_over`, `rounds`, `warmup`
and, with `--load-days`, `loaded_meanwhile` (files and rows taken in while measuring).

### While data is being taken in

Taking files in competes with reading for the database, so latency during ingestion is worth
measuring on its own. Two ways:

- `markets-bench run --load-days N` takes in N synthetic days after the newest one held (with
  the generator's `--instruments`, `--minutes` and `--feeds`) in a thread while it replays, and
  stops between two files when the replay ends. It writes to the database `markets.toml` names,
  with the same refusals as `generate`.
- Run `markets-bench run` against an API whose collector is running. Nothing is written.

The replay picks its days from those the API listed when it started, so a day being filled
meanwhile is only read if it was listed then.

## In CI

The `bench` job of `.github/workflows/ci.yml` generates 5 days of two feeds, 120 minutes and
300 instruments into its own TimescaleDB container, starts the API, and runs 30 rounds with
`--fail-over 2`: it fails when a call fails or when a p95 is more than twice its target. Shared
runners vary too much to hold calls to the targets themselves; on them every call's p95 has
been well under its target, so twice the target is a slowdown of several times, such as a
query that stopped using its index. A second run of 10 rounds
takes in a further day meanwhile and fails only on a failed call. Both tables are in the job's
summary.

Those are the numbers of a CI runner on a small synthetic database. They say whether a change
made a call much slower, not how fast a deployment is: for that, run the benchmark on the
hardware and at the size that matter to you.
