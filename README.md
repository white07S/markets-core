# markets-core

Building blocks for a market data platform that records delayed exchange data event by event,
serves it to an explorer in milliseconds, and replays it for research exactly as it was known at
any moment. Written in Rust, with a Python package for research.

**Run your own.** The goal is that anyone can record their own market data with one command:
`docker compose up` starts the database, the feed collector, the API and the explorer, with an
optional S3-compatible store for the archive. You choose the feeds, the storage and the
retention in one configuration file; the data you collect stays yours.

> **Status: working prototype.** A Python collector, an HTTP API and a web explorer
> ([`python/`](python), [`web/`](web), [`sql/schema.sql`](sql/schema.sql)) record DMD feeds today
> and run as the Docker Compose stack; the Rust crates below then replace their parts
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
| [`market-collector`](rust/crates/market-collector/README.md) | The collector's composition root: `markets.toml`, the HTTP client and the clock, wired to the scheduler. |
| [`market-store`](rust/crates/market-store/README.md) | PostgreSQL with TimescaleDB: schema, bulk COPY, the batch ledger, the serving tables. |
| [`market-engine`](rust/crates/market-engine/README.md) | Quote state, trade lifecycles and corrections, incremental bars and summaries, replay. |
| [`market-query`](rust/crates/market-query/README.md) | One request model (series, range, basis, knowledge cutoff, version) routed across the recent store and the archive. |
| [`market-originals`](rust/crates/market-originals/README.md) | A second copy of every original: uploads each file version's bytes from the landing area to S3-compatible storage and verifies them there. |
| [`market-fundamentals`](rust/crates/market-fundamentals/README.md) | The `markets-fundamentals` program: a universe of listed companies, every fact they filed, and normalised quarterly and annual figures. |
| [`market-archive`](rust/crates/market-archive/README.md) | Reads the archive's verified releases (Parquet on S3) for `market-query`, through the manifest the store records. |
| [`market-py`](rust/crates/market-py/README.md) | Python bindings: `latest`, `bars`, `events`, `snapshot`, `replay`, returning Arrow. |

## Quick start

