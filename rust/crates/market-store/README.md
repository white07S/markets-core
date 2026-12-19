# market-store

This workspace crate owns the PostgreSQL adapter. The Rust API is internal.
The stored format starts at v2 and follows [the storage design](../../../docs/DESIGN.md#5-storage).

## Apply the schema

Run `market_store::migrate(&mut client)?` as an explicit step with a connected
`postgres::Client`. The caller supplies the connection and its security settings.
Use PostgreSQL 17 with TimescaleDB in `public` (CI uses 2.32.3). The migration
login needs permission to install the extension if absent, create schemas,
tables and roles, and own TimescaleDB policy jobs. Keep it separate from
application logins. Use an empty database or one with the prototype installed.

Each run first applies the reference-data schema, [`sql/reference_data.sql`](../../../sql/reference_data.sql)
(schema `ref`: instruments, identifiers and the resolution record), whole: the file can run
again without harm and changes on its own, so its SHA-256 is kept apart, in
`ingestion.reference_schema`. It needs the `btree_gist` extension (shipped with PostgreSQL)
and the right to create the role `ref_writer` when it is missing.

The runner serializes migrations with a transaction advisory lock, checks the
ordered versions and SHA-256 digests in `ingestion.schema_version`, then commits
pending DDL and history together with synchronous commit enabled. Retry after an
unknown commit outcome. Add a new numbered entry for changes to the format.
Never edit the files of an applied migration.

A program that writes to the store checks it at start with
`market_store::verify(&mut client)?`, which changes nothing: every embedded
migration applied with its digest and nothing newer, and this build's reference-data schema, or
`Pending`, `UnexpectedVersion` or `ChecksumMismatch` naming the version, or `ReferenceSchema`.
Each of the group roles below may read the history it checks (migrations 5 and 14).

| Schema | Contents |
| --- | --- |
| `ref.event_series` | Numeric series by feed and venue/book or scheme/identifier/MIC/currency; the currency is NULL for a key priced in percent of nominal that reports none (migration 12), one such series per feed, identifier and MIC. The prototype's `ref.series` includes notation and cannot represent both keys. Its links stay separate. |
| `ref` (the rest) | The reference data of [REFERENCE_DATA.md](../../../docs/REFERENCE_DATA.md): instruments, identifiers, names and the resolution record of every link. The store writes instrument names there ([Name instruments](#name-instruments)). |
| `ingestion` | File identity, receipt and availability, reviewed replacements, batches, heads, affected ranges, seals, coverage, errors, work queues, the upload of each version's original (migration 13), and the ISINs to name (`name_queue`, migration 14). |
| `market` | Quotes by distribution, trade reports by publication (execution if missing), late rows by receipt, every report's lifecycle status (`trade_lifecycle`), trade revisions and the sparse execution-day map. |
| `serving_v2` | Latest state, minute bars, counts per series and minute, and summaries, independent of the prototype's `serving` tables. |

For a source row, join `ingestion.source_rows` to `ingestion.file_versions` on
`file_version_id` for the header, file clocks and availability method. The view
reads the original lines from the three hypertables. The writer must claim a
file once and check unique line numbers in staging. It assigns batch numbers
under a lock on `ingestion.heads`, in the transaction that advances `ingested`.
The projector advances `projected` with its serving writes. NULL means no batch yet.

For event predicates, supply `chunk_time` as `market.floor_micros(ns)` for the
partition clock. Keep all original nanoseconds, including a null publication
time. For replay order use the original clock, `source_sequence NULLS FIRST`,
file version and line. The one-day event and bar chunks move to columnstore
after a day. There is no automatic retention policy.

## Access

Grant each application login only its group role, for example
`GRANT markets_read TO example_reader;`. The first migration reserves four
cluster-wide role names and refuses pre-existing roles with those names.

| Role | Access beyond reading the store |
| --- | --- |
| `markets_read` | None; it may read instruments, their identifiers and names in `ref` (`ref.isin_names_as_of`, migration 14) |
| `markets_ingest` | Reserve file version ids, append events and lineage, maintain work and projections, advance ingestion and projection heads, record the uploads of originals; queue and record instrument names, as a member of `ref_writer` (migration 14) |
| `markets_publish` | Advance the verified head |
| `markets_evict` | Evict a UTC day of event rows through `market.evict_day(day, through, overlap_days)`, and restore one through `market.restore_day(day)` (migrations 9 and 10) |

## Uploads of originals

Migration 13 adds `ingestion.original_uploads`, one row per file version: the landing area's
day folder of its original (`landed_on`), when its first PUT was claimed (`put_ns`), and when
its upload was verified, with the object's key (`uploaded_ns`, `object_key`). `ledger::commit`
writes the row in the transaction that claims the version, with the day the caller gives
(`File::landed_on`), so no version is without one; the migration writes one, without a day,
for every version committed before it. `market_store::originals` owns the table:

- `pending(client, after, limit)`: a page of versions not uploaded yet, in id order;
- `record_landing`: the day found for a version that has none;
- `claim_put`: the first PUT's claim, once (`None` when another uploader claimed it);
- `record_uploaded`: the verified upload and its key, once;
- `backlog(client, feed)`: how many of a feed's versions are pending, and the oldest's
  received time (the engine's metrics).

A verified upload needs its claim and its day (a check), and the table's trigger refuses to
change any step once recorded: a landing area's copy may be removed only once its upload is
verified, so nothing may unverify it. Only `markets_ingest` writes the table, and nobody
deletes from it; every role reads it. `market-originals` does the uploading.

## Name instruments

`market_store::names` records the names of the ISINs the store takes in, under the
`markets_ingest` role. The ledger queues every ISIN of a committed file's rows in
`ingestion.name_queue`, whatever its series key; migration 14 queues those taken in before it
(from series keys, and from the events of series keyed by a venue's book, which it reads once).

```text
names::claim(&mut client, n)?            up to n due ISINs, claimed for a minute
  -> a naming source (market_core::resolution::NamingSource, OpenFIGI's in market-ingest)
names::record(&mut client, &claim, &isin, &answer)?   or   names::failed(...)  (again in an hour)
```

`record` writes, in one READ COMMITTED transaction under the ISIN's lock, the answer as a
`ref.source_record` and, by the rule `openfigi-isin-name` version 2 (docs/REFERENCE_DATA.md,
section 9): a new instrument of the answer's class with the ISIN and the name when no
instrument holds the ISIN; the name on the instrument that does, with the ISIN's decision as its
basis; nothing when that instrument has a name already. A name the source chose among several
(`passed_over`) is recorded as one name, the others named in the decision's reason. A decision is
held as `ambiguous` when the source gives several names without choosing (`Conflicting`) or
several instruments have held the ISIN. An unknown ISIN gets no
decision. Unknown and held ISINs are asked again after a week, and the rule's next decision
supersedes the held one. An answer whose claim lapsed is dropped. Readers take names from
`ref.isin_names_as_of(on_date, known_at)`, as `markets-api` does for the engine's store.

## Evict a day

Migration 9 lets the eviction role drop event chunks only through
`market.evict_day`, a function that runs as the owner (the role's earlier
`market.drop_chunks` grant is revoked); migration 10 gives it its third argument
and the checks of `market.eviction_hold`. `market.evict_day(target_day, through,
overlap_days)`: `target_day` is a UTC day as days since 1970-01-01, `through`
the release head B the caller verified against, `overlap_days` the overlap
period (a day at least). The migration also adds to `ingestion.release_files` the object version
`markets-archive` put under S3 Object Lock retention, its mode and when the
retention ends (`version_id`, `lock_mode`, `retained_until_ns`); only
`markets_publish` may write them. It runs only
in a READ COMMITTED transaction (in REPEATABLE READ the snapshot could predate
the lock, and miss a row committed while it waited). In the caller's transaction
it:

1. takes `ingestion.heads` in ACCESS EXCLUSIVE mode (`market.lock_for_eviction()`,
   which the caller may call first to hold the lock while it checks more);
2. refuses (SQLSTATE `55000`, nothing dropped) unless B is `through`, the
   release ending at B is recorded, no row of the day in `market.quote_events`,
   `market.trade_reports` or `market.late_events` is in a batch after B, and,
   for each table, each release's rows of the day are as many as the
   `ingestion.release_files` row of that release, table and day records, and
   every such file has a recorded version retained until a day from now at
   least, and `market.eviction_hold(target_day, overlap_days)` finds no reason
   to keep the day (below);
3. drops the day's chunks of the three tables, checks that no row of the day is
   left (a chunk not aligned to the day is refused), and records the day, B and
   the rows dropped per table in `ingestion.evictions`. It
   returns the rows dropped per table.

It does not compare the rows with the archive's objects: that is the caller's
part (`markets-evict` verifies every file again just before). The trade
lifecycle, file versions, reviews and serving tables stay. The highest
`through_batch` of the evictions in force (`restored_ns IS NULL`) is how far the
store no longer holds every row of its batches. Every role may read
`ingestion.evictions`.

`market.eviction_hold(target_day, overlap_days)` (migration 10) returns why the
day must stay, or NULL: the release B names has no catalog backup recorded
(`ingestion.catalog_backups`, written by `markets_publish`); a release holding
rows of the day was recorded (`ingestion.releases.recorded_ns`, set by the
store's clock, never by the publisher) less than `overlap_days` ago; the day was
restored and the projection head has not reached the ingestion head of that
moment; or an open reconciliation defect touches it (a file version held for
review whose logical file has rows on the day, an unresolved identifier on a
row of the day, a period of the day whose coverage is `expected` or `gap`).

## Restore a day

`market.restore_day(target_day)` (migration 10) puts an evicted day's rows back.
The caller (`markets-evict --restore`) first copies the rows of the day's release
files, up to the highest `through_batch` of its evictions in force, into
`ingestion.restoring` (every column of the event tables and the table each row
belongs to; the eviction role may only insert there), in the same READ COMMITTED
transaction. The function then takes the release head's lock as `evict_day`
does, and refuses (SQLSTATE `55000`, nothing changed) unless the day is evicted,
the store holds none of its rows up to that batch, and the staged rows are all
of the day and of those batches, as many per release and table as the
`ingestion.release_files` row records. It moves them into
`market.quote_events`, `market.trade_reports` and `market.late_events`, empties
the staging table, marks the day's evictions restored (`restored_ns`, and
`restored_at_batch`, the ingestion head then) and returns the rows restored per
table. The caller compares the rows then in the store with its files, series by
series, before it commits. A restored day can be evicted again, under the same B
too.

## Commit a file version

`market_store::ledger` is the batch ledger, under the `markets_ingest` role. A
writer calls `ledger::open(&mut client, &key)` with the version's feed, name and
SHA-256. It answers `Committed(id)`, or `Pending(id)` with a freshly reserved id
to stamp on every parsed event. Then `ledger::commit(&mut client, &file)` writes
the version in one transaction of its own:

1. binary COPY of the events into a session-local staging table, with their
   series ids (new keys are added to `ref.event_series` in sorted order);
2. under the lock on the `ingestion.heads` row: claim the version by its key,
   take the next batch number, route each row older than its stream's
   `ingestion.seals` cutoff to `market.late_events`, and write the batch with
   its counts, the affected ranges, the rejection counts, a projection work
   item and the new ingestion head `ingested`.

For example, with a parsed file's events and their raw lines:

```rust
use market_store::ledger::{self, Commit, Content, File, Opened, Row};

let id = match ledger::open(&mut client, &key)? {
    Opened::Committed(_) => return Ok(()),
    Opened::Pending(id) => id,
};
// Parse with `id`, then build `version` (a `market_core::FileVersion` with `id`).
let rows: Vec<Row> = events.iter().zip(&lines).map(|(event, raw)| Row { event, raw }).collect();
let file = File {
    version: &version,
    header: &header,
    content: Content::Parsed { rows: &rows, rejections: &rejection_counts },
};
match ledger::commit(&mut client, &file)? {
    Commit::Applied { batch, late } => { /* `batch` is now the head */ }
    Commit::AlreadyCommitted(id) => { /* committed before, under `id` */ }
}
```

A commit is all or nothing, and once per key: a repeat, or the same bytes
parsed again under another reserved id, answers `AlreadyCommitted`. After an
error the outcome may be unknown (a lost reply); retrying the same file is safe.
Batch numbers have no holes, and the head only moves forward (a trigger refuses
any update that moves `ingested` back). A file refused as a whole is recorded
with `Content::Refused { reason }`: its version and reason, without a batch.

Rows are checked before anything is written. A row of another version or feed,
lines out of order, and a NUL character in a raw line are refused with
`LedgerError::Row`. A trade report without a price keeps its unit, its notation
and its reason; a blank price with no reason stays without one (migration 3
replaces the v2 checks that required a reason and dropped the unit).

## Project committed batches

`market_store::projector` applies committed batches to `serving_v2`, under the
`markets_ingest` role. `projector::project_next(&mut client)?` applies the batch
after the projection head Q in one transaction of its own, or answers
`Step::UpToDate(q)` when Q equals I; `project_pending` repeats it until Q
reaches I. One projector runs at a time (a transaction advisory lock).

```rust
use market_store::projector::{self, Step};

match projector::project_next(&mut client)? {
    Step::Projected(revision) => { /* `revision.batch` is now Q */ }
    Step::Reviewed(revision) => { /* reviews applied, Q unchanged */ }
    Step::UpToDate(revision) => { /* nothing to apply; `None` before the first batch */ }
}
```

Each step names the revision the serving tables are at: Q and `applied`, the number of reviews
the projector has applied (migration 11, a column of `ingestion.heads`). The reviews that count by
a batch are the first ones recorded, and are applied in that order, so the applied ones are
reviews 1 to `applied`, and the tables at (Q, applied) hold the answer of that revision
(`market_engine::knowledge::Revision`). A review changes the tables without moving Q, so a reader
that keeps what it read from them keys it on (Q, applied), never on Q alone:
`recent::Heads::serving` reads it in the reader's snapshot. Both move in the transaction that
writes the tables; a CHECK keeps `applied` at most `reviewed`.

In that transaction it records the batch's reports in `market.trade_lifecycle`,
resolves again every chain they touch (`echo-tid-chain` v1, see
[market-engine](../market-engine/README.md#trade-lifecycles-echo-tid-chain-v1)),
recomputes each minute whose effective trades or quotes changed from the events
of batches up to the one projected, changes the day rows of those minutes by
what their minute rows lost and gained, recounts each series and minute it
touched as published, and advances `projected` only from the value it read and
never past `ingested`. The tables at head Q are a function of batches 1..=Q and
the replacements that count by then, so replaying from empty gives the same
rows.

Each step is a few set-based statements over all the keys a batch touches, and
nothing reads a whole day, so a batch costs about the same at the end of a day
as at its start. On CI's runner, files of a realistic size (a minute of 20,000
quotes over 4,000 books, or of 3,000 trade reports over 1,000 instruments)
project at about 200 batches a minute; `cargo test --release -p market-store
--test projector -- --ignored --nocapture throughput` measures it against the
database in `MARKETS_TEST_DATABASE_URL`.

The projector and the ledger can run side by side: the projector's tables keep
no foreign keys to the ledger's (migration 8), so the projector takes no lock on
the ledger's tables that a commit waits for, and a commit takes none that the
projector waits for except the heads row, which it releases without waiting.

One version of a logical file counts at a time. A version committed after
another version of its logical file is held: listed in
`market.uncounted_versions`, its reports `held`, it counts nowhere. A row
inserted into `ingestion.replacements` (previous and replacement version of one
feed and logical name) gets `effective_batch`, the ingestion head at the review.
As soon as Q has reached it, the next projector call applies the review under
its own feed, with no later batch needed: the previous version is withdrawn
(its reports `replaced`) and the replacement released, and every bar, count and
latest row either was in is recomputed.

Two edge cases, decided as `market_engine::knowledge` decides them:

- A review whose replacement was refused (recorded with `Content::Refused`, so
  without a batch) withdraws the previous version and releases nothing: the
  file counts nothing until a later review replaces the refused version with
  one that was committed.
- A review of a version that does not count for its file (held and not
  released, or replaced already) is refused when it is recorded (migration 6),
  so the projector never applies one.

A quote whose spread, mid or spread over a minute needs more than 28 digits
(`market_engine::bars::measurable`) is left out of the quote bars; the
projector records it in `market.quote_rejections` (file version, line, batch,
series, reason) when it projects its batch, and goes on. It is still counted as
published in `series_minute` and can be its series' latest quote.

A cancellation is matched against its original on the whole line: each trade
report keeps `line_digest`, the SHA-256 the parser takes of its line apart from
the publication and distribution times and the `CANC` and `AMND` flags. For a
report committed before migration 4, which has none, the projector takes the
same digest of its kept raw line read with its file's header
(`market_ingest::trade_line_digest`), unless the digest was backfilled.

Before raw lines are dropped, `market_store::digests::backfill(&mut client)?`
(`markets-engine backfill-digests`, role `markets_ingest`) takes each such digest
once and records it in `market.line_digests` (migration 11), where every reader
of trade rows finds it. It leaves the event rows as committed, so an archive
release that holds them still matches the store. It works one file version per
transaction, writes only what is missing, may run beside the projector, and
reports the digests written and the reports left without one (a header the
parser does not read, or a raw line already gone). Finding the versions reads
every trade report once.

Nothing is held in memory between batches. After a crash or an error, Q and
the tables are as the last committed batch left them, and the next call
projects the batch after Q. A batch that keeps failing stops the projection
there, visible as I − Q.

A batch that would recompute anything of an evicted day (a minute of it, a
minute with late quotes received on an evicted day by the distribution times
their release recorded, a chain with a report whose row is gone, the quotes of a
withdrawn or released version there, a latest quote found again among older
events) is refused with
`ProjectError::Evicted(day)`: its rows are not in the store to recompute from.
Q stays before it until the day is restored (`market.restore_day`); the next
call then projects the batch over the whole day. Only evictions in force count.

| Table | Rows |
| --- | --- |
| `latest_quote` | The latest quote per series in the ordering key, with its status (`two_sided`, `crossed`, `bid_only`, `offer_only`, `empty`). |
| `latest_trade` | The latest effective report per series by publication. |
| `quote_minute` | Mid OHLC, close bid and offer, updates, Σ spread × ns and valid ns per series, minute, unit and notation. |
| `trade_minute` | Effective reports by execution minute per series, unit, notation and venue: OHLC, quantity, priced quantity, Σ price × quantity, cash turnover, latest availability. |
| `series_minute` | Quotes and reports as published per series and minute, without replaced versions. |
| `feed_minute`, `feed_day` | Sums of `series_minute`, with distinct series. |
| `venue_day`, `currency_day` | A day's `trade_minute` rows summed per venue or currency, unit and notation, with how many bars give each optional sum (`quantity_bars` and the like), so a sum is absent exactly when none does. |

`pending` is false: it marks results waiting for an archive rebuild, which the
projector does not do. `instrument_day` is not written yet; it needs series
linked to instruments.

## Read for queries

`market_store::recent::Snapshot` reads the recent store for `market-query`, under the
`markets_read` role, in one read-only REPEATABLE READ transaction, so the heads and every row
read are of the same committed state. Its first statement locks `ingestion.heads` in ACCESS
SHARE mode, before the snapshot is taken: an eviction holding that row has then either
committed or not dropped anything, and it waits for open snapshots to end. A read of trade
reports or quotes of a range of batches that includes a batch up to the last one evicted
(`Snapshot::evicted`) fails with `ReadError::Evicted`: read those batches from the archive. `Snapshot::open(&mut client)?` starts it and
`close()` ends it. It reads the heads (B, the release head, included); the feed of each series;
and, for a range of batches (after one, up to another, so that a caller can read the batches up
to B from the archive), trade reports by series and time (execution or publication), every
report of given chains (feed and transaction id), and quotes by series and distribution time; for each file version and every version linked to it by reviews (refused
ones included) its availability and method, whether it is the first of its logical file with a
batch, and the reviews that name it; how many reviews count at a revision, to compare with
the serving tables' (`Heads::serving`); and the served trade minutes. It decides nothing: which versions count at a
knowledge cutoff is `market_engine::knowledge`'s rule. Reports are found through
`market.trade_lifecycle`, so a read as of a batch after Q finds nothing of that batch.

Migration 6 indexes `market.trade_lifecycle` by series and execution time for every status:
as of an earlier batch or a cutoff, a report may be effective that is no longer. It also
numbers reviews: inserting into `ingestion.replacements` takes the `ingestion.heads` row,
increments `reviewed` and gives the review that `sequence` (existing reviews are numbered in
order along their chains). A revision (batch, reviews) therefore names one state for good,
even when a later review counts from the same batch.

Reviews form one chain per logical file, from its first version with a batch: the trigger
refuses (`check_violation`) a review whose previous version is neither that first version nor
the replacement of an earlier review, and one whose replacement is already in the chain. A
review of a held version recorded before the review that releases it would let two versions
of the file count. Migration 6 refuses to run on existing reviews that break this, so they can
be corrected first.

## Releases of the archive

Migration 7 records the archive's releases for readers:

- `ingestion.releases` holds each release's first and last batch and id.
- `ingestion.release_files` holds each file's table, UTC day, object key, length and SHA-256,
  plus, for a late-events file, the first and last distribution time of its quotes.

`markets-archive` writes both (role `markets_publish`) in the transaction that moves B. Every
role may read them. Two triggers keep them whole:

- Releases follow one another from batch 1.
- B moves only to a recorded release.

`market_store::release` serves a reader of the archive (`market-archive`):

- It reads the manifest up to B.
- It locates trade reports in `market.trade_lifecycle`: by series and time, or by chain (feed
  and transaction id). Each location gives the batch, whether the report is late, the UTC day
  of its partition clock, the file version and the line. Eviction keeps this table.
- It rebuilds archived rows (`TRADE_COLUMNS`, `QUOTE_COLUMNS`) into events with the same
  decoding as the store's own rows (`projector::rows`, read through a `Columns` trait), adding
  each file's availability and header and each series key.

## Tests

From `rust/`, run `cargo test --locked -p market-store -- --nocapture` with
`MARKETS_TEST_DATABASE_URL` pointing to an empty, disposable TimescaleDB
server with administrative access. The migration and resolver suites roll back
their changes. The ledger suite needs committed transactions: it creates the
database `markets_ledger_test` (the projector suite, `markets_projector_test`),
and drops it and the four `markets_*` roles at the end. It refuses to start if those roles exist. An unset variable skips the
database tests. An empty value, a connection error or a migration failure fails
them.

To measure commit throughput, run
`cargo test --locked -p market-store --test ledger -- --ignored --nocapture throughput`.

## Resolve a feed row

Install [the reference schema](../../../sql/reference_data.sql) and apply the store migration.
The resolver login needs both `markets_ingest` and `ref_writer`. Supply the file version and
the `ref.source_record` for the feed row. Use a READ COMMITTED transaction with deferred
constraints. For example, given a connected client and a `market_core::resolution::Request` named
`row`:

```rust
use market_core::resolution::IdentifierResolver;
use market_store::resolver::RuleResolver;

let mut tx = client.transaction()?;
let decision = RuleResolver(&mut tx).resolve(&row)?;
tx.commit()?;
```

A call uses a savepoint. Treat its answer as pending until commit has checked the reference
guards. The caller supplies the trade day and the instant of reference knowledge. PostgreSQL
dates the new decision. This is a writer for ingestion, not a way to rewrite past beliefs.
A conflicting live link stays in place for explicit correction.

The provisional key belongs to `ref.event_series`. For an ISIN and MIC the resolver also
records the notation-specific `ref.series` key. The decision subject keeps both ids, file
and line, the clocks and the matched ids. An admitted line must match the MIC or its
operating MIC. Exact currencies take precedence. Only a documented feed convention can
settle a currency or notation mismatch. A link covers the trade day alone. Repeated matches
record a new row decision and reuse the day's link.

Missing, contradictory and ambiguous rows go to `ingestion.unresolved_identifiers`.
UPIs remain provisional because this reference schema has no UPI assignment rule.
A model can supply a proposal. A conflicting proposal is recorded as held, and an
agreeing proposal leaves a unique rule match to the rule. Ambiguity stays open for
review. A later successful resolution marks the work item resolved.

## Read coverage

Use `coverage::Reader` with `markets_read`. For a DMD feed,
`reader.feed_day(&feed, day, usage)?.coverage` gives the observed UTC session
and the gaps. The reader joins file versions to committed batches, excludes
versions without a parsed header and uses the DMD minute in the logical name.
Neither the receipt day of a backfill nor the timestamps of its events
determine file coverage. The v2 ledger has no separate indexed file minute,
so filtering names can scan a feed's file history.

For a [Prometheus scrape](../market-engine/README.md#prometheus-metrics),
take the scheduler sample once and read all feeds and heads under the same
snapshot. Given a connected client, a running scheduler, today's UTC
`market_ingest::FileDate` and the current `market_core::UtcNanos`:

```rust
use std::collections::BTreeMap;
use market_store::coverage::Reader;

let usage = scheduler.feed_usage();
let mut tx = client.build_transaction()
    .isolation_level(postgres::IsolationLevel::RepeatableRead)
    .read_only(true)
    .start()?;
let mut reader = Reader(&mut tx);
let mut feeds = BTreeMap::new();
for (feed, live) in usage {
    let sample = reader.feed_day(&feed, today, live)?;
    feeds.insert(feed, sample);
}
let body = market_engine::metrics::render(&mut reader, now, &feeds)?;
tx.commit()?;
```
