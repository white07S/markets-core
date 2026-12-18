# markets-core

Building blocks for a market data platform that records delayed exchange data event by event,
serves it to an explorer in milliseconds, and replays it for research exactly as it was known at
any moment. Written in Rust, with a Python package for research.

**Run your own.** The goal is that anyone can record their own market data with one command:
`docker compose up` starts the database, the feed collector, the API and the explorer, with an
optional S3-compatible store for the archive. You choose the feeds, the storage and the
retention in one configuration file; the data you collect stays yours.

> **Status: working prototype.** A Python collector, an HTTP API and a web explorer
> ([`python/`](python), [`web/`](web), [`sql/schema.sql`](sql/schema.sql)) record DMD feeds today;
> they become the Docker Compose stack, and the Rust crates below then replace their parts
> release by release, behind the same configuration. The design is
> [docs/DESIGN.md](docs/DESIGN.md). Until 1.0 there is no stable API.

The first feed adapter targets [LSEG Delayed Market Data](https://dmd.lseg.com/) (DMD): MiFID
pre-trade (top of book) and post-trade (trade reports) files, published once a minute with a
15-minute delay. Nothing in the core depends on that source: a feed is an adapter behind an
interface. Check the terms of any data source you connect; this project ships no market data.

| Crate | Responsibility |
|---|---|
| [`market-core`](rust/crates/market-core/README.md) | Identities, clocks, exact prices and quantities, units, quote and trade events. No I/O. |
| [`market-ingest`](rust/crates/market-ingest/README.md) | Feed adapters: discovery, download, durable landing of the original bytes, parsing and validation. |
| [`market-store`](rust/crates/market-store/README.md) | PostgreSQL with TimescaleDB: schema, bulk COPY, the batch ledger, the serving tables. |
| [`market-engine`](rust/crates/market-engine/README.md) | Quote state, trade lifecycles and corrections, incremental bars and summaries, replay. |
| [`market-query`](rust/crates/market-query/README.md) | One request model (series, range, basis, knowledge cutoff, version) routed across the recent store and the archive. |
| [`market-py`](rust/crates/market-py/README.md) | Python bindings: `latest`, `bars`, `events`, `snapshot`, `replay`, returning Arrow. |

## Quick start

You need [uv](https://docs.astral.sh/uv/), Node.js 22.22 or later, and a PostgreSQL server with
the [TimescaleDB](https://docs.timescale.com/self-hosted/latest/install/) extension available
(PostgreSQL 15 or later; the extension's community edition, for the columnstore). Create a
database for it, then:

```sh
git clone https://github.com/white07S/markets-core && cd markets-core
cp examples/minimal.toml markets.toml   # then set database.url to your database
export MARKETS_CONFIG=$PWD/markets.toml PGPASSWORD=secret   # or ~/.pgpass, or database.password_env

# the explorer, built once into web/dist
(cd web && npm ci && npm run build)

cd python
uv run markets-migrate      # creates or upgrades the schema; safe to run on every start
uv run markets-collect      # fetches the feeds' files as they appear; runs until stopped
```

In a second shell, with the same two variables:

```sh
cd markets-core/python && uv run markets-api
```

and open <http://127.0.0.1:8000>. On first start the collector takes in the two days the source
keeps, oldest first, so the explorer fills as it goes. Original files land in `originals/` beside
`markets.toml` (`originals.dir`). To work on the explorer with reloading, run `npm run dev` in `web/`
and open <http://127.0.0.1:5173>; it forwards `/api` to the server on port 8000.

Run `uv run markets-sizes` in `python/` (add `--json` for scripts) for table and aggregate bytes,
daily chunks and compression. Before and after totals cover compressed chunks only. Daily
averages use retained UTC days in the source hypertable, even if an aggregate refresh lags.
`files` uses distinct file dates. Each event chunk must span one UTC day.

The command scans **all retained quotes and trades**, including compressed rows, so it can be
expensive on large databases. For each UTC day and the whole hypertable, it divides the sum of
`pg_column_size(raw)` by the sum of `pg_column_size` for the whole rows. This measures the share
of logical row bytes with zero sampling error. Compression and indexes prevent using that share
to predict disk savings. In JSON, `sample_rows` counts all rows measured. Empty sets have a
null `raw_share_estimate` and `raw_share_sampling_error`.

**Upgrading.** Run `markets-migrate` after pulling a newer version. It refuses a database whose
schema is newer than the code. It adds new columns, and it rebuilds any per-minute aggregate whose
definition (`sql/aggregates/`) changed, including those made by an earlier unversioned schema:
it drops the aggregate, creates it again and refreshes it over all the rows held. That can take
a while on a large database, and each rebuild is logged.

The Rust workspace builds and tests on its own:

```sh
cd rust
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

`rust/rust-toolchain.toml` pins the toolchain; [rustup](https://rustup.rs) fetches it on first
use.

### What the prototype does

- **Collects** every minute file of the configured DMD feeds as it appears, checking the
  catalogue every 30 seconds with four downloads at a time (both configurable). It saves the
  original bytes before parsing, then commits the SHA-256, byte count (`files.bytes`) and UTC
  time of storage (`files.kept_at`) together with the parsed rows. Older records keep nulls
  for unknown metadata.
- **Checks for corrections** after new files. Each round downloads up to eight previously
  claimed minute files from today and yesterday (UTC), rotating across all configured feeds.
  Tune `collector.recheck_days` and `collector.rechecks_per_round` to fit the feed and bandwidth.
  Checks depend on the catalogue still listing the file. The rotation restarts on process start.
  A matching SHA-256 does nothing. Different bytes, even of the same size, land beside the
  first copy as `<name>.<sha256>`. Look up either path by digest if a prior load failed.
  The collector records each new digest in `file_versions` with its size, time and the previous
  digest (`replaces_sha256`). Version 1 stays in `files`. A legacy file with no digest has an
  unknown predecessor digest on its first recheck. Corrections await review and do not change
  published counts or prices. The prototype has no approval command yet.
- **Normalises** the three layouts the feeds use (pre-trade, UK post-trade, EU post-trade) into
  `quotes` and `trades` hypertables, keeping every original line; a zero price is no order,
  percentage-quoted bonds get the right notional, trades are placed by publication time. What
  cannot be read as published (a value that is not a number, a missing publication time) is
  counted per file in `files.problems`, never silently changed; a trade without a publication
  time is placed at its file's minute and flagged `published_estimated`. An empty or short
  download is refused and fetched again on the next round.
- **Aggregates** per minute and instrument in continuous aggregates (`quotes_1m`, `trades_1m`),
  refreshed for the minutes just loaded, so every view reads minutes, not rows.
- **Names instruments** from [OpenFIGI](https://www.openfigi.com/api), preferring the home market's
  listing, within OpenFIGI's rate limits; unknown ISINs are asked again after a week.
- **Serves** an HTTP API (`/api/feeds`, `…/summary`, `…/coverage`, `…/instruments`, `…/candles`,
  `…/rows`, `/api/glossary`, `/healthz`) and the explorer, with trade figures per instrument and currency
  (amounts in different currencies are never added together): per feed and UTC day, a window picked by preset,
  time or a drag on the activity chart; instruments sortable and searchable by name, ticker or
  ISIN; each day's coverage (below); a panel per instrument with candles (1 minute to 1 hour) and its rows as published; the
  raw rows with flags and venue codes explained; a guide to the data; light and dark schemes.

- **Reports coverage** per feed and UTC day (`/api/feeds/{feed}/coverage?day=YYYY-MM-DD`). No
  feed publishes its schedule, so the minutes expected are its observed session: every minute
  from its first file of the day to its last. Each is *seen* (a file with lines, even if every
  line was rejected), *empty* (a file with only its header: the feed published nothing then) or
  *missing* (no file), and the runs of missing minutes are listed as gaps. The explorer says how
  many minutes are missing in the day's header and hatches the gaps on the activity chart.

## How it works

```text
 feed files ──▶ market-ingest ──▶ original bytes kept (SHA-256, fsync, rename)
                     │
                     ▼ typed batches
                market-store ── one transaction: events + file version + batch ──▶ ingestion head I
                     │
                     ▼ committed batches, in order
                market-engine ── latest state, minute bars, day summaries ─────▶ visible head Q
                     │
       nightly ──────┴──▶ archive (DuckLake: Parquet + catalog), verified ───────▶ release head B
                                                                       B ≤ Q ≤ I
                market-query ── reads the recent store, the archive, or a release plus the tail
```

- **Every source event is kept once**, with its file version and line, so a batch can be replayed
  and an answer traced to the bytes it came from.
- **Several clocks per event**: when it happened, when it was published, when it was distributed,
  when it was received, and when a strategy could first have used it. Research asks with a
  knowledge cutoff, and never sees what was not yet known.
- **Exact numbers**: prices and quantities are decimals with declared units, never floats.
- **Reads are prepared when data arrives**: the latest quote per series, minute bars that roll up
  into any longer bar, and day summaries, so a dashboard reads a few rows.
- **The archive is published, verified, then trusted**: local data is deleted only after a
  verified release holds it.

The full design, with its reasons and its open questions, is [docs/DESIGN.md](docs/DESIGN.md).

## Configuration

One TOML file configures a deployment: `markets.toml` in the working directory, or the path in
the environment variable `MARKETS_CONFIG`. Every program reads and checks it when it starts; an
unknown key, a value of the wrong type or out of range, an empty or blank string, or a missing
required option stops it with a message naming the key. Relative paths in the file are taken
from the file's directory.

Secrets are never written in the file. An option ending in `_env` holds the *name* of an
environment variable, and the program reads the secret from that variable, which must then be
set and not blank. A database URL holding a password or any other option libpq treats as secret
is refused. Error messages and the programs' logs never show a secret's value.

[`examples/minimal.toml`](examples/minimal.toml) has only what is required;
[`examples/full.toml`](examples/full.toml) sets every option. Both are loaded by the tests.

| Option | Type | Default | Meaning | Example |
|---|---|---|---|---|
| `database.url` | string | required | PostgreSQL with TimescaleDB, as a libpq URL or `key=value` string, without a password or any other secret | `"postgresql://markets@db.example.com:5432/markets?sslmode=require"` |
| `database.password_env` | string | unset | the environment variable that holds the database password; unset, libpq looks in `PGPASSWORD` and `~/.pgpass` | `"MARKETS_DATABASE_PASSWORD"` |
| `collector.feeds` | list of strings | unset | the feeds to collect and show, from `trq-uk-pre`, `trq-uk-post`, `trq-eu-pre`, `trq-eu-post`, `lse-pre`, `lse-post`, `echo-uk-post`, `echo-eu-post`; unset, all of them | `["lse-pre", "lse-post", "trq-uk-pre", "trq-uk-post"]` |
| `collector.round_seconds` | integer, 1 to 3600 | `30` | seconds between two rounds; each round asks the feed's catalogue for new files | `60` |
| `collector.recheck_days` | integer, 1 to 7 | `2` | UTC days including today in which to recheck claimed files for corrections | `1` |
| `collector.rechecks_per_round` | integer, 1 to 100 | `8` | maximum number of claimed files to download again per catalogue round across all feeds | `4` |
| `collector.concurrency` | integer, 1 to 16 | `4` | files downloaded at the same time | `2` |
| `collector.user_agent` | string | unset | the User-Agent sent to the feed and to OpenFIGI, naming you and a contact; unset, `markets-core/<version> (+https://github.com/white07S/markets-core)` | `"example-collector/1.0 (+https://example.com/contact)"` |
| `originals.dir` | string | `"originals"` | where each file's original bytes are kept, as `<feed>/<date>/<name>` | `"/srv/markets/originals"` |
| `retention.days` | integer, 1 to 36500 | unset | drop rows and per-minute aggregates older than this many days, applied by `markets-migrate`; unset, keep everything | `90` |
| `api.host` | string | `"127.0.0.1"` | the IP address the API listens on; `0.0.0.0` or `::` for every interface | `"0.0.0.0"` |
| `api.port` | integer, 1 to 65535 | `8000` | the port the API listens on | `8080` |
| `api.web_dir` | string | unset | the built explorer (`npm run build` in `web/`); unset, `web/dist` in the checkout | `"/srv/markets/web"` |
| `api.theme_css` | string | unset | a CSS file served as `/theme.css` after the built-in theme, to restyle the explorer without rebuilding | `"theme.css"` |
| `names.openfigi_key_env` | string | unset | the environment variable that holds an [OpenFIGI API key](https://www.openfigi.com/api), for larger and faster lookups; unset, no key | `"OPENFIGI_API_KEY"` |

**The explorer's look** is the CSS variables in [`web/src/theme/default.css`](web/src/theme/default.css):
fonts, colours (light and dark), corners and spacing. Replace that file before building, or set
`api.theme_css` to a file that overrides some of the variables, like
[`examples/theme.css`](examples/theme.css).

## Deployment

Nothing to deploy yet. The planned shape, one `compose.yaml` at the root of this repository:

| Service | What it does | Optional |
|---|---|---|
| `db` | PostgreSQL with TimescaleDB, data in a named volume | yes: point `database.url` at your own server instead |
| `migrate` | applies the schema, then exits; every other service waits for it | no |
| `collector` | discovers, downloads, keeps and loads feed files | no |
| `api` | the HTTP API, and the explorer's built web client at `/` | no |
| `s3` | an S3-compatible store for originals and the archive | yes: profile `s3`, or use any S3 bucket |

One image, published to the GitHub Container Registry for every release tag, runs `migrate`,
`collector` and `api` with different commands. Configuration is one file mounted into the
containers; secrets come from environment variables it names. Without Docker, the same programs
run under systemd against an existing PostgreSQL; an example unit file will be under `examples/`.

## Extending

The extension points planned in the design:

- **Feed adapters** (`market-ingest`): discover files, fetch bytes, map a header to typed events.
- **Identifier resolvers** (`market-core` port): map a source identifier (an ISIN, say) to a name
  and listing, from any reference data service.
- **Archive targets** (`market-query`): where verified releases live.

Each will have a written contract and a test suite any implementation can run against itself.

## Versioning

Semantic versions, `v0.x.y` until the API is declared stable; a minor version may change any
public item until then, and [CHANGELOG.md](CHANGELOG.md) says how. Depend on a release tag:

```toml
[dependencies]
market-core = { git = "https://github.com/white07S/markets-core", tag = "v0.1.0" }
```

## Licence

Licensed under the Apache License, Version 2.0 (see `LICENSE` and `NOTICE`).
