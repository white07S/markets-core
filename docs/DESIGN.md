# Design

This is the design markets-core implements: what it must guarantee, how data moves from a feed
file to an answer, how it is stored, and how research reads it. It is written before most of the
code, and changes by pull request like the code. Sections marked **Open** are decisions not yet
taken.

## Contents

1. [Objectives](#1-objectives)
2. [What a feed delivers](#2-what-a-feed-delivers)
3. [Identity, clocks and numbers](#3-identity-clocks-and-numbers)
4. [From a file to a visible batch](#4-from-a-file-to-a-visible-batch)
5. [Storage](#5-storage)
6. [Two views of the same market](#6-two-views-of-the-same-market)
7. [What interactive reads use](#7-what-interactive-reads-use)
8. [The request model and routing](#8-the-request-model-and-routing)
9. [The archive: publish, verify, then evict](#9-the-archive-publish-verify-then-evict)
10. [Research from Python and Rust](#10-research-from-python-and-rust)
11. [Crates and dependency rules](#11-crates-and-dependency-rules)
12. [Operating limits and failure behaviour](#12-operating-limits-and-failure-behaviour)
13. [Open questions](#13-open-questions)

## 1. Objectives

In priority order:

1. **Correctness.** Keep every observation, correction, cancellation and source revision.
2. **Low latency for common reads.** A dashboard's cost does not grow with the size of history.
3. **Point-in-time correctness.** Rebuild exactly what a strategy could have known at a moment.
4. **History beyond the local disk.** Storage grows in an archive, not on the database's disk.
5. **Research access.** Event-level and aggregated history directly from Python and Rust.
6. **Simple operation.** Two long-running processes and scheduled jobs; no message broker.
   Anyone can run their own with `docker compose up` and one configuration file
   ([section 12](#12-operating-limits-and-failure-behaviour)).

The platform is the product; an explorer is its first client.

## 2. What a feed delivers

A feed publishes files, usually one per minute. **A file is a transport batch; a row is an
observation.** Both matter: the file is the unit of retrieval, retry and audit; the row is the
unit of analysis.

The first adapter reads LSEG Delayed Market Data (DMD), which publishes, per venue:

- **pre-trade** files: one row per change of the best bid and offer, with prices and sizes, and a
  price of zero meaning no order on that side;
- **post-trade** files: one row per published trade report, with execution and publication
  times, price, quantity, currency, venue, a transaction identifier and MiFID flags.

Facts about that source the design depends on:

- Files appear about 15 minutes after the minute they cover, and the catalogue keeps about two
  days. **The original bytes must be kept on arrival**, or they are lost.
- Layouts differ by venue group: field names, timestamp precision (nanoseconds in some files,
  microseconds in others) and how a missing price is reported.
- Reports may be published long after execution: an approved publication arrangement (APA) can
  publish a trade days, months or years late.
- Cancellations and amendments arrive as further reports with flags; in this source they come
  from APA feeds, not from the exchanges' own lit order books.

## 3. Identity, clocks and numbers

### Entities, instruments, listings and series

The full design is [REFERENCE_DATA.md](REFERENCE_DATA.md). In short:

- `entity_id`: a legal entity. `instrument_id`: one economically distinct instrument (a share
  class, a bond issue), issued by entities in dated roles. `listing_id`: one instrument on one
  venue (MIC, segment or operating) in one quote currency, over dated periods; an instrument has
  zero or more. `series_id`: the stream a feed delivers, linked to an instrument and, when on a
  listed line, a listing. Its key is declared per feed: the venue's order-book id, scoped by the
  source venue, where the feed gives one (ISIN, currency and MIC are then checked attributes);
  otherwise the identifier's scheme and value, the MIC and the currency. A blank field never
  becomes a key part: the row gets no series. The one exception is a report priced in percent
  of nominal (`PERC`) without a price currency, which such a price may legitimately lack: its
  key records that no currency was reported, apart from the instrument's series in a currency,
  and no currency is inferred from the notional. The price notation is not in the key; it is kept on
  every event, and price aggregates group by series and notation. For book-keyed series the MIC
  of execution is an event field.
- These ids are internal and stable. LEI, CIK, ISIN, ticker and vendor ids are dated
  identifiers attached at their own level; a missing one matches nothing.
- Every event references a numeric `series_id`, which exists from the first row seen. An
  unresolved series stays unlinked with a work item, never a guess.
- Every fact has two clocks, when it held (`valid`) and when the system believed it (`known`),
  and every link cites its resolution: rule, model or manual, with evidence and rejected
  alternatives.

### Source identity

- A **file version** is (feed, logical name, SHA-256 of the bytes). A resent identical file is a
  no-op; a changed file is a new version, linked to the one it replaces after review.
- A **source row** is (file version, line number).
- An **economic trade** has its own key, the provider's transaction identifier scoped by the
  feed's rules. Ambiguous links stay unresolved until a reliable rule exists.

### Clocks

| Clock | Meaning |
|---|---|
| event time | when the trade executed, or when the quote changed |
| publication time | when the venue or APA published the report |
| distribution time | when the source distributed the row |
| received time | when this system first held the bytes |
| available time (`available_at`) | the earliest time a strategy could have used the row |

An absent publication time stays unknown; an estimate is labelled as one. `available_at` carries
its method: **observed** (the first catalogue response that listed the file, an upper bound on
the listing, recorded in the landing area so a restart keeps it) when a collector saw the file
listed before taking it in, otherwise **estimated** by the rule
`dmd-minute-plus-delay` v1 (the end of the file's minute plus the feed's delay), since a later
listing cannot be excluded. A listing before the minute's start plus the delay, or after the
estimate, raises an alert. File membership is kept, not rebuilt from row times: a few rows fall
just past their file's minute. Original timestamps are
kept as integer UTC nanoseconds; a microsecond `timestamptz` derived by flooring is used for
partitioning and predicates.

**Ordering** is deterministic: original timestamp, then a source sequence where the feed has one,
then file version and line. A tie-break makes replay reproducible; it cannot recover an exchange
order the source never published.

### Numbers

Prices and quantities are parsed straight into exact decimals (at most 28 significant digits;
the feeds' fields have at most 17) with a declared unit, range checks and checked arithmetic.
The original text and notation are kept. Post-trade prices are in the row's currency; a
pre-trade price is in its book's own quote unit, which the row does not carry and which comes
from the listing once the series is resolved. Quantity and notional are separate optional
fields stored as reported, the notional with its currency; no nominal or scale is inferred from
them. A
percentage-quoted price (bonds) gives a cash amount only with a compatible nominal quantity. A
missing price keeps its reason. Floats are for statistics and indicators, never for stored
prices, quantities or amounts.

## 4. From a file to a visible batch

```text
discover ─▶ keep bytes ─▶ parse + validate ─▶ COPY + commit (batch n, head I) ─▶ project (head Q)
```

1. **Discover.** Reconcile the feed's catalogue with the ledger. New files go first; backfills
   get a bounded share of the queue.
2. **Keep the bytes.** Write to a temporary file, check the length, compute SHA-256, fsync, rename
   atomically on the same filesystem, fsync the directory. Copy to independent storage; keep the
   local copy until the remote checksum is verified. The engine records each version as pending
   upload in the commit that claims it (`ingestion.original_uploads`), and `market-originals`
   uploads and verifies it, recording the verified upload, which never changes afterwards.
3. **Parse and validate.** Header, identity, UTC fields, counts, identifiers, units, null rules.
   An incompatible layout is quarantined with the reason. Rejections are counted per reason.
4. **Commit.** Binary COPY into a session-local staging table, then one transaction under a writer
   lock: claim the file version, take the next batch number, route rows by the sealed-time cutoff
   (§6), write lineage, affected ranges and a projection work item, and advance the ingestion head
   **I**. An aborted transaction advances nothing.
5. **Project.** Recompute every minute row the batch changes from the events of batches up to it,
   change each day row by what its minute rows lost and gained (never by summing the whole day
   again), write those rows and advance the visible head **Q** in one transaction. The state is
   the tables, so a crash leaves Q at the last batch applied and projection resumes after it.
   The projector takes no lock on the ledger's tables that a commit waits for, so ingestion and
   projection never deadlock.

**Gaps are explicit.** Batch numbers can be contiguous while a vendor file is missing, so coverage
is tracked per feed: expected sessions, files seen, files confirmed empty, gaps. Readers see
incomplete intervals; strict research requests refuse them.

**Backpressure.** Queues are bounded in bytes as well as files. Backfills slow first. New work is
refused before the landing area fills. Retries back off with jitter, and an alert fires while the
upstream's recovery window is still open.

## 5. Storage

Three levels, plus the original files:

| Level | Where | Holds |
|---|---|---|
| Hot | PostgreSQL rowstore and engine memory | the current day's events, latest state, open aggregates |
| Warm | TimescaleDB columnstore on local disk | recent events (initially 60 days), minute bars, summaries |
| Cold | DuckLake: Parquet (ZSTD) on S3-compatible storage, catalog in PostgreSQL | all history, versioned |
| Originals | object storage, independent of the above | every file version's bytes |

### PostgreSQL schemas

- `ref`: legal entities, venues, instruments, listings, series, identifiers and the resolution
  record ([REFERENCE_DATA.md](REFERENCE_DATA.md), `sql/reference_data.sql`), bitemporal; later
  feeds, currencies, calendars and corporate actions.
- `ingestion`: `file_versions`, `batches`, `feed_coverage`, `processing_errors`,
  `unresolved_identifiers`, `projection_work`, `name_queue` (the ISINs to name).
- `market`: `quote_events` (hypertable on distribution time), `trade_reports` (hypertable on
  publication time, execution time kept), `late_events` (partitioned by receipt).
- `serving`: `latest_quote`, `latest_trade`, `quote_minute`, `trade_minute`, `feed_minute`,
  and the day summaries below.

### Day summaries: one table per kind of row

**Decided:** the day summaries are kept per kind of row, not per grouping. In place of
`feed_day`, `instrument_day`, `venue_day` and `currency_day` there are two tables, each at its
finest grouping:

- `serving.quotes_day`: per feed, UTC day and instrument;
- `serving.trades_day`: per feed, UTC day, instrument, venue and currency.

A feed's day, an instrument's day across venues, and the figures per venue or currency are sums
of their rows at read time: one row per instrument (and venue and currency) is far fewer than
the events it sums, so the sum costs little, and no grouping can disagree with another kept
apart. Quotes and trades stay
apart because their columns differ (prices and sizes, against volume, VWAP's parts, open and
close). `serving.feed_minute` holds the rows per feed and minute and each minute's file, which a
day's activity and coverage read. A new grouping becomes a table only when its sum at read time
is measured to be too slow.

The day summaries are exact for a whole UTC day: open, close and the last quote break ties in
time by file and line. A window shorter than a day reads the per-minute aggregates, which keep
no file and line, so there a tie in time across venues has no defined winner.

### Physical choices

- One-day chunks to start. Complete chunks convert to the columnstore after a day.
- Indexes to benchmark: `(series_id, time, source key)` for instrument reads; `(feed_id, time,
  source key)` for browsing a feed. Columnstore segments by series, against a coarser grouping for
  sparse feeds.
- No global unique index on events: TimescaleDB unique keys must include the partitioning column.
  Replay safety comes from the file-version claim and unique staged line numbers; cross-time
  trade identity lives in a relational mapping.
- A sparse map from (execution day, series) to later report batches lets an execution-time query
  find a correction published months later without scanning everything in between.
- The raw source line is kept on event rows only until retrieval from the originals is proven;
  then rows carry (file version, line) and a bounded local cache serves interactive inspection.
  Trade reports committed before line digests were kept get theirs from the raw line first
  (`markets-engine backfill-digests`), so cancellations still match once it is gone.

## 6. Two views of the same market

**As published.** Quotes by distribution time, reports by publication time, cancellations and
amendments included, counted as reports. One file version is chosen per published view so a
replacement never doubles volume.

**Effective.** Trade chains resolved within the provider's identity scope, in revision order,
at a knowledge cutoff. A replacement that moves a trade's time or instrument removes it from its
old bucket and adds it to the new one. Unknown references are reported and excluded from
certified totals.

**Quote state.** A zero or withdrawn side clears that side. A window may be seeded with the last
valid quote before it, when the session allows. Time-weighted spread integrates over valid
intervals only; a gap, a closure or a stale period is never carried through.

**Prices and volume.** OHLC from eligible events in the chosen order. VWAP is
Σ(price × eligible quantity) / Σ(eligible quantity); a missing price adds to neither. Cash
turnover is reported apart from price-weighted quantity.

**Late corrections.** Each stream has a sealed cutoff, advanced under the writer lock. Rows older
than the cutoff go to `late_events`; a report published today with an old execution time still
belongs to today's publication chunk. Affected cold results are rebuilt from the verified
release plus newer events, and marked pending until then.

## 7. What interactive reads use

| Read | Source |
|---|---|
| latest quote or trade | one row per series in `serving.latest_*`, with its age and status |
| a day | `feed_minute` and the first page of `quotes_day` or `trades_day`, in one response |
| a window [start, end) | minute rows inside; raw events at partial edges; distinct counts as unions |
| a chart | one ordered series of minute bars; longer bars rolled up from minutes |
| raw rows | on demand only, cursor-paged by (time, source key), with file version and header |

Every serving row is written by exactly one owner. Responses carry the visible batch, the
coverage, pending corrections and the last available time, so a cache key is (scope, revision),
never just the day. Applying a review changes serving rows without moving Q, so the serving
tables' revision is Q and the number of reviews the projector has applied, never Q alone.

**Decided** for the explorer's API on the engine's store (`markets-api` with `api.store =
"engine"`, [README](../README.md#the-explorer-on-the-engines-store)): a day's counts come from
`serving_v2.feed_day` (a shorter window from `series_minute`), its activity from `feed_minute`,
its ranking and trade breakdowns from `quote_minute` and `trade_minute` summed at read time, and
its coverage from the committed file versions. `venue_day` and `currency_day` are not read: they
leave out bars without a MIC or a currency, which the explorer shows as groups of their own, and
the ranking needs the minute rows anyway. A table per series and day (the per-kind day tables of
section 5) is added once that sum is measured to be too slow. Each answer is read in one
snapshot and names its revision. Days before a deployment's engine started are read from the
collector's tables, read-only, up to a configured day, or taken in from the kept originals.

Targets, p95 on a warm cache during ingestion: latest quote 10 ms, chart 50 ms, a day's dashboard
or a raw page 100 ms, an arbitrary window ranking 250 ms; a file visible within 10 s of discovery.

## 8. The request model and routing

A request names: series or universe, a half-open UTC range, columns, resolution, time basis,
knowledge cutoff, adjustment policy, rule and calendar versions, and completeness requirements.

Three progress markers: **I** (highest contiguous committed batch), **Q** (highest contiguous
projected batch), **B** (highest batch in the verified release). Always B ≤ Q ≤ I.

| Route | When | Reads |
|---|---|---|
| A, recent | everything needed, corrections and lookback included, is local | PostgreSQL |
| B, release | a pinned, reproducible run | the verified release only |
| C, through now | history plus the latest data | the release, plus batches B+1 … Q from PostgreSQL |

For route C the query captures the release and Q in one database snapshot, takes a lease that
keeps the release's files from cleanup, stages the tail, then releases the guard before the long
scan. Corrections and lookback are resolved over the combined inputs before windows are computed
and the output is trimmed. A missing file or release fails a strict request; an older release is
never silently mixed with an arbitrary newer tail.

**Decided** for the knowledge cutoff: a row counts when its file version was available by the
cutoff; an estimated availability is admitted or excluded as the request says. Corrections are
resolved over the rows that count. The reviews that count link a file's versions into a chain,
which counts its last version available by the cutoff: before a replacement was available, the
version it replaces is what could be used. A request's version is a revision, a batch up to Q
and the number of reviews recorded (a review can count from the batch it was recorded at); the
answer names it, so pinning it repeats the answer.

**Decided** for routing (`market-query`, [README](../rust/crates/market-query/README.md#routing-by-the-release-head-b)):
the source is split by batch, not by time. A release holds every row of its batches, late
corrections to earlier days included, so batches up to B come from the release B names and
B+1 up to the revision's batch from PostgreSQL. File versions and reviews are always read from
PostgreSQL. Trade reports are found on both sides, then every report of their chains on both
sides, before the rules run once over all of them. A release that does not end at B fails the
request. With an archive, trade bars are computed from events; the serving tables answer route
A only.

## 9. The archive: publish, verify, then evict

1. **Publish** nightly: all batches B+1 … U for a fixed U ≤ Q, corrections to archived periods
   included, in one DuckLake transaction tagged with a deterministic release id.
2. **Verify** the snapshot by id: counts, keys or ordered digests per day and feed, null counts,
   scales, time ranges, object readability, source coverage.
3. **Point** to it: under the archive guard, check the previous B, then atomically record the new
   release and U. Readers use only this pointer.
4. **Recover**: a crash after the lake commit finds the release id in snapshot metadata and
   re-verifies it; a failed verification blocks newer releases.
5. **Evict** a chunk only when it is outside warm retention, sealed, covered by a verified release
   for at least the overlap period, backed up, free of open reconciliation defects, and not
   leased by a reader. Drop and advance the local coverage floor together.

The database transaction and the lake snapshot are separate commits even on one server; the
release log bridges them.

**Decided** (`markets-archive`, [README](../README.md#the-archive)): U is the last batch committed
before the run's UTC day began, at most Q. Files are one per event table and UTC day, named by
release and content, and registered in the catalog after their upload has been verified. The
release id is the batch range; the release log is the catalog's tagged snapshots and its
`releases` table, and B in `ingestion.heads` is the only pointer. Verification compares row
counts and an order-independent digest of the row values per table, UTC day and series, and
re-reads every object's length and digest by HEAD.

**Decided** for reading releases (`market-archive`): readers never read the DuckLake catalog.
`markets-archive` records each release in the store (`ingestion.releases`,
`ingestion.release_files`) in the transaction that moves B, so B moves only to a recorded release
and a reader sees exactly the files B names. Trade reports are located through
`market.trade_lifecycle`, so **eviction drops event chunks only and keeps the lifecycle**, the
file versions and the reviews. A reader fetches the one file per report it needs, checks it
against the recorded length and SHA-256, and rebuilds rows by the store's own rules. Quotes are
found by day, and in late-event files by the distribution times recorded for their quotes.

**Decided** for eviction (`markets-evict`, [README](../README.md#eviction)): a UTC day is the
unit, all three event tables together, and eviction runs only as the eviction role (never a
superuser or the tables' owner), through one function of the store (`market.evict_day`) that
checks and records what it drops. What keeps the archive's copy is S3 Object Lock: the
publisher (`markets-archive`, `archive.retain_days`) checks each file's bytes against the store's
record, puts that exact object version under retention and records version, mode and end; the
store refuses to evict a day whose files have no such record, which the eviction role cannot
write. Eviction verifies and relies on that recorded version only, and sets no retention of its
own. A day goes when
it is older than `evict.keep_days`, every event row of it is in a batch up to B, and each
release's rows of it are those of the file that release recorded for the day; the files are
verified again against the store (object, length, SHA-256, replay order, rows and digest per
series) just before. The drop runs READ COMMITTED (a REPEATABLE READ snapshot taken before the
lock was granted could miss a row committed meanwhile), plans the day again under the lock, and
holds the release head's row exclusively: every reader of the
recent store locks that row before its snapshot, so no reader is in a snapshot that still needs
the rows (this is the lease of section 8 for the recent store), and none starts one until the
drop commits. The drop and `ingestion.evictions` (day and B at the drop) commit together. The
highest B of the evictions in force there (not restored) is how far the recent store no longer holds every row of its batches:
it refuses to read them, so only a release answers for them. The serving tables are kept, and
the projector refuses a batch that would recompute an evicted day rather than recompute it from
incomplete rows (late quotes count by the distribution times their release recorded, since they
are kept on the day they were received); a correction to an evicted day therefore stops the
projection until the day is restored.

**Decided** for what eviction checks besides the files (`market.eviction_hold`, migration 10;
the store refuses the drop itself on any of them):

- **Overlap:** every release holding rows of the day was recorded as verified at least
  `evict.overlap_days` ago (a day at least, never off), by the store's clock
  (`ingestion.releases.recorded_ns`, which the publisher cannot set). `evict.keep_days` is the
  warm retention.
- **Backed up:** the release B names has a catalog backup, recorded by the publisher
  (`ingestion.catalog_backups`); `markets-evict` checks it out in S3 (manifest bytes as
  recorded, every listed file as uploaded) before any day, and stops on one that does not.
- **No open reconciliation defect** touches the day: a file version held for review whose
  logical file has rows on it (the review would withdraw or release them), an unresolved
  identifier on one of its rows (the resolver reads the row), or a period of it whose coverage
  is expected or a gap (its files may still come). Trade chains left orphan or unresolved are
  the feed's data as observed and may never resolve, so they do not hold a day; a later report
  that resolves one stops the projector and is handled by a restore.
- **Not just restored:** a restored day stays until the projector has passed the ingestion head
  of the moment it was restored, so the batch that asked for the restore is projected first.

**Decided** for rebuilding an evicted day (`markets-evict --restore`, `market.restore_day`):
the day's event rows are put back into the store from the release files that hold them, read in
the version the archive retained and checked against their records, and the projector then
recomputes as for any batch: from the release (now back in the store) plus the newer events,
by its one set of rules, rather than by a second path that reads the archive. The store moves the
staged rows only if the day is evicted, holds none of its rows up to the last batch its
evictions reached, and every release's rows of the day are as many as its file; the caller
compares the rows then in the store with the files, series by series, before it commits. Until
the restore, nothing is marked pending: the projection stops, visible as I − Q. The
evictions stay as a record, marked restored; the evicted marker of section 8 counts only
evictions in force. A restored day is evicted again once a release holds every row of it.

**Decided** for how long releases are kept and how they are read: for as long as the store
records them, which is for good. `markets-archive` extends the retention of each recorded
version to `archive.retain_days` from the run once less than half of it is left, after checking
its bytes again, and fails rather than let it lapse when that option is unset. Every reader of a
release file (`markets-evict`, `market-archive`) fetches the version recorded as retained, so a
newer version or a delete marker under its key changes nothing.

## 10. Research from Python and Rust

The Python package exposes `latest`, `bars`, `events`, `snapshot` and `replay`. Bulk results are
Arrow record batches; the Rust side releases the interpreter during heavy work on owned buffers.
Every run records its release, tail identity, knowledge rules, series, coverage, corrections,
calendar, code revision and output digest, so the same inputs give the same result. A corrected
release is a new input, not an edit of an old result.

**Decided** (`market-py`, [README](../rust/crates/market-py/README.md)): every function takes
the knowledge cutoff as a required argument, `"latest"` only when said; exact numbers are
`decimal128(38, 18)` and a value that does not fit is refused, never rounded; each table's
schema metadata names the revision it is as of. `snapshot` is the last quote of each series
within a lookback, and `replay` reads a request a chunk of time at a time, every chunk pinned
to the revision of the first. They read the recent store until the archive is a source of
`market-query`.

A backtest decision at time t uses only rows with `available_at` ≤ t. With a 15-minute delayed
feed, a trade at the open can be an outcome of an open-time decision, never an input to it.

## 11. Crates and dependency rules

```text
market-py ─▶ market-query ─▶ market-engine ─▶ market-core
                 │                 ▲
                 └─▶ market-store ─┘─▶ market-core
market-archive ─▶ market-query, market-store (implements market-query's Archive)
market-collector ─▶ market-ingest ─▶ market-core
market-originals ─▶ market-store, market-ingest (uploads each original, verifies it in S3)
market-service ─▶ market-collector, market-store, market-engine, market-originals
market-fundamentals ─▶ market-core (a program of its own; the schema `fundamentals` beside `ref`)
```

- `market-service` is the composition root of the `markets-engine` program: the one crate that
  wires the clock, sockets, signals and threads to the others.

- `market-core` depends on no I/O, database client, clock or runtime. Time is an argument.
- Adapters depend on the core through narrow ports, never the reverse.
- One rule, one owner: a calculation lives in one crate and every consumer calls it.
- Workspace lints forbid `unsafe`, `unwrap`, panics, unchecked arithmetic and float arithmetic in
  amount code; a crate that needs an exception states the reason at the allow.

## 12. Operating limits and failure behaviour

Conservative starting limits, to be measured: four concurrent downloads, two parse workers, one
commit coordinator, one projector; one heavy analytical job at a time, with DuckDB at two threads
and a memory setting, plus a process limit (DuckDB's setting does not bound every allocation).

Separate database roles for ingestion, API reads, archive publication and eviction; only the
eviction role can drop chunks. Off-host base backups with continuous WAL archiving, backups of
the lake catalog, versioned originals, and a restore exercised before the first eviction.

- Archive unavailable: ingestion and warm reads continue; eviction stops.
- Database unavailable: verified bytes wait in the landing area up to its limit.
- After a restart: recover the committed state before reporting freshness.
- A corrupted landing file is refused and kept for review.

Each of these is a scripted drill, run in CI: [DRILLS.md](DRILLS.md).

Watch: discovery lag, per-feed gaps, rejections, queue bytes, I − Q, Q − B, free disk runway, WAL
archive age, last successful restore, query p95.

### Running it: Docker Compose

The supported deployment for someone starting their own is the `compose.yaml` at the root:
`db` (PostgreSQL with TimescaleDB), a one-shot `migrate`, `collector`, `api` (which also serves
the explorer), under the profile `engine` the Rust engine (`markets-engine`: landing, scheduler,
batch ledger and projector in one process, with readiness, liveness and metrics) and its one-shot
`engine-migrate`, and under the profile `s3` an S3-compatible store. One image runs every program
with a different command; it is built and smoke-tested in CI and published for each release tag.

- **Everything per deployment is configuration**, in one validated file: which feeds, where the
  database and the bucket are, where originals land, retention (default: keep everything),
  limits. The `db` and `s3` services are conveniences; a deployment that has its own database or
  bucket leaves them out and names its own.
- **Data lives in volumes or external stores, never in the image.** Upgrading is pulling a newer
  tag; `migrate` brings the schema forward and refuses to start on a schema newer than itself.
- **The explorer's look is a theme**, a CSS file of design tokens with a neutral default; a
  deployment mounts its own to restyle it without rebuilding.
- **Secrets** (database password, bucket keys, a reference data API key) are read from the
  environment variables the configuration names.

## 13. Open questions

- **Decided** for TRADEcho's post-trade files: a cancellation or amendment carries the
  transaction id of the report it changes, resolved by the rule `echo-tid-chain` v1
  (`market-engine`, lifecycle). **Open** for other APA feeds.
- **Open:** whether a feed ever replaces a published file, and how often.
- **Decided:** the source gives a file no publication time of its own; `available_at` is observed
  by polling or estimated by rule (section 3).
- **Decided:** price scales and units per feed and notation (section 3, Numbers).
- **Decided:** the series key is declared per feed (section 3).
- **Open:** segment-by choice for sparse series in the columnstore.
- **Decided:** the `s3` profile runs the Versity S3 Gateway (Apache-2.0, released about monthly,
  a 39 MB image, objects kept as plain files); MinIO's community images are no longer published.