You need [Docker](https://docs.docker.com/get-docker/) with Compose v2.24 or later.

```sh
git clone https://github.com/white07S/markets-core && cd markets-core
cp examples/compose.toml markets.toml
(umask 077; echo "MARKETS_DATABASE_PASSWORD=$(openssl rand -hex 16)" > .env)   # yours only
docker compose up --detach
```

and open <http://localhost:7100>. That builds the image, starts TimescaleDB, applies the schema,
then starts the collector and the API with the explorer. On first start the collector takes in
the two days the source keeps, oldest first, so the explorer fills as it goes.
`docker compose logs -f collector` shows what it takes in; `docker compose down` stops
everything and keeps the data, `docker compose down --volumes` deletes it.
[Deployment](#deployment) has the services, a database of your own and the S3 store.

`markets.toml` chooses the feeds and the rest (see [Configuration](#configuration)). Every
program reads it once, when it starts, and Compose does not see a change to the file's
contents, so a plain `docker compose up` keeps the old settings running.
After editing `markets.toml`, apply it with:

```sh
docker compose up --detach --force-recreate
```

That starts every container again on the new file (the data stays in the volumes), and
`migrate` applies a changed `retention.days` first. `.env` holds the database password: set it
before the first start, which fixes it, and keep the file readable by you only.

### Without Docker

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

and open <http://127.0.0.1:8000>. Original files land in `originals/` beside `markets.toml`
(`originals.dir`). To work on the explorer with reloading, run `npm run dev` in `web/` and open
<http://127.0.0.1:5173>; it forwards `/api` to the server on port 8000.

Run `uv run markets-sizes` in `python/` (add `--json` for scripts; in Compose,
`docker compose exec api markets-sizes`) for table and aggregate bytes,
daily chunks and compression. Before and after totals cover compressed chunks only. Daily
averages use retained UTC days in the source hypertable, even if an aggregate refresh lags.
`files` and `file_days` (where each file's rows are held) use distinct file dates. Each event chunk
must span one UTC day.

For quotes and trades, the command also measures the share of stored row bytes held by `raw`:
`sum(pg_column_size(raw)) / sum(pg_column_size(row))` for each UTC day, and for the days measured
together. It reads each day in its own statement, so it holds the read lock on one day at a time.
A compressed day is read as stored, without decompressing it: its batches (one row per batch,
`raw` as one compressed value) and any rows written to it since it was compressed. An
uncompressed day is read row by row, which costs a scan of that day. Each chunk in `--json` says
which in `measured` (`compressed` or `rows`), so a day's share changes when it is compressed. The
share cannot predict disk savings from dropping `raw`: indexes and the other columns' compression
change too.

By default every retained day is measured. `--day 2026-01-05` measures one UTC day, `--since
2026-01-05` that day and the later ones; table sizes, days held and compression totals always
cover the whole table. `--timeout SECONDS` (default 300, `0` for none) stops any one statement
that runs longer, which bounds how long a retention or compression job waits for it. In JSON,
each event table and each of its chunks has `rows_measured`, `raw_bytes`, `row_bytes` and
`raw_share` (null when nothing was measured); the table's values are the sums of its chunks.

**Latency.** `uv run markets-bench run --url http://127.0.0.1:8000` replays the explorer's calls
against an API and reports p50 and p95 per call against its target; `markets-bench generate`
fills a database of its own with synthetic days to run it at a chosen size. See
[docs/LATENCY.md](docs/LATENCY.md).

**Upgrading.** Run `markets-migrate` after pulling a newer version (Compose runs it on every
`up`). It refuses a database whose
schema is newer than the code. It adds new columns, and it rebuilds any per-minute aggregate whose
definition (`sql/aggregates/`) changed, including those made by an earlier unversioned schema.
A rebuild stops and names dependent objects so you can review them before retrying. It builds
and refreshes the replacement over all retained rows under a temporary name, then swaps it in
and records its hash in one transaction. A failure leaves the old aggregate available. Allow
time and disk space for both copies during the rebuild. Each rebuild is logged. Upgrading from schema version 3 or
earlier also builds the serving summaries of every day held, one day at a time. Upgrading from
version 4 or earlier records where the rows of every file held are (`file_days`), reading every
row once, one day at a time. Both log each day with how many are left, and a collector of the
new release can take files in meanwhile (a file of a day being summarised waits for it). A collector of an earlier release still running after the upgrade
cannot take a file in: each of its loads is refused, whole, with the message "… was sent by a
collector older than this database's schema" and a hint to restart it on the new release.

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
  original bytes before parsing, then commits the SHA-256, byte count (`files.bytes`) and
  `files.kept_at` together with the parsed rows. In both `files` and `file_versions`, `kept_at`
  is the UTC time when the attempt that recorded the version wrote or found the bytes on disk.
  An earlier attempt may already have stored them. Older records keep nulls for unknown metadata.
  Use real directories and files for originals. The collector refuses symbolic links at the
  originals directory, feed, date and either filename.
- **Checks for corrections** after new files. Each round downloads up to eight previously
  claimed minute files from today and yesterday (UTC), rotating across all configured feeds.
  After each round the collector saves the last recheck's feed and filename in `.recheck.json`
  under `originals.dir` and resumes there on restart. An interrupted round can repeat.
  A failed download gets another chance on the next pass.

  Detection is best effort. A correction must still be listed and available at the next
  successful recheck, before the file leaves the `collector.recheck_days` window. By default
  a Monday file drops out at 00:00 UTC on Wednesday. For 4,800 eligible files, eight checks
  per round and a 30-second pause between rounds mean 600 rounds, about five hours plus
  processing time. A change late on Tuesday can be missed. Adjust `collector.rechecks_per_round`
  and `collector.round_seconds` to fit the feed and bandwidth.
- **Records each distinct digest once** per feed and filename. Version 1 stays in `files`.
  Different bytes land beside the first copy as `<name>.<sha256>`. Look up either path by
  digest if a prior load failed. Each new digest in `file_versions` links to the previous
  distinct digest (`replaces_sha256`). For A → B → A → C, the return to A creates no entry
  and C names B as its predecessor. If version 1 has no digest, the first recheck records
  version 2 with a null predecessor and warns that the predecessor digest is unknown.
  This does not establish that the bytes changed. Review items leave published counts and
  prices unchanged. The prototype has no approval command yet.
- **Backs up originals to S3** when configured. A separate collector loop uploads pending
  files, including corrections and failed loads, without removing local copies. See
  [Verifying originals](#verifying-originals).
- **Normalises** the three layouts the feeds use (pre-trade, UK post-trade, EU post-trade) into
  `quotes` and `trades` hypertables, keeping every original line; a zero price is no order,
  percentage-quoted bonds get the right notional, trades are placed by publication time. What
  cannot be read as published (a value that is not a number, a missing publication time) is
  counted per file in `files.problems`, never silently changed; a trade without a publication
  time is placed at its file's minute and flagged `published_estimated`. An empty or short
  download is refused and fetched again on the next round.
- **Aggregates** per minute and instrument in continuous aggregates (`quotes_1m`, `trades_1m`),
  refreshed for the minutes just loaded, so every view reads minutes, not rows.
- **Summarises each day** as files arrive: in the same transaction as a file's rows, it adds them
  to the serving tables (`serving.feed_minute`, `serving.quotes_day`, `serving.trades_day`; a day
  is the UTC day of the rows' times). A whole day's totals, instrument ranking, activity and
  coverage read these, not the rows or the per-minute aggregates; a shorter window reads the
  per-minute aggregates. `markets-rebuild 2026-01-05 [...]` recomputes days from the rows held
  and the files of the day being rebuilt wait while it runs. Retention drops a day's rows and its
  summaries together (files wait while its job runs); its coverage stays, as its files do.
- **Names instruments** from [OpenFIGI](https://www.openfigi.com/api), preferring the home market's
  listing, within OpenFIGI's rate limits; unknown ISINs are asked again after a week.
  `markets-engine` names them too, in its reference data, with the evidence and the decision of
  each name (below).
- **Serves** an HTTP API (`/api/feeds`, `…/summary`, `…/coverage`, `…/instruments`, `…/candles`,
  `…/rows`, `/api/glossary`, `/healthz`) and the explorer, with trade figures per instrument and currency
  (amounts in different currencies are never added together): per feed and UTC day, a window picked by preset,
  time or a drag on the activity chart; instruments sortable and searchable by name, ticker or
  ISIN; each day's coverage (below); a panel per instrument with candles (1 minute to 1 hour) and its rows as published; the
  raw rows under each file's own header, with flags and venue codes explained; a guide to the data; light and dark schemes.
  A whole day opens with one request, `/api/feeds/{feed}/day?day=YYYY-MM-DD[&limit=N]`: the
  summary, the coverage and the first `limit` instruments (default 100, at most 500) in the
  default order, read in one round trip to the database. Refreshes, narrower windows, other
  pages, sorts and searches use the separate endpoints.

- **Serves company fundamentals** under `/api/fundamentals`, read-only, from the schema
  `fundamentals`, which the loader `market-fundamentals` fills (before its `migrate` has run they
  answer 503, and the rest of the API works as ever). In a path, `BRK-B`, `BRK.B` and `BRK%2FB` all
  find `BRK/B`, in any case. Stored numbers are written digit for digit, in the company's
  reporting currency. `/docs` has every parameter and what each answer means.

  | Endpoint | Answers |
  |---|---|
  | `/universes` | each list of companies, its current members and how many are loaded |
  | `/companies?universe=&q=&sector=&kind=&state=&limit=&offset=` | the current members, filtered; `q` is the start of a symbol or part of a name |
  | `/companies/{symbol}` | the company: names, identifiers, all its symbols, load state, first and last period held |
  | `/companies/{symbol}/statements?period=quarter\|annual&basis=latest\|first&from_year=&to_year=&as_of=` | every fiscal period held, oldest first, with margins, free cash flow, growth and trailing four quarters |
  | `/companies/{symbol}/facts?taxonomy=&tag=&limit=&cursor=` | the facts as filed, restatements included, in pages |
  | `/companies/{symbol}/filings?form=&limit=&cursor=` | its filings, newest first, in pages |
  | `/metrics` | the figures served, with the reported tags that state each |

  For what was known at a moment, ask for `basis=first` with `as_of`. With `basis=latest`, `as_of`
  hides a figure that a later filing restated; it does not bring back the one it replaced. A login of the API's own (`api.url`) needs `USAGE` on the schemas `fundamentals` and
  `ref` and `SELECT` on every table of `fundamentals` and on `ref.listing`,
  `ref.instrument_party`, `ref.entity_detail` and `ref.identifier`.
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

## Verifying originals

For a second copy, add the `[s3]` section from [the full example](examples/full.toml) to
`markets.toml`. All five settings are required together. Omit the section for local storage
only. Set both named environment variables, run `markets-migrate`, then start `markets-collect`.
Use an existing bucket that supports conditional PUT (`If-None-Match: *`). The collector needs
permission to write and read objects. The check also needs permission to list the bucket.

The object key mirrors the local path under `originals/<feed>/<day>/`, including the
`.<sha256>` suffix on changed files. The uploader checks each local digest and sends
`x-amz-checksum-sha256`, `Content-MD5` and the SHA-256 as `x-amz-meta-sha256`. HEAD must return
the same length and, when present, the same `x-amz-meta-sha256`. A store that returns
`x-amz-checksum-sha256` must return the same digest. Otherwise the `ETag` must equal the MD5 of the
local bytes, as it does for a single-part PUT without encryption by a KMS key, and an object
written by the uploader must carry `x-amz-meta-sha256` (metadata names are compared without
case). Before its first PUT of an original it records `put_at`. Only an object from before that
PUT may lack the metadata, and is then verified by length and `ETag` alone: one whose
`Last-Modified` is more than an hour before `put_at` (the hour allows for the store's clock and
the database's to differ). A 412 alone proves nothing, as another uploader's PUT may have
overtaken ours. An object without metadata written less than an hour before `put_at` stays
pending; after that hour, set the row's `put_at` to null and the next round verifies it. Then it records
`uploaded_at` and `remote_sha256` in `files`, `file_versions` or `unloaded_originals` (files
that failed to load); when such a file loads later, these and `put_at` move with it. It never
replaces an existing object. Transient errors trigger retries with backoff. Unverified files
stay pending across rounds and restarts, even after they leave the catalogue. Uploads cover all
recorded feeds. Keep the bucket and local directory paired with the database as upload receipts
refer to that destination.

`markets-engine` does the same for the originals it keeps, with the same keys, conditional PUT
and verification, when `markets.toml` has the `[s3]` section: each file version it commits is
recorded as pending in `ingestion.original_uploads` (store migration 13) in the same
transaction, and a worker of its own uploads the pending ones every collector round, records
each verified upload with its key, and never removes the landing area's copy. Both programs can
share a landing area and a bucket: a version both kept is one object, and whichever uploads it
second verifies the first's. Its metrics `markets_originals_pending` and
`markets_originals_oldest_pending_seconds` show what has no verified copy yet
([`market-service`](rust/crates/market-service/README.md)).

Run `uv run originals-check 2026-01-05` from `python/` to compare a day's local files,
database records and S3 objects. This read-only check exits nonzero for missing or extra
files, differences in size or digest, and unverified uploads. It also reports legacy records
without a known digest and files kept before a database connection could be made. The
collector cannot verify those against a recorded digest until a new landing is recorded.

### Checking a store without additional checksums

The tests use a simulated store. Before relying on a store that keeps no additional checksums
(HEAD with `x-amz-checksum-mode: ENABLED` returns no `x-amz-checksum-sha256`), run these steps
once against it, with a scratch bucket and database:

1. Configure `[s3]` for the scratch bucket and run `markets-collect` until a round has uploaded
   a day. `originals-check <day>` must print that local originals, database and S3 agree, and a HEAD of
   one object must show its `x-amz-meta-sha256` and no `x-amz-checksum-sha256`.
2. Replace one uploaded object's bytes with others of the same length (delete it, put the new
   bytes without metadata). `originals-check <day>` must report that the `ETag` is not the MD5.
3. For an object from before the metadata: delete one object, put its original bytes back
   without metadata, and wait more than an hour. Then, for that row, set `uploaded_at` and
   `remote_sha256` to null and `put_at` to the current time, as if a first PUT had been recorded
   but never sent, and let a round run. The log must show no error for it, and the row must have
   `uploaded_at` again. Do the same with another object without waiting the hour: its row must
   stay pending, logged as having no `x-amz-meta-sha256` after a PUT.

## The archive

`markets-archive` publishes closed days of the event store as Parquet, with a
[DuckLake](https://ducklake.select) catalog in PostgreSQL, to the `[s3]` bucket under `archive/`.
Run it nightly, from a timer or cron (in Compose: `docker compose run --rm api markets-archive`).
It needs the event store's schema (`market_store::migrate`, schema v2), an `[archive]` section,
and DuckDB's extensions, installed once with `markets-archive --install-extensions` (the image
has them); a run never downloads them.

A run, under one PostgreSQL advisory lock held by every heavy job, so that only one runs at a
time (the run's session has the application name `markets-archive`):

1. **Chooses the batches** B+1 … U, where B is the release head (`ingestion.heads.verified`) and
   U the last batch committed before the current UTC day began, never beyond the projection head
   Q. Corrections to days already archived come with the batches that carry them.
2. **Writes and uploads** one Parquet file (ZSTD) per event table (`quote_events`,
   `trade_reports`, `late_events`) and UTC day, in the store's replay order (original
   nanosecond clock, source sequence with nulls first, file version, line), to
   `archive/data/<table>/<day>/<release>-<sha256 prefix>.parquet`. Amounts, enums and sequence
   numbers are kept as PostgreSQL's text, so nothing is rounded. Each upload is verified like an
   original (see [Verifying originals](#verifying-originals)): on a store without SHA-256 on HEAD,
   by length, the `ETag` as MD5 and `x-amz-meta-sha256`. A failed upload is retried with backoff;
   a run that still fails commits nothing, and the next run starts the release again: its files
   are named by content, so one uploaded before is verified and kept, never overwritten.
3. **Commits** the files to the catalog in one snapshot, tagged with the release id
   (`<first batch>-<last batch>`, twelve digits each) and a manifest of the files and their
   digests, and adds the release to `lake.releases`. The same snapshot moves
   `lake.release_head` from the batch before the release to its last: a publisher whose lock's
   session died, and that reaches its commit after another has published, finds the head moved
   and commits nothing (two commits at the same moment conflict in DuckLake).
4. **Verifies** the snapshot: every object again, then, for every table, UTC day and series, the
   number of rows and a digest of their values read back from the lake against the same in
   PostgreSQL, and each table's total in the lake, over the days compared and in PostgreSQL
   counted without days, and that every file keeps the replay order. The digest is the sum of the first 60 bits of each row's MD5, so it does
   not depend on the order rows are read in. Days are fixed 24-hour UTC ranges, whatever the
   database's time zone.
5. **Points** B to U, only if B is still the value it read, and in the same transaction records
   the release for readers: `ingestion.releases` and `ingestion.release_files` (each file's
   table, UTC day, object key, length, SHA-256 and, for late events, the distribution times of
   its quotes). B moves only to a recorded release (store migration 7). A run also records any
   release up to B that a version before migration 7 published, from the catalog, after verifying
   it against the store as step 4 does. A release that fails verification is
   refused and B stays: every later run verifies that release again and publishes nothing newer
   until it passes (repair the object) or the catalog is restored from the previous release's
   backup. A run that stopped after the commit finds the release in the catalog and finishes it.
6. **Backs up the catalog**: every table of `archive.catalog_schema`, columns and rows from one
   snapshot of the database, to `archive/catalog/<release>/<time of the run>/`, with a
   `manifest.json` written last, which records the digest of the release's contents. A release
   counts as backed up only when one of its manifests reads back as uploaded, every file it lists
   is in the bucket as listed, and it records the contents of the release in the catalog (the
   same batch range taken in again with other rows, after the store was restored to an earlier
   point, is other contents); otherwise the run writes another copy. The release B names is backed up before a newer one is published,
   so its backup exists when that one has to be undone. `markets-archive --restore-catalog
   <release>` loads the newest copy that checks out into an empty schema, checking each file's
   SHA-256 against the manifest, then verifies the restored release against the store as a run
   would; a copy that does not match is removed again and the next older one tried.

DuckDB runs with `archive.duckdb_threads` threads and `archive.duckdb_memory_mib` of memory,
spilling to `archive.work_dir`; the process's data memory is bounded by
`archive.process_memory_mib` (`RLIMIT_DATA`), since DuckDB's limit does not cover every
allocation. The publishing login needs the `markets_publish` role (it reads the store and may
move B) and the right to create the catalog's schema. The run exits nonzero when it refuses or
fails, naming why.

**Reading the archive.** Attach the catalog with DuckDB and read only batches up to B: later
batches belong to a release that is not verified yet.

```sql
INSTALL ducklake; INSTALL postgres; INSTALL httpfs;
CREATE SECRET (TYPE s3, KEY_ID '...', SECRET '...', ENDPOINT 'storage.example.com', URL_STYLE 'path');
ATTACH 'ducklake:postgres:host=db.example.com dbname=markets user=example_reader' AS lake
    (METADATA_SCHEMA 'lake', READ_ONLY);
SELECT feed_id, count(*) FROM lake.trade_reports
WHERE batch_id <= 1234 -- B, from ingestion.heads.verified
GROUP BY feed_id;
```

## Eviction

`markets-evict` drops the event rows of old UTC days from the store once verified releases of the
archive hold every one of them, so the database's disk holds recent days only and history lives
in the archive. Run it after `markets-archive` (in Compose: `docker compose run --rm api
markets-evict`), with an `[evict]` section that says how many days to keep (`evict.keep_days`)
and the `[archive]` and `[s3]` sections the releases were published with. It takes the same
advisory lock as the archive, so the two never run at once. It logs in with the `markets_evict`
role (`evict.url`), the only role that may drop event chunks, and only through
`market.evict_day`; it refuses to run as a superuser or as the owner of the event tables.

**Retention first.** Once a day is evicted, the archive holds its only copy, so eviction relies
on S3 Object Lock. Set `archive.retain_days` (and `archive.retention_mode`) on a bucket with
versioning and Object Lock enabled: each `markets-archive` run then reads every recorded release
file that has no retained version yet, checks its bytes against the store's record, puts that
exact version under retention and records the version, mode and end in
`ingestion.release_files`. Only the publishing role can write that record. A day whose files
have no recorded retained version is kept. On a versioned bucket a plain DELETE adds a delete
marker, which hides the object by key; the retained version itself stays, and every reader
(`markets-evict` and `market-archive`) reads that recorded version once there is one, never
whatever the key's current version has become.

**How long releases are kept:** for as long as the store records them, which is for good. Each
`markets-archive` run extends the retention of every recorded version to `archive.retain_days`
from the run once less than half of it is left, after checking its bytes against the record
again. With retained files recorded, a run without `archive.retain_days` fails rather than let
their retention lapse.

Each day older than `evict.keep_days` that a release records a file of is taken in turn, oldest
first, one UTC day at a time:

1. **Plan**, from the store: B is set, the store records the releases up to it, every event row
   of the day (quotes, trade reports, late events) is in a batch up to B, and each release's rows
   of the day are as many as its recorded file of that day holds. A day with a row after B is
   kept for a later run. So is a day the store holds back (`market.eviction_hold`):
   - a release holding rows of it was verified less than `evict.overlap_days` ago (the store
     records when, by its own clock), so a fault in a new release comes to light while the
     store still has the rows;
   - an open reconciliation defect touches it: a file version held for review whose logical
     file has rows on the day, an unresolved identifier on a row of the day, or a period of
     the day whose coverage (`ingestion.feed_coverage`) is `expected` or a `gap`. Trade chains
     left orphan or unresolved do not hold a day: they may never resolve, and a later report
     that resolves one is handled by a restore (below);
   - it was restored, and the projector has not yet passed the batches ingested by then.

   Before any day, the catalog backup of the release B names, which `markets-archive` records
   in the store (`ingestion.catalog_backups`), must check out in S3: its manifest is the bytes
   recorded, and it and every table file it lists are as uploaded. Without one recorded, every
   day is kept; one that does not check out stops the run with exit status 1.
2. **Verify** each of those files again, in the version the archive retained: download it,
   check its length and SHA-256 against the record and against what S3 states, check its replay
   order, and compare its rows and their digest, per series, with the store's rows of its
   release's batches on that day. S3 must state, for that version, the recorded Object Lock mode
   and a retention lasting a day at least.
3. **Drop**, in one READ COMMITTED transaction: take the release head's row exclusively (every
   reader of the recent store and every writer takes that row first, so none is in a snapshot
   that could still need the rows; `evict.lock_timeout_seconds` bounds the wait), check that B
   has not moved, plan the day again and find it unchanged, compare the store's rows with what
   was verified, HEAD every retained version again for its digest and its retention, then drop
   the day's chunks and record the eviction (`ingestion.evictions`). The store checks the plan's
   conditions once more itself before it drops anything (`market.evict_day`, the hold above
   included), and refuses a day with a file that has no recorded version retained for a day at
   least. A crash leaves the day whole or gone.

`markets-evict --dry-run` runs the same checks, the last step included, then rolls the drop back;
it lists each day with what would go and why it is safe, or why it is kept. `--day YYYY-MM-DD` takes one day only.
A release that fails verification (a changed or missing object, rows that differ from the store)
stops the run with exit status 1, and nothing more is evicted until it is resolved.

What stays: the trade lifecycle (`market.trade_lifecycle`), file versions, reviews and the serving
tables. Afterwards:

- `market-query` with an archive (`Store::with_archive`) answers exactly as before, since the
  batches up to B come from the release. Without one (`Store::new`), a request that needs an
  evicted batch fails with `ReadError::Evicted` rather than answer without its rows.
- A batch that would recompute an evicted day (a late correction to it, a quote of a minute
  whose late quotes were received on an evicted day, a review of one of its files) is not
  projected: the projector stops there with `ProjectError::Evicted`, visible as I − Q, until
  the day is restored. Keep `evict.keep_days` beyond the time your feeds take to correct a day,
  so that this stays rare.
- `markets-archive --restore-catalog` still verifies a restored release: an evicted day of it is
  checked against the file the store recorded when the day was evicted.

**Restoring a day.** `markets-evict --restore YYYY-MM-DD` puts an evicted day's event rows back
into the store from the release files that hold them, so the projector can go on:

1. Every release file of the day, up to the last batch its evictions reached, is downloaded in
   the version the archive retained and checked as in step 2 against its record (length,
   SHA-256, what S3 states, replay order, rows).
2. In one READ COMMITTED transaction, under the same lock on the release head as a drop, its
   rows are staged and `market.restore_day` moves them into the event tables: it refuses
   unless the day is evicted, the store holds none of its rows up to that batch, and the staged
   rows are of the day and as many per release and table as each recorded file holds. The rows
   then in the store are compared, series by series, with the files' before it commits, and
   the day's evictions are marked restored (`restored_ns`, and the ingestion head at that
   moment).
3. The projector then applies the batch it refused over the whole day. The day becomes a
   candidate again: it is evicted once a release holds every row of it (the correction
   included) and the projector has passed the batches ingested when it was restored.

`--dry-run --restore` checks everything and rolls back. A restore that cannot proceed (a file
that does not check out, a reader holding the store past `evict.lock_timeout_seconds`) exits
with status 1 and changes nothing.

**Before the first eviction:** let `markets-archive` record every release up to B in the store
(a run does it for releases published before the store kept them). It verifies each one against
the store's rows, which is possible only while they are still there, so `markets-evict` refuses
to run while B names a release the store has not recorded. Test a restore of the database and of
the catalog first, too: after eviction the archive is the only copy of those rows.

## The explorer on the engine's store

`markets-api` reads the tables `markets-collect` fills unless `api.store = "engine"`: it then
reads the store `markets-engine` fills (`serving_v2`, `market` and `ingestion`), so a deployment
can stop `markets-collect` and keep its explorer current. Give it a login of its own granted the
`markets_read` role and nothing else (`api.url`, `api.password_env`):

```toml
[api]
store = "engine"
collector_before = "2026-01-05"   # optional: earlier days from the collector's tables
url = "postgresql://markets_reader@db.example.com:5432/markets?sslmode=require"
password_env = "MARKETS_API_PASSWORD"
```

```sql
CREATE ROLE markets_reader LOGIN PASSWORD '…' IN ROLE markets_read;
```

**Every answer names the revision it is as of**: the projection head Q and the number of reviews
the projector has applied, as `"revision": {"batch": Q, "reviews": n}` in an answer that is an
object (and in each day of `/api/feeds`), and as the header `Markets-Revision: Q.n`. Each answer
is read in one snapshot, so all of it is of that revision; a cache keys on it.

**Days before the engine started.** Choose one:

- **Read them where they are.** `api.collector_before` names the first UTC day read from the
  engine's store; earlier days are read from the collector's tables, which nothing writes once
  `markets-collect` is stopped. `markets-migrate` grants `markets_read` what the API reads there
  once that role exists, so run it after `markets-engine migrate` (a later run does it too).
- **Take the kept originals in.** The engine keeps originals in the same layout as the collector
  (`<originals.dir>/<feed>/<date>/<name>`), and at every start it takes in each kept file of its
  feeds that its store does not hold. Pointing `originals.dir` at the collector's, or copying
  files there (from the bucket, say), brings those days into the engine's store, each file once;
  leave `api.collector_before` unset then. Files are committed as found, so a long history takes
  a while and its availability is estimated (`dmd-minute-plus-delay`), not observed.

**What the views are, read from the engine's store.** The same endpoints and shapes, with these
differences by design (`python/tests/test_explorer_engine.py` compares both on the same files
and lists each one):

- An instrument is a **series** (`series`, with its instrument code as `isin`): an order book, or
  an instrument at one MIC of execution in one currency. `/candles` and `/rows` take `series=`
  where the collector's days take `isin=`.
- **Counts are as published** (rows, distinct series, activity per minute): quotes by
  distribution time, trade reports by publication time, or by execution time for a report that
  gives none. A file version held for review counts nowhere.
- **Trade figures are effective trades by execution minute**: a cancellation takes its trade
  out, an amendment replaces it, and a report of an older trade counts on the day it was
  executed. `notional` is cash turnover (price × quantity of reports in monetary notation only);
  an instrument's `last` is its last trade's execution time.
- **Times are exact**: the original clock floored to the microsecond.
- **Rows of an evicted day** are in the archive only: `/rows` answers `409` for them, while the
  day's figures still come from the serving tables.
- A day's ranking sums the day's minute rows (no table per series and day is kept); names come
  from the collector's `instruments` table where it exists, which the engine does not fill.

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
| `database.ca_file` | string | unset | a PEM file of the certificate authorities the server's certificate must chain to (for a server whose certificate a private CA signed), checked with its host name, and TLS is then required (`markets-engine` turns `sslmode=prefer` into `require`); unset, `markets-engine` trusts the Mozilla roots. The Python programs give it to libpq as `sslrootcert` with `sslmode=verify-full`, so `database.url` must not name `sslrootcert` or `sslmode=disable` | `"database-ca.pem"` |
| `collector.feeds` | list of strings | unset | the feeds to collect and show, from `trq-uk-pre`, `trq-uk-post`, `trq-eu-pre`, `trq-eu-post`, `lse-pre`, `lse-post`, `echo-uk-post`, `echo-eu-post`; unset, all of them | `["lse-pre", "lse-post", "trq-uk-pre", "trq-uk-post"]` |
| `collector.round_seconds` | integer, 1 to 3600 | `30` | seconds between two rounds; each round asks the feed's catalogue for new files | `60` |
| `collector.recheck_days` | integer, 1 to 7 | `2` | UTC days including today in which to recheck claimed files for corrections | `1` |
| `collector.rechecks_per_round` | integer, 1 to 100 | `8` | maximum number of claimed files to download again per catalogue round across all feeds | `4` |
| `collector.concurrency` | integer, 1 to 16 | `4` | files downloaded at the same time | `2` |
| `collector.parse_workers` | integer, 1 to 16 | `2` | files parsed and committed at the same time by the Rust collector | `1` |
| `collector.queue_files` | integer, 1 to 10000 | `64` | files the Rust collector holds between download and commit, at most; when full, downloads wait | `32` |
| `collector.queue_mib` | integer, 1 to 65536 | `256` | MiB of file bytes the Rust collector holds between download and commit, at most (one larger file passes alone); when full, downloads wait | `128` |
| `collector.waiting_mib` | integer, 1 to 1048576 | `4096` | MiB of kept files the Rust collector lets wait to be committed (while the database is unavailable, say) before it stops downloading new ones; they stay in the feed's catalogue until commits make room | `1024` |
| `collector.user_agent` | string | unset | the User-Agent sent to the feed and to OpenFIGI, naming you and a contact; unset, `markets-core/<version> (+https://github.com/white07S/markets-core)` | `"example-collector/1.0 (+https://example.com/contact)"` |
| `collector.dmd_url` | string | `"https://dmd.lseg.com/api/web"` | the DMD site's API, where the collector asks for the catalogue (`/files`) and each file's download link (`/download`); change it only for a mirror or a test feed | `"http://feed.example.com:8080/api/web"` |
| `originals.dir` | string | `"originals"` | where each file's original bytes are kept, as `<feed>/<date>/<name>` | `"/srv/markets/originals"` |
| `s3.bucket` | string | required | existing bucket for originals and, under `archive/`, the archive | `"example-originals"` |
| `s3.endpoint` | string | required | S3 endpoint URL without credentials, query or fragment | `"https://storage.example.com"` |
| `s3.region` | string | required | region for signing requests | `"us-east-1"` |
| `s3.access_key_id_env` | string | required | the environment variable holding the access key ID | `"S3_ACCESS_KEY_ID"` |
| `s3.secret_access_key_env` | string | required | the environment variable holding the secret access key | `"S3_SECRET_ACCESS_KEY"` |
| `archive.url` | string | unset | the database login that publishes the archive (the `markets_publish` role, allowed to create tables in `archive.catalog_schema`), as `database.url` and in the same database; unset, `database.url` | `"postgresql://markets_archive@db.example.com:5432/markets?sslmode=require"` |
| `archive.password_env` | string | unset | the environment variable that holds that login's password; unset, libpq looks in `PGPASSWORD` and `~/.pgpass` (or `database.password_env` when `archive.url` is unset) | `"MARKETS_ARCHIVE_PASSWORD"` |
| `archive.catalog_schema` | string | `"lake"` | the PostgreSQL schema that holds the DuckLake catalog of the archive | `"archive_catalog"` |
| `archive.work_dir` | string | `"archive-work"` | where a release's Parquet files are written before they are uploaded; emptied after each release | `"/srv/markets/archive-work"` |
| `archive.duckdb_threads` | integer, 1 to 64 | `2` | threads DuckDB may use for a release | `4` |
| `archive.duckdb_memory_mib` | integer, 64 to 1048576 | `1024` | MiB of memory DuckDB may use before it spills to `archive.work_dir` | `2048` |
| `archive.process_memory_mib` | integer, 256 to 1048576 | `3072` | MiB of data memory the whole `markets-archive` process may allocate (`RLIMIT_DATA`), above `archive.duckdb_memory_mib`, since DuckDB's setting does not bound every allocation | `4096` |
| `archive.retain_days` | integer, 1 to 36500 | unset | days for which `markets-archive` puts the exact object version of each release file it has verified under S3 Object Lock retention, and records it, and extends that retention to this many days from the run once less than half of it is left: a release is kept for as long as the store records it. The bucket must have versioning and Object Lock enabled. `markets-evict` evicts only days whose files are so retained. Unset, no retention, and nothing can be evicted | `3650` |
| `archive.retention_mode` | string | `"governance"` | the Object Lock mode of that retention: `governance` (a user with the bypass permission can still delete) or `compliance` (nobody can until it ends); an object already under compliance stays so | `"compliance"` |
| `evict.url` | string | unset | the database login that evicts (the `markets_evict` role), as `database.url` and in the same database; unset, `database.url` | `"postgresql://markets_evict@db.example.com:5432/markets?sslmode=require"` |
| `evict.password_env` | string | unset | the environment variable that holds that login's password; unset, libpq looks in `PGPASSWORD` and `~/.pgpass` (or `database.password_env` when `evict.url` is unset) | `"MARKETS_EVICT_PASSWORD"` |
| `evict.keep_days` | integer, 1 to 36500 | required | whole UTC days of event rows `markets-evict` keeps in the store, today included; an older day is evicted once verified releases hold every row of it | `60` |
| `evict.overlap_days` | integer, 1 to 36500 | `7` | days for which every release holding rows of a day must have been verified before `markets-evict` drops the day, so that the store still holds its rows while a fault of the release can come to light | `14` |
| `evict.lock_timeout_seconds` | integer, 1 to 600 | `5` | how long `markets-evict` waits for readers and writers of the store to let it drop or restore a day; while it waits, new ones wait behind it | `10` |
| `retention.days` | integer, 1 to 36500 | unset | drop rows, their day summaries and per-minute aggregates older than this many whole UTC days, applied by `markets-migrate`; unset, keep everything | `90` |
| `api.host` | string | `"127.0.0.1"` | the IP address the API listens on; `0.0.0.0` or `::` for every interface | `"0.0.0.0"` |
| `api.port` | integer, 1 to 65535 | `8000` | the port the API listens on | `8080` |
| `api.web_dir` | string | unset | the built explorer (`npm run build` in `web/`); unset, `web/dist` in the checkout | `"/srv/markets/web"` |
| `api.theme_css` | string | unset | a CSS file served as `/theme.css` after the built-in theme, to restyle the explorer without rebuilding | `"theme.css"` |
| `api.store` | string | `"collector"` | what the API reads: `collector`, the tables `markets-collect` fills, or `engine`, the store `markets-engine` fills (its serving, event and ledger tables), with every answer naming the revision it is as of | `"engine"` |
| `api.collector_before` | string | unset | with `api.store = "engine"`, a UTC day (`YYYY-MM-DD`): days before it are read from the tables `markets-collect` filled, read-only, and this day and later from the engine's store; unset, every day from the engine's store | `"2026-01-05"` |
| `api.url` | string | unset | the database login the API reads with, as `database.url` and in the same database; with `api.store = "engine"` a login granted the `markets_read` role and nothing else; unset, `database.url` | `"postgresql://markets_reader@db.example.com:5432/markets?sslmode=require"` |
| `api.password_env` | string | unset | the environment variable that holds that login's password; unset, libpq looks in `PGPASSWORD` and `~/.pgpass` (or `database.password_env` when `api.url` is unset) | `"MARKETS_API_PASSWORD"` |
| `names.openfigi_key_env` | string | unset | the environment variable that holds an [OpenFIGI API key](https://www.openfigi.com/api), for larger and faster lookups; unset, no key | `"OPENFIGI_API_KEY"` |
| `names.openfigi_url` | string | `"https://api.openfigi.com/v3/mapping"` | OpenFIGI's mapping API, which `markets-collect` and `markets-engine` ask for instrument names; change it only for a proxy or a test service. With `names.openfigi_key_env`, an `https://` URL (plain `http://` only to this host) | `"https://openfigi.example.com/v3/mapping"` |
| `engine.host` | string | `"127.0.0.1"` | the IP address `markets-engine` serves its health (`/livez`, `/readyz`) and Prometheus metrics (`/metrics`) on; `0.0.0.0` or `::` for every interface | `"0.0.0.0"` |
| `engine.port` | integer, 1 to 65535 | `8100` | the port of `markets-engine`'s health and metrics endpoints | `9100` |

**The explorer's look** is the CSS variables in [`web/src/theme/default.css`](web/src/theme/default.css):
fonts, colours (light and dark), corners and spacing. Replace that file before building, or set
`api.theme_css` to a file that overrides some of the variables, like
[`examples/theme.css`](examples/theme.css).

## Deployment

`compose.yaml` at the root of this repository runs the whole stack from one image:

| Service | What it does | Optional |
|---|---|---|
| `db` | PostgreSQL 17 with TimescaleDB, data in the volume `db` | yes: a database of your own (below) |
| `migrate` | brings the schema forward, then exits; `collector` and `api` start only once it has succeeded | no |
| `collector` | discovers, downloads, keeps and loads feed files; originals in the volume `originals` | no |
| `api` | the HTTP API and the explorer, on `127.0.0.1:7100` of the host | no |
| `engine-migrate`, `engine` | the Rust engine (`markets-engine`, below) and the one-shot that brings its schemas forward; only with `--profile engine` | yes; off until it replaces `collector` |
| `s3`, `s3-bucket` | an S3-compatible store ([Versity S3 Gateway](https://github.com/versity/versitygw), objects as plain files in the volume `s3`) and a one-shot that creates its bucket; only with `--profile s3` | yes; for originals and the archive (`markets-archive`) |

`markets.toml` beside `compose.yaml` is mounted read-only into every program
(`/srv/markets/markets.toml`); start from [`examples/compose.toml`](examples/compose.toml), which
names the `db` service and listens on every interface inside the container. Keep `api.port` and
`originals.dir` at their defaults: `compose.yaml` publishes port 8000 and mounts the volume at
`originals/` beside the file. Secrets come from the environment, in the shell or a `.env` file
beside `compose.yaml`:

| Variable | Meaning | Default |
|---|---|---|
| `MARKETS_DATABASE_PASSWORD` | the database password, given to the programs as `PGPASSWORD`; for `db`, set it before the first start, which fixes it. Compose refuses to start without it: `db` is not published on the host, but the host's users can still reach it on its bridge address | required |
| `MARKETS_PORT` | the explorer's port on the host | `7100` |
| `MARKETS_IMAGE` | the image to run | `markets-core:local`, built from the `Dockerfile` |
| `OPENFIGI_API_KEY` | passed to `collector`, `api` and `engine`, for `names.openfigi_key_env = "OPENFIGI_API_KEY"` | empty |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY` | the store's root identity; required with `--profile s3` | none |
| `S3_BUCKET`, `S3_PORT` | the bucket created on start, and the store's port on the host | `markets`, `7070` |

**A released image** instead of building one: every release tag is published as
`ghcr.io/white07s/markets-core:<tag>`, and the release notes give its digest.

```sh
echo "MARKETS_IMAGE=ghcr.io/white07s/markets-core:v0.2.0" >> .env
docker compose pull && docker compose up --detach --no-build
```

**A database of your own** (with the TimescaleDB extension available): name it in `markets.toml`
(`database.url`), put its password in `MARKETS_DATABASE_PASSWORD`, and leave the `db` service
out with [`examples/compose.external-db.yaml`](examples/compose.external-db.yaml):

```sh
echo "COMPOSE_FILE=compose.yaml:examples/compose.external-db.yaml" >> .env
docker compose up --detach
```

A database on the Docker host itself is `host.docker.internal`, with
`extra_hosts: ["host.docker.internal:host-gateway"]` added to `migrate`, `collector` and `api`
(and `engine-migrate` and `engine` with the profile `engine`) in an override of your own.

**The S3 store** runs with `docker compose --profile s3 up --detach` (or `COMPOSE_PROFILES=s3`
in `.env`) and `S3_ACCESS_KEY_ID` and `S3_SECRET_ACCESS_KEY` set; `s3-bucket` creates
`S3_BUCKET` and leaves an existing one alone. A bucket elsewhere needs nothing from this file:
leave the profile off. Either way, the programs upload originals there once `markets.toml` has
an `[s3]` section (for the profile's store, `endpoint = "http://s3:7070"` and the bucket
`S3_BUCKET` names); Compose passes `S3_ACCESS_KEY_ID` and `S3_SECRET_ACCESS_KEY` to them.

**The Rust engine** runs with `docker compose --profile engine up --detach` (or
`COMPOSE_PROFILES=engine` in `.env`). `markets-engine` collects the configured feeds into its own
schemas (`ingestion`, `market`, `serving_v2`), commits each file once and projects it into the
serving tables, uploads each original to the `[s3]` bucket when there is one, beside the Python collector and sharing its landing area; the explorer reads
them with `api.store = "engine"`. It also names every ISIN it takes in through OpenFIGI (`names.openfigi_url`,
with the key `names.openfigi_key_env` names, paced to OpenFIGI's limits: 10 ISINs a request and
25 requests a minute without a key, 100 and 25 in 6 seconds with one), and records each name in
the reference data (`ref`, [docs/REFERENCE_DATA.md](docs/REFERENCE_DATA.md#9-what-the-prototypes-naming-becomes)),
where readers take it from `ref.isin_names_as_of(day, known_at)`: the explorer shows those names
for the engine's store, and the collector's where the engine has none. `engine-migrate` brings its
schemas forward first (`markets-engine migrate`, which applies the reference-data schema too and
so needs PostgreSQL 17 and the right to create the role `ref_writer`), and the engine refuses to
start on a schema that is not its own. Its health (`/livez`, `/readyz`)
and Prometheus metrics (`/metrics`) are on `engine.port` (default 8100) inside the Compose
network, published nowhere, and its health check (`markets-engine ready`) follows that option; logs are JSON lines. On `docker compose stop` it finishes its
round and its batch (up to two minutes); a harder stop loses nothing. Its use of `database.url`
and the details are in [`rust/crates/market-service`](rust/crates/market-service/README.md).
What it does when the database, the archive or the landing area fails, and the drills that check
it in CI, are in [docs/DRILLS.md](docs/DRILLS.md).

**Upgrading** is pulling a newer tag (or `git pull` and a rebuild) and `docker compose up
--detach`: `migrate` brings the schema forward first, and refuses a database whose schema is
newer than itself. Data lives in the volumes, never in the image.

**The explorer's look:** put a stylesheet beside `markets.toml`, set
`api.theme_css = "theme.css"`, and mount it at `/srv/markets/theme.css` (read-only) in
`migrate`, `collector` and `api` in an override of your own: every program checks the whole
configuration when it starts.

The image runs as an unprivileged user (uid 10001) and holds the programs, the schema
(`sql/`) and the built explorer; its command is `markets-api`, `markets-collect`,
`markets-migrate`, `markets-rebuild`, `markets-sizes` or `markets-engine`. Without Docker, the same programs run under systemd
against an existing PostgreSQL ([Without Docker](#without-docker)).

## Extending

The extension points planned in the design:

- **Feed adapters** (`market-ingest`): discover files, fetch bytes, map a header to typed events.
- **Identifier resolvers** ([port and contract suite](rust/crates/market-core/README.md#resolution)):
  resolve feed rows with recorded evidence. The [PostgreSQL adapter](rust/crates/market-store/README.md#resolve-a-feed-row)
  links a unique match or queues the row for review.
- **Naming sources** (`market_core::resolution::NamingSource`): ISINs to names, as evidence that
  never joins records. [OpenFIGI's](rust/crates/market-ingest/README.md#instrument-names) is the
  one `markets-engine` uses; [`market_store::names`](rust/crates/market-store/README.md#name-instruments)
  records any source's answers.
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
