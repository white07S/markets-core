# Changelog

All notable changes to this project are listed here, one section per release, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Until 1.0 there is
no stable API: a minor version may change any public item, and the entry says how.

## [Unreleased]

## [0.8.0] - 2027-01-02

- Fourth quarters have earnings per share. `markets-fundamentals load` reads them from the earnings
  release where no report states them, and estimates them from the year where no release can be
  read and the arithmetic agrees; `fundamentals.period_value.derivation` says which (`released`,
  `estimated`), and the statements endpoint lists them under those names beside `subtracted`. A
  filed figure that cannot be right (in the wrong unit, or another quarter's) gives way to the
  release's. Run `markets-fundamentals migrate` first. The next `load` fetches the releases, once,
  from www.sec.gov: allow two hours for a whole market.
- A single annual average restated by a few per cent no longer puts a company's annual reports on
  another share basis than its quarterly ones (`share_factor`, of about 90 in 5,400 companies).

## [0.7.0] - 2027-01-02

- Share counts and per-share figures can be compared across share splits. `markets-fundamentals`
  finds every split, reverse split and stock dividend from what later filings restate, and keeps
  with each such figure the `share_factor` that puts it on the newest filing's share basis;
  `/api/fundamentals/companies/{symbol}/statements` serves the adjusted figures as
  `split_adjusted`, beside those as filed. Run `markets-fundamentals migrate` (a new column,
  `fundamentals.period_value.share_factor`) before the new API, then `load --offline` to fill it.
- The projector's check whether a series has other trade minutes on a day, for the day's venue and
  currency breakdowns, names that day: it searched every day of `serving_v2.trade_minute` for each
  series of a batch, about 7 s a file with 66 days kept.

## [0.6.2] - 2027-01-02

- The projector's work for a batch no longer grows with the days kept. It read the trade reports
  projected before, and each series' latest trade, by a join that reached every day of
  `market.trade_reports`; with ten days kept, one file of 40,000 reports ran into the statement
  timeout on every retry, and the projector stopped there. It now reads the lifecycle rows first,
  then their reports one UTC day at a time, naming that day's times, series and file versions.

## [0.6.1] - 2027-01-01

- `markets-fundamentals load --refresh-days` also takes the companies so far only loaded with
  `--offline`; they were never refreshed.
- `/api/fundamentals` names the loader rightly (`markets-fundamentals migrate`) where its schema is
  missing.

## [0.6.0] - 2027-01-01

- New program `markets-fundamentals` and crate `market-fundamentals`: a universe of listed
  companies (Nasdaq's screener, matched to SEC registrants) recorded in the reference data, every
  fact those companies filed with the SEC in XBRL, and normalised quarterly and annual figures for
  30 metrics in US GAAP and IFRS, as first filed and as last restated, each with the filing behind
  it and when it was known. `migrate` creates the schema `fundamentals`; the engine's store is
  unchanged.
- `markets-api` serves company fundamentals, read-only, under `/api/fundamentals`: universes,
  companies, quarterly and annual statements with ratios, facts as filed, filings and metrics.

## [0.5.1] - 2026-12-21

- The projector no longer stops once a past day's minute chunk is in the columnstore. It
  deletes the minute rows it replaces (`serving_v2.quote_minute`, `serving_v2.trade_minute`)
  once per UTC day the batch changes, naming that day's series and range of minutes, so a batch
  of the current day reaches no compressed chunk, where before it decompressed every compressed
  day and, past TimescaleDB's `timescaledb.max_tuples_decompressed_per_dml_transaction`
  (100 000 rows by default), failed with "tuple decompression limit exceeded" on every retry. A
  batch that does change a past day (a late row, a correction, a review) decompresses only the
  segments of the series it changes on that day, within the range of minutes it changes there,
  and the projector lifts that limit for its own transaction.

## [0.5.0] - 2026-12-19

- `markets-engine` names instruments, so a deployment no longer needs `markets-collect` for
  names. Every ISIN it takes in is queued (`ingestion.name_queue`) and asked of OpenFIGI's
  mapping API, many per request at OpenFIGI's pace, with the key `names.openfigi_key_env`
  names. Each answer is kept as a source record in the reference data, and each name is
  recorded by the rule `openfigi-isin-name` with its decision, on the instrument holding the
  ISIN or on a new one (docs/REFERENCE_DATA.md, section 9). Where OpenFIGI's listings give
  different names, the rule (version 2) chooses as the collector does: the ISIN's home market,
  then London, then the first listing. Readers take names from the new function
  `ref.isin_names_as_of(day, known_at)`; `markets-api` on the engine's store (`api.store =
  "engine"`) shows them, and the collector's `instruments` names where the engine has none.
- `markets-engine migrate` (`market_store::migrate`) applies the reference-data schema
  (`sql/reference_data.sql`) on every run, before the store's migrations, and records its
  SHA-256; the engine refuses to start on another (`MigrationError::ReferenceSchema`). It needs
  PostgreSQL 17 or later, `btree_gist`, and the right to create the role `ref_writer`.
- Store migration 14: `ingestion.name_queue`, filled with the ISINs taken in before it (it reads
  the events of series keyed by a venue's book once); `markets_ingest` becomes a member of
  `ref_writer`; `markets_read` may read instruments, identifiers and names.
- New option `names.openfigi_url` (default OpenFIGI's own), for `markets-collect` and
  `markets-engine`. With `names.openfigi_key_env` set, it must be an `https://` URL (plain
  `http://` only to this host), so the key never travels in clear text; `markets-engine` never
  follows a redirect of its OpenFIGI requests, which would take the key to another host. `markets-engine` now reads `[names]`: with `names.openfigi_key_env` set, the
  variable it names must be set for the engine too, as for the collector.
- Breaking (Rust): `market_core::resolution::NameRecord` has `answer: NameAnswer` (named with a
  class, unknown, or several names) in place of `name`; `NamingSource` has `lookup_many`;
  `market_ingest::OpenFigi` is built with `OpenFigi::new(url, post)` and chooses among different
  names (`NameAnswer::Named::passed_over`) rather than failing; `market_collector::Http::post_json`
  follows no redirect.
- `markets-api` can read the store `markets-engine` fills (`api.store = "engine"`), so a
  deployment can stop `markets-collect`: every endpoint answers from `serving_v2`, `market` and
  `ingestion` in one snapshot, naming its revision (`revision` in the body, the
  `Markets-Revision` header). Instruments are series (`series=` on `/candles` and `/rows`).
  `api.collector_before` reads earlier days from the collector's tables; `api.url` and
  `api.password_env` give the API a login of its own (`markets_read` for the engine's store).
  `markets-migrate` grants `markets_read` what the API reads of the collector's tables. The
  explorer asks for a series where an answer gives one.
- `markets-engine` uploads every file version's original to the `[s3]` bucket and verifies it
  there, as `markets-collect` does for its own: same keys (`originals/<feed>/<day>/<file>`),
  same conditional PUT and same verification rule (the store's SHA-256, or else the MD5 ETag
  with `x-amz-meta-sha256`). Without `[s3]` it uploads nothing and logs a warning at start.
  New crate `market-originals`. The landing area's copy is never removed.
- Store migration 13: `ingestion.original_uploads`, one row per file version, written by the
  ledger in the commit that claims it, with the landing day, the claim of the first PUT, and
  the verified upload with its object key; a recorded step never changes. Versions committed
  before it are pending, and the engine finds their day in the landing area.
- New metrics `markets_originals_pending` and `markets_originals_oldest_pending_seconds` per
  feed.
- Breaking (Rust): `market_store::ledger::File` has the field `landed_on`,
  `market_ingest::Version` the field `date`, and `market_engine::metrics::FeedMetrics` the
  fields `pending_originals` and `oldest_pending_original`.
- market-ingest keeps a trade report priced in percent of nominal (`PERC`) without a price
  currency on the instrument-keyed feeds (Turquoise Europe post-trade, the TRADEcho reports),
  as the Python parser does, instead of refusing it (`series key: currency blank`). Its price
  unit is not reported, its series is keyed without a currency, and no currency is inferred
  from the notional. Any other notation still needs the currency.
- Store migration 12: `ref.event_series.currency` may be NULL on an instrument key, for such a
  series.
- Breaking (Rust): `market_core::KeyFields` has the field `notation`;
  `SeriesKey::InstrumentMicCurrency::currency` is an `Option<Currency>`.
- Store migration 11. The projector keeps how many reviews it has applied beside Q
  (`ingestion.heads.applied`): a review changes the serving tables without moving Q, so (Q,
  applied) names their state, and a reader keys what it keeps on that pair.
  `market_store::recent::Heads::serving` reads it, and `market-query` takes trade bars from the
  serving tables only when that revision holds the answer.
- The projector no longer stops at a quote whose spread, mid or spread over a minute needs more
  than 28 digits: it leaves the quote out of the quote bars, records it in
  `market.quote_rejections` and goes on.
  `market-query` computes quote bars by the same rule (`market_engine::bars::measurable`).
- New command `markets-engine backfill-digests`: records, in `market.line_digests`, the line
  digest of every trade report committed before store migration 4, from its raw line, so such
  reports are still matched with their cancellations once raw lines are dropped. Run it before
  then; it can run again and beside the engine.
- Reviews: a review whose replacement was refused withdraws the previous version and the file
  counts nothing until a later review replaces the refused version; a review of a version that
  does not count is refused when recorded. Both are now documented and tested.
- Breaking (Rust): `market_store::projector::Step` carries a `market_engine::knowledge::Revision`
  and has the variant `Reviewed`; `market_store::recent::Heads` has the field `applied`;
  `Snapshot::reviews_pending` is replaced by `Snapshot::reviews_counting`;
  `market_engine::bars::QuoteStatus::of` returns the status, no longer a `Result`.

## [0.4.0] - 2026-12-19

- `markets-engine`: every wait on the database has a deadline. A connection attempt as a whole
  (TCP, TLS and the login) ends after `connect_timeout` (default 10 s), also against a server
  that accepts and never answers; with several hosts, each is tried in turn with the whole
  deadline; `tcp_user_timeout` (30 s) and `keepalives_idle` (30 s)
  default for the engine's connections; the server cancels a statement of the engine's
  sessions after 60 s (`statement_timeout`; not for `markets-engine migrate`). Options of
  `database.url` win over each default.
- `markets-engine`: a login the server refuses at start (a wrong password or an unknown role,
  no such database, no right to connect) stops it with exit status 1 and the server's message,
  instead of being retried as an unreachable server is.
- `markets-engine` records when it first sees each file listed, in the landing area
  (`<originals>/.listed/<feed>/<date>/<name>`), so a file downloaded, or kept and committed,
  only after a restart keeps the time of its first listing as its observed availability,
  instead of the restarted run's listing or an estimate. While a record cannot be read, its
  file waits for a later round; a damaged record (not a whole time ended by its newline) is
  reported, left in place and not trusted.
- New option `database.ca_file`: a PEM file of the certificate authorities the database
  server's certificate must chain to, for a server whose certificate a private CA signed.
  `markets-engine` trusts it instead of the Mozilla roots, and then requires TLS
  (`sslmode=prefer` becomes `require`); the Python programs give it to
  libpq as `sslrootcert` with `sslmode=verify-full`. A CI job runs the engine over TLS against
  such a server.
- The Python programs name an unknown feed in `collector.feeds` by its position (`item 2 is
  not a known feed`), as the engine does, instead of quoting it.
- Breaking (Rust): `market_service::Database::new` takes the trusted certificates and the
  statement deadline, `Database::connect` returns a `market_service::ConnectError`, and
  `market_service::Settings` has the field `database_ca`. `market_collector::local_path` is new. `market_ingest::LandingError` has the variant
  `Damaged`.
- `markets-evict --restore YYYY-MM-DD`: puts an evicted day's event rows back into the store
  from the release files that hold them (each read in the version the archive retained and
  checked against its record), so that a correction to an evicted day, on which the projector
  stops (`ProjectError::Evicted`), can be projected. The rows then in the store are compared
  with the files, series by series, before the restore commits; `--dry-run` rolls it back. A
  restored day is evicted again once a release holds every row of it.
- `markets-evict` keeps a day while a release holding rows of it was verified less than the new
  option `evict.overlap_days` ago (default 7, at least 1), while the release B names has no
  catalog backup recorded, while an open reconciliation defect touches it (a file version held
  for review, an unresolved identifier, coverage expected or a gap), or while the projector has
  not caught up since the day was restored. It checks the recorded catalog backup out in S3
  before any day, and stops (exit status 1) on one that does not.
- `markets-archive` records the catalog backup of each release in the store, and keeps release
  files for good: it extends a recorded version's Object Lock retention to
  `archive.retain_days` once less than half of it is left. With retained files recorded, a run
  without `archive.retain_days` fails rather than let their retention lapse.
- `market-archive` reads each release file in the version recorded as retained, so a newer
  version or a delete marker under its key no longer changes or fails a read. Breaking (Rust):
  `Objects::get` takes the version (`Option<&str>`), and `market_store::release::ReleaseFile`
  has the field `version`.
- Store migration 10: `ingestion.releases.recorded_ns` (set by the store only; existing
  releases count from the migration), `ingestion.catalog_backups`, `ingestion.restoring`,
  `market.eviction_hold(day, overlap_days)` and `market.restore_day(day)`; evictions can be
  marked restored (`restored_ns`, `restored_at_batch`) and only those in force count for
  readers and the projector. Breaking: `market.evict_day` takes the overlap period as a third
  argument (`market.evict_day(day, through, overlap_days)`), and `markets_publish` can no longer
  set a release's `recorded_ns`.
- Failure drill `eviction_restored`: a report for an evicted day, then a restore.

## [0.3.1] - 2026-12-19

- Both collectors leave the feeds' daily archives (`<MIC>-<pre|post>-<YYYY-MM-DD>.csv.gz`) out of the files to
  take in, instead of listing them each round and refusing them; they count them as
  `archives_listed` (the engine's round log, and a debug line in `markets-collect`).
  Breaking (Rust): `FeedAdapter::discover` returns a `market_ingest::Discovery` (the listings
  and an `archives` count), and `Report` has the field `archives_listed`.
- `markets-evict` (new program): drops the event rows of UTC days older than the new option
  `evict.keep_days` from the store, one day at a time, once verified releases hold every row of
  them. Before each day it verifies the release files again against the store; the drop holds
  the release head's row exclusively and checks B and the store's rows again. `--dry-run` lists
  what would go and why it is safe; `--day` takes one day. A release that fails verification
  stops the run with exit status 1. A day goes only when every file of it has a version that
  `markets-archive` put under S3 Object Lock retention and recorded, and eviction verifies that
  version; the drop runs READ COMMITTED and plans the day again under its lock; the dry run
  takes the same steps and rolls the drop back; the run refuses a superuser or owner login. New
  options: `evict.url`, `evict.password_env`, `evict.keep_days` (required in `[evict]`),
  `evict.lock_timeout_seconds` (default 5). Run `markets-archive` once before the first
  eviction, so every release up to B is recorded and retained.
- `markets-archive`: with the new option `archive.retain_days` (and `archive.retention_mode`,
  default `governance`), each run puts the verified version of every recorded release file
  under S3 Object Lock retention (the bucket needs versioning and Object Lock) and records it.
- Store migration 9: `ingestion.release_files` records each file's retained version, mode and
  end (written by `markets_publish` only); `ingestion.evictions` records each evicted day and B
  at the drop; `market.evict_day(day, through)` checks and drops a day, as the eviction role,
  only when every file of it has such a version. The projector runs READ COMMITTED.
  Breaking: `markets_evict` may no longer call `market.drop_chunks`.
- Breaking (Rust): `market_store::recent::Snapshot` locks `ingestion.heads` before its snapshot
  and refuses to read batches up to the last one evicted (`ReadError::Evicted`), so
  `market_query::Store::new` fails instead of answering without evicted rows; with an archive
  the answers are unchanged. The projector refuses a batch that would recompute an evicted day
  (`ProjectError::Evicted`) instead of recomputing it from incomplete rows.
- `markets-archive` verifies a release whose day was evicted (catalog restore) against the file
  the store recorded for that day.
- Failure drill `eviction_interrupted`: `markets-evict` killed mid-eviction.
- Failure drills ([docs/DRILLS.md](docs/DRILLS.md)), one CI job each: the archive unavailable,
  the database unavailable, a restart mid-batch, a corrupted landing file.
- `markets-engine`: while the database is unavailable, kept files wait in the landing area up
  to the new option `collector.waiting_mib` (default 4096); at the limit no new file is
  downloaded until commits make room. Both collectors record the digest of each first
  version they keep (`<originals>/.sha256/<feed>/<date>/<name>`), so a kept file damaged before
  its commit is caught. A kept file whose bytes do not match its digest is refused, left in
  place and reported once (stage `Corrupt`) instead of being retried every round or committed,
  and no longer keeps the engine from becoming ready. `/metrics` answers `503 recovering` until
  the start is complete, in every phase (a stop asked for during recovery included), so
  freshness is reported only once the committed state is recovered.
- Breaking (Rust): `market_ingest::Limits` has the field `waiting_bytes`, and
  `market_ingest::Stage` the variant `Corrupt`.
- `market-query` routes by the release head B. `Store::with_archive(client, archive)` reads
  the trade reports and quotes of batches up to B from the release B names, and the later
  batches, the file versions and the reviews from the recent store. The answer is the one the
  recent store alone gives, for every B, revision and cutoff, including correction chains whose
  reports lie on both sides of B. A release that does not end at B fails the request; another
  release is never read in its place. `Answer::released` names the release read. New:
  `Archive` (one verified release by its last batch), `Rows`, `Batches`, `Routed`,
  `RouteError`, `NoArchive`; an archive lent as `&mut A` serves many requests.
- `market-archive` (new crate): `Lake` reads the releases `markets-archive` publishes, as a
  `market_query::Archive`. It reads the manifest the store records, never the DuckLake catalog,
  and locates trade reports and their chains through `market.trade_lifecycle`, so a query still
  answers once released rows are evicted from the store. It fetches only the files that hold the
  reports, checks every object against its recorded length and SHA-256, and rebuilds rows by the
  store's rules. `S3` fetches objects with signed GET requests (path style); `Objects` is the
  port. New dependencies: `parquet`, `rusty-s3`.
- Store migration 7: `ingestion.releases` and `ingestion.release_files` record each release and
  its files for readers. Releases follow one another from batch 1, and B
  (`ingestion.heads.verified`) moves only to a recorded release. `market_store::release` reads
  them, locates trade reports, and rebuilds archived rows into events.
- `markets-archive` records each release in the store in the transaction that moves B, with the
  distribution times of each late-events file's quotes taken from the store. The next run
  records the releases published before migration 7, each only after verifying it, objects and
  rows, against the store as of its own catalog snapshot.
- Breaking (Rust): `market_query::RecentStore` is now `Store` (`Store::new(client)` as before),
  and its errors are `StoreError<A>`, which says whether the archive or the recent store failed.
  `Source` is split into `Rows` and `Source: Rows`; each read takes a range of batches
  (`Batches`) instead of a last batch; and trade reports are found in two reads, `reports` (by
  series and time) and `chains` (every report of given chains), so that a chain is completed
  across sources. `market_store::recent::Snapshot::reports` and `quotes` take a range of
  batches `(after, upto)`; `reports` no longer adds the reports of their chains, and the new
  `chain_reports` returns them. `Heads` gains `released` (B).
- `market-py`, the Python bindings for research, built with PyO3 and maturin into one `abi3`
  wheel (CPython 3.11 and later; CI keeps it as the artifact `market-py-wheel`): `events`,
  `bars`, `latest`, `snapshot` and `replay` over a `Store` session, answered by `market-query`
  from the recent store and returned as pyarrow tables (`replay`: a `RecordBatchReader` read a
  chunk of time at a time, pinned to one revision). The knowledge cutoff is a required argument,
  or `"latest"` said explicitly; exact numbers are `decimal128(38, 18)`, refused rather than
  rounded when they do not fit; each table's metadata names the revision to pin to ask again.
- `market-query`: `latest_trades` and `latest_quotes` (and `compute::latest_*`), the effective
  report of each series published last and the last quote of each series among a request's.
- `market_core::Lifecycle::code` and `PriceUnit::code` give the codes the store keeps, which
  `market-store` now takes from them.
- Breaking (store): B can no longer be set by hand to a batch no recorded release ends at.
  `market_query::Archive::Release` is a generic associated type (a release may borrow its
  archive).

## [0.3.0] - 2026-12-19

- `markets-archive`: publishes closed days of the event store as Parquet with a DuckLake catalog
  in PostgreSQL to the `[s3]` bucket under `archive/`, verifies each release by rows and a digest
  per table, UTC day and series (and every object as originals are verified), then advances the
  release head B. A release that fails verification blocks newer ones; the catalog is backed up
  after each release (`--restore-catalog`). One heavy job at a time, with DuckDB's threads and
  memory and the process's memory bounded. New section `[archive]` in `markets.toml`; new
  dependency `duckdb`.
- `markets-engine` (crate `market-service`), the Rust engine as one program: it discovers,
  downloads and keeps a feed's files, commits them through the batch ledger (head I) and projects
  them into `serving_v2` (head Q), with `/livez`, `/readyz` and the Prometheus `/metrics` on
  `engine.host` and `engine.port` (new options, default `127.0.0.1:8100`), logs as JSON lines on
  standard error, and a graceful stop on SIGTERM. It reads `markets.toml` (`[database]`,
  `[collector]`, `[originals]`, `[engine]`), waits for the database at start and refuses a store
  schema that is not its own; `markets-engine migrate` brings that schema forward. The image
  holds it, and `compose.yaml` runs it as the services `engine-migrate` and `engine` under the
  profile `engine`, off by default, beside the Python collector and sharing its landing area.
- Breaking (Rust): `market_ingest::Ledger::commit` takes a `Version` (id, key, received time, the
  listing time the scheduler saw, and the bytes parsed) instead of the id alone; `markets-engine`
  stores each file version's availability as observed at that listing, or estimated by
  `dmd-minute-plus-delay` v1 for a file taken from the landing area at start
  (`market_ingest::dmd_availability`). `market_collector::collect` is replaced by `Collector`,
  whose `scheduler` a caller can sample while `run` drives it. New: `market_ingest::lines`,
  `FileDate::utc`, `DMD_DELAY`, and `market_store::verify`, which checks the schema without
  changing it.
- The Compose smoke test's stand-in feed uses made-up ISINs with valid check digits.
- Store migration 5 lets the group roles (`markets_ingest`, `markets_read`, `markets_publish`,
  `markets_evict`) read `ingestion.schema_version`, so a program logged in with one of them can
  check the schema at start.
- `markets-engine` refuses at start a TLS setting the PostgreSQL client would refuse only when
  connecting, and stops at once on a connection it refuses as configured; it is ready only once
  every recovered file is committed and projected; a scrape blocked on a silent store holds up
  its stop for 2 s at most. The scheduler keeps the time a file was first listed when its
  download is retried.
- The Rust readers of `markets.toml` name the key in every refusal and never quote a value;
  messages change from serde's (`unknown field ...`, `invalid type ...`) to the Python programs'
  form (`collector.concurency: unknown option`, `collector.concurrency: must be an integer`).
- `market-query` answers one request model from the recent store: series, a half-open UTC
  range, a basis (effective trades by execution time, or reports as published), a knowledge
  cutoff and a version. A cutoff returns only rows whose file was available by it (estimated
  availability admitted or excluded on request), with corrections resolved over those rows; an
  answer names the revision it is as of (its last batch and the reviews recorded), and pinning
  it gives the same answer later. Under a cutoff each replacement chain counts its last version
  available by then.
  `RecentStore` gives trade bars (rolled up from minutes), quote minute bars, trade reports and
  quotes; trade bars come from the serving tables when they hold exactly the answer. A
  `Source` trait leaves room for the archive. The rules are in `market_engine::knowledge`, the
  reads in `market_store::recent`. Store migration 6 indexes `market.trade_lifecycle` by series
  and execution time, numbers reviews (`ingestion.replacements.sequence`, counted in
  `ingestion.heads.reviewed`), and keeps reviews to one chain per logical file from its first
  version: a review out of that order is refused, and the migration refuses existing reviews
  that break it.

- `markets-bench`: `generate` fills a database of its own with synthetic days (N days of M
  instruments, through the collector's path; it refuses a database holding other files), and
  `run` replays the explorer's calls against an API and reports p50 and p95 per call against
  targets of 10, 50, 100 and 250 ms, as a table and as JSON, optionally while taking in further
  days. CI runs it on a small synthetic database and fails on a gross regression.
  See docs/LATENCY.md.
- Breaking: `markets-sizes --json` names its measured fields `rows_measured` and `raw_share` (were
  `sample_rows` and `raw_share_estimate`) and drops `raw_share_sampling_error` and
  `raw_share_method`; each chunk says how it was measured in `measured`. The share now counts
  bytes as stored: a compressed day, including rows added after it was compressed, is read
  without decompressing it.
  Each day is read in its own statement, so the command holds one day's read lock at a time;
  `--day` and `--since` measure some days only, and `--timeout` (default 300 seconds) stops a
  statement that runs longer.
- `market_store::projector` applies committed batches in order to the serving tables and
  advances the projection head Q, never past the ingestion head: latest quote and trade, quote
  and trade minute bars (per currency, notation and venue, with the sums VWAP and roll-ups
  need), counts per feed minute and day, and venue and currency days. Trade corrections follow
  the rule `echo-tid-chain` v1 (`market_engine::lifecycle`): orphan cancellations and
  amendments are kept, excluded from totals, and resolved again when their original arrives.
  A cancellation must repeat its original's whole line: the parser keeps a digest of each
  trade line (`TradeFields::line_digest`, a new field) and the store keeps it with the report;
  for reports stored earlier it is rebuilt from the kept line and header. One version of a
  logical file counts at a time: a later version is held until a review in
  `ingestion.replacements` names it the replacement, which takes effect at once. Replaying from empty gives identical tables. Store migration 4 adds
  `market.trade_lifecycle`, `serving_v2.series_minute`, `line_digest` on trade reports and
  `effective_batch` on replacements.
- Reference data: the guards are one check with one queue and one lock order, instead of a check
  per row that locked as it went. Each row a transaction writes queues what it may have changed
  (`ref.pending_check`, out of `ref_writer`'s reach); the check locks everything the queued
  entries are validated under, in ascending order of lock id, then validates each entry once on
  the rows as they stand. Two writers checking at commit no longer deadlock on these locks
  (before, two transactions linking series to two listings in opposite orders could, and one was
  refused). The checks keep their names, so `SET CONSTRAINTS ref.g90_check_series_link
  IMMEDIATE` still runs that one early, and their error codes. Applying `sql/reference_data.sql`
  replaces the per-row checks of an existing schema. A transaction whose links rely on a row
  another transaction committed while its checks were locking may be refused with SQLSTATE 40001
  (retry it) rather than wait out of order. Writing costs more: about a fifth more for
  a bulk load checked at commit, about two thirds more when it is checked per statement.
- The Python collector resumes correction checks after a restart, distinguishes unknown
  predecessor digests from confirmed changes and refuses symbolic links in original paths.
- Chunks of quotes and trades go to the columnstore through a job of markets-core
  (`serving.compress_old_chunks`, every 12 hours, chunks that ended a day ago) instead of
  TimescaleDB's columnstore policy. The job takes the locks the retention job takes, one chunk per
  transaction, so the two no longer run at the same time: run side by side, `drop_chunks` and the
  policy deadlocked or failed. `markets-migrate` removes the policies and schedules the job.
- Breaking: `GET /api/feeds/{feed}/rows` pages by cursor, not by offset: `offset` is gone (and
  with it the 20,000 cap), and an answer carries `next`, `prev` and `last`, opaque tokens to pass
  back as `cursor` (no cursor is the first page; `null` where there is no such page). Rows are in
  order of (time, file, line), and a page is found from its cursor, so a page deep in a day costs
  what the first does and rows taken in while someone pages neither shift nor repeat the pages
  ahead. The explorer's rows pager pages by cursor (first, previous, next, last); a shared address
  holds the cursor with its feed and day, and opens at the day's first page once that day is
  gone. New indexes `quotes_rows` and `trades_rows` serve it; on upgrading they are built once,
  which reads the rows of every uncompressed chunk.
- `market_store::ledger` commits a parsed file version in one transaction: its events by binary
  COPY, its version and its batch, advancing the ingestion head. Committing is idempotent by the
  version's feed, name and SHA-256, so a retry after any failure is exactly-once and concurrent
  writers never commit a version twice. Rows older than their stream's sealed cutoff go to
  `market.late_events`. Store migration 3 lets `markets_ingest` reserve file version ids and
  refuses any update that moves the ingestion head back. `Event` moves to `market-core`;
  `market_ingest::Event` re-exports it.
- An object without `x-amz-meta-sha256` whose `Last-Modified` is more than an hour before the
  original's recorded first PUT is verified by size and `ETag` and recorded. Before, such an
  object stayed pending for good when the first PUT was retried, failed or never sent. A 412 to
  the first try of the first PUT no longer counts as proof of an older object, since another
  uploader's PUT may have overtaken it; only the object's age does.
- When a file that failed to load loads later, its `uploaded_at`, `remote_sha256` and `put_at`
  move with it to `files` or `file_versions`, so a verified upload is not sent again.
- A collector of an earlier release that is still running after `markets-migrate` has its loads
  refused with "file … was sent by a collector older than this database's schema" and a hint to
  restart it on the new release, instead of a not-null error on `files.days_recorded`.
- Upgrading from schema version 4 or earlier describes the rows held (`file_days`) one UTC day at a
  time, logging each day and how many are left, and no longer holds loads back while it does.
  The rebuild of the serving summaries logs how many days are left too.
- A retention change that fails schedules again the older version's policies it paused, instead of
  leaving them paused until the next `markets-migrate`. It, and a failed rebuild of a per-minute
  aggregate, schedules again only the jobs that were scheduled: a policy someone had unscheduled
  stays so.
- Upgrading from schema version 3 or earlier also rebuilds the days that have summaries but no
  longer any rows or files, so summaries an older version's retention left behind are emptied.
- `markets-sizes` reports `file_days`.
- docs/DESIGN.md records the decision to keep day summaries per kind of row (`quotes_day`,
  `trades_day`) rather than `feed_day`, `instrument_day`, `venue_day` and `currency_day`.

## [0.2.1] - 2026-12-19

- `GET /api/feeds/{feed}/day?day=YYYY-MM-DD` answers a whole day's summary, coverage and first
  page of instruments in one call and one database round trip; the explorer opens a day with it.
- Rust feed rows can be resolved through `IdentifierResolver`. The PostgreSQL implementation
  records the rule or held model proposal, evidence and alternatives, and queues unresolved
  rows. A separate OpenFIGI adapter supplies names.

- Uploads verify on S3-compatible stores that return no SHA-256 on HEAD: the PUT also sends
  `Content-MD5` and `x-amz-meta-sha256`. Without the store's SHA-256, an object is verified by
  its size, that metadata (names compared without case) and an `ETag` equal to the MD5 of the
  local bytes. A new column `put_at` records the first PUT of each original. Only an object
  already in the bucket before that PUT may lack the metadata; it is verified by size and `ETag`
  and recorded, not uploaded again. Run `markets-migrate` before restarting the collector. A local file whose SHA-256 no longer matches the database is not uploaded.
- `market-ingest` keeps original bytes in the landing area (the layout of the Python collector:
  temporary file, SHA-256, fsync, hard link, directory fsync) and gains a scheduler: four
  downloads and two parse workers by default, a queue bounded in files and bytes that makes
  downloads wait, and recovery of every kept, uncommitted file after a restart, committed once
  through a `Ledger` port. `Listing` now carries the catalogue's date. The new crate
  `market-collector` reads the collector's options from `markets.toml` and holds the HTTP client
  (time-outs, user agent, length check). New options: `collector.parse_workers`,
  `collector.queue_files`, `collector.queue_mib`.

## [0.2.0] - 2026-12-18

- Reference data (`sql/reference_data.sql`): foreign keys and the "one at a time" constraints are
  checked at commit, so a transaction's rows may come in any order; a check forced to run alone
  before its rows exist fails, and a row written later re-runs the checks it affects. A
  correction of a segment's operating MIC or of a feed convention must re-decide, in the same
  transaction, the tickers, trading-line ids and series links it moves (RD007, RD006, RD005);
  `notation_class` is append-only. A decision is dated when it is recorded (leave `decided_at`
  out), and its facts are written and closed in its transaction (RD011), unless that transaction
  declares a backfill (`ref.backfill`), which `ref.why` names. Writes need READ COMMITTED
  (SERIALIZABLE is now refused too, RD009). Loaders write as members of the new role
  `ref_writer`, which cannot switch the guards off; applying the file creates it (this needs
  `CREATEROLE` once) and refuses one that could, or that belongs to another role, leaving it no
  privileges. Outside a backfill, write a decision before its facts.
  Breaking for writers that dated decisions, wrote facts on earlier decisions or used
  SERIALIZABLE.

- The optional `[s3]` section enables verified uploads of originals and corrections.
  Run `markets-migrate` before restarting the collector. Use `originals-check YYYY-MM-DD`
  to compare local files, database records and bucket objects.

- `market-core` gains its domain types: internal ids (`InstrumentId`, `ListingId`, `SeriesId`,
  `FileVersionId`, `BatchId`, `EntityId`, `FeedId`) and validated codes (`Isin` with its check
  digit, `Upi`, `Mic`, `Currency`, MiFID flags, transaction and book ids); UTC nanosecond clocks
  for event, publication, distribution, receipt and availability, the last with its method
  (observed, or estimated by `dmd-minute-plus-delay` v1); an exact 28-digit `Decimal` that never
  rounds; prices with notation and unit, quantities and notionals as reported; series keys
  declared per feed (venue book, or identifier, MIC and currency), never built from a blank
  field; and `QuoteEvent` and `TradeEvent` with their source row, lifecycle (new, cancel, amend,
  supplement) and deterministic ordering key, refused when they contradict their series key or,
  for trades, their `CANC` and `AMND` flags. The series key no longer includes the price
  notation; `docs/DESIGN.md` section 3 describes the change.

- `markets-migrate` pauses a continuous aggregate's TimescaleDB jobs before swapping in its
  rebuild, so a refresh still running no longer fails the swap with "tuple concurrently
  deleted". Only that aggregate's jobs, in this database, are touched, and they are scheduled
  again if the rebuild fails.

- `/api/feeds` gives each day an `aggregated` count: its files the per-minute aggregates cover
  yet (column `files.aggregated_at`, set by the collector once its refresh covers the file).
  The collector refreshes every file not yet covered at the start of each round, so a refresh
  that failed is retried; files taken in before this release are covered on the first round.
  Run `markets-migrate` before restarting.

- The explorer asks again for a day's summary, instruments, rows and candles when `/api/feeds`
  reports another file count, aggregated count or session for it, so a backfilled day no longer
  shows its first totals, also when it was read between taking the file in and the refresh.
  While the new answer loads, the previous one stays visible; the coverage in the day's header
  is marked "refreshing" instead of "checking coverage" each minute on the current day.

- The activity chart labels each minute of a short window once.

- Serving summaries: each file adds its rows to `serving.feed_minute`, `serving.quotes_day` and
  `serving.trades_day` in the transaction that takes it in. A whole day's summary, instrument
  ranking and coverage read them instead of the per-minute aggregates. `markets-rebuild DAY...`
  recomputes days from the rows. Schema version 4: run `markets-migrate`, which builds the
  summaries of every day held, before restarting the collector and the API.

- `/api/feeds` lists the UTC days on which each feed still holds rows, by the rows' partition
  time (the day a window reads), with the files, rows and first and last minute held that day.
  A day dropped by `retention.days` is no longer offered, and a file loaded later for an
  expired day brings back only its own rows. Days with only header-only files are not listed.
  New table `file_days` and column `files.days_recorded` (schema version 5): `markets-migrate`
  describes the rows already held once, which reads every row and can take minutes on a large
  database. From then on a collector of an earlier release cannot take a file in (its load fails
  and nothing is kept); stop it before migrating, or restart it on this release right after.

- Breaking: `GET /api/feeds/{feed}/rows` returns `{"total", "parts": [{"columns", "rows"}]}`
  instead of `{"total", "columns", "rows"}`. Each line is shown under the header of the file it
  came from; a part is a run of lines whose files share a header, so a column the feed added,
  removed or moved no longer mislabels older lines. The explorer starts a new header row where
  the header changes.

- `market-ingest` parses the three DMD layouts (pre-trade, UK post-trade, EU post-trade) into
  `QuoteEvent`s and `TradeEvent`s, finding columns by each file's header, with every refused row
  kept with its line and reason. `FeedAdapter` (discover, fetch, parse) is the interface a feed
  implements; `Dmd` implements it over an `HttpGet` port. The parser keeps the Python parser's
  rows and line numbers and is stricter where values are malformed; the crate's README lists the
  differences. In `market-core`, `TradePrice::Missing` now holds a `MissingPrice`: the reason
  if the row states one, and the notation and unit the row gives, so a report without a price
  keeps its currency (which must agree with an instrument-keyed series).

## [0.1.0] - 2026-12-18

- Docker Compose: `cp examples/compose.toml markets.toml && docker compose up` runs TimescaleDB,
  the schema step, the collector and the API with the explorer (on `localhost:7100`) from one
  image (`Dockerfile`), with an optional S3-compatible store under the profile `s3` (Versity S3
  Gateway, its bucket created on start). `examples/compose.external-db.yaml` leaves the database
  out for one of your own. `MARKETS_DATABASE_PASSWORD` is required. Each release tag publishes
  the image to `ghcr.io/white07s/markets-core:<tag>`, with its digest in the release notes.

- New option `collector.dmd_url`: the DMD site's API the collector asks (default
  `https://dmd.lseg.com/api/web`), for a mirror or a test feed.

- Coverage per feed and day: `GET /api/feeds/{feed}/coverage?day=YYYY-MM-DD` gives the minutes
  expected (the feed's first to last file of the day), seen, confirmed empty and missing, and the
  runs of missing minutes. The explorer shows the count in the day's header and hatches the gaps
  on the activity chart.

- The collector records the byte count and time each original was kept. It rechecks recent
  minute files by SHA-256 and keeps changed versions for review without counting rows twice.
  Run `markets-migrate` before restarting the collector. Python callers of `ingest.store` now
  pass the original returned by `ingest.land` in place of decoded text and an optional digest.

- `markets-sizes` reports storage by table, continuous aggregate and day, including chunk
  compression and the daily share of logical row bytes used by `raw`. Use `--json` for scripts.

- Configuration is one TOML file, `markets.toml` (or the path in `MARKETS_CONFIG`), validated
  when a program starts: an unknown key, a wrong type, a value out of range, an empty or blank
  string or a missing required option is refused with the key named. Options are grouped as
  `database`, `collector`, `originals`, `retention`, `api` and `names`; secrets are given as the
  name of an environment variable (`database.password_env`, `names.openfigi_key_env`), and a
  database URL holding a password or any other option libpq treats as secret is refused. Error
  messages and logs never show a secret's value. `api.host` must be an IP address (default
  `127.0.0.1`). New options: `collector.round_seconds` (the catalogue is now asked once per
  round) and `collector.concurrency`. `database.url` is required. The `MARKETS_*` variables of
  the prototype are no longer read; the README's Configuration table lists every option, and
  `examples/minimal.toml` and `examples/full.toml` are starting points.

- The reference-data model (`docs/REFERENCE_DATA.md`): legal entities, instruments, venues,
  listings and series with dated identifiers, two clocks and a resolution record for every link;
  its tables in `sql/reference_data.sql` (schema `ref`, PostgreSQL 17), with database guards,
  checked at commit, for append-only history, evidence, decision times, series links that agree
  with the feed's key, its ISIN's assignments and their listing's periods, feed conventions, and
  what a model may not decide; anything derived from a model's decision is published as a
  model's; concurrent writers are serialised per listing and per ISIN. Worked rows and as-of
  tests run in CI, on their own and next to the main schema from the Python suite.

- The working prototype: a Python package (`python/`, `markets_core`) with the collector
  (`markets-collect`) for the eight LSEG DMD feeds, the HTTP API that also serves the explorer
  (`markets-api`) and the schema step (`markets-migrate`, `sql/schema.sql`); the explorer
  (`web/`, React) with a neutral, replaceable theme (`web/src/theme/default.css`, or
  `api.theme_css` at run time). Original files are kept on arrival with their SHA-256. Retention
  is `retention.days`, applied by `markets-migrate`; unset keeps everything.

- The design (`docs/DESIGN.md`) and the workspace skeleton: `market-core`, `market-ingest`,
  `market-store`, `market-engine`, `market-query` and `market-py`, each with its contract in its
  README and no public API yet.
