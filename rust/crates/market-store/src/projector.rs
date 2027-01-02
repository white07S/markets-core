//! The projector: applies committed batches, one at a time and in batch order, to the serving
//! tables, and advances the projection head **Q**.
//!
//! ```text
//! project_next ─ one transaction, one projector at a time (advisory lock)
//!   ├─ reviews due by Q: withdraw the replaced version, release its replacement
//!   ├─ Q + 1 ≤ I, else up to date
//!   ├─ the batch's events, rebuilt into domain values (held if an earlier version of
//!   │    their logical file has a batch)
//!   ├─ trade chains (echo-tid-chain v1) of the batch's and the withdrawn transaction ids
//!   │    → trade_lifecycle
//!   ├─ every minute whose effective trades changed → trade_minute, latest_trade;
//!   │    venue_day, currency_day by the bars replaced and written
//!   ├─ the batch's quotes too wide to measure → quote_rejections
//!   ├─ every minute with new or withdrawn quotes → quote_minute; latest_quote
//!   ├─ every series and minute counted in (as published) → series_minute, feed_minute;
//!   │    feed_day from its minutes and the series that joined or left it
//!   ├─ reviews due by Q + 1, as above
//!   └─ Q = Q + 1 and the reviews applied, conditional on those read
//! ```
//!
//! **Revision.** Applying a review changes the serving tables without moving Q. Beside Q the
//! heads keep `applied`, how many reviews the projector has applied: the reviews that count by a
//! batch are the first ones recorded (a review counts from the ingestion head at its insertion,
//! and is numbered under the same lock), and they are applied in that order, so the applied ones
//! are reviews 1 to `applied`. The tables are a function of batches 1..=Q and those reviews, and
//! (Q, applied) is their revision: the same pair names a `market_engine::knowledge::Revision`
//! whose answer the tables hold. Both move in the transaction that writes the tables, and each
//! [`Step`] says where they are, so a reader keys what it keeps on the pair, never on Q alone.
//!
//! **Work per batch.** Each step is a few set-based statements over all the keys the batch
//! touches (one read, one delete per UTC day changed, one insert), never a statement per key, and
//! nothing reads a whole day: minute rows are recomputed whole from their events, and day rows change by what
//! their minute rows lost and gained (see `days`). Reports projected before are read by their
//! lifecycle rows, one statement per UTC day they are kept on with that day's times, series and
//! file versions as values, so the work does not grow with the days kept.
//!
//! **Determinism.** Each changed minute row is recomputed whole from the events of batches up to
//! the one projected (never `batch_id > Q + 1`, even when the writer has committed more), and
//! chains are resolved in publication order over every report held. A day row is the stored row
//! changed by the batch's minute rows, so it equals the sums of the day's minute rows. The
//! serving tables at head Q are therefore a function of batches 1..=Q and of the reviewed
//! replacements that count by then, and replaying from empty gives the same rows.
//!
//! **Locks.** The projector writes only its own tables, and they keep no foreign keys to the
//! ledger's (migration 8): TimescaleDB copies a hypertable's keys onto each new chunk under a
//! SHARE ROW EXCLUSIVE lock on the referenced tables, which a commit in progress blocks while it
//! waits for the projector in turn. On the ledger's tables the projector takes nothing stronger
//! than ROW SHARE, which no commit waits for; its one wait on the ledger is the heads row at the
//! end, which a commit releases without waiting for anything the projector holds.
//!
//! **Replacements.** One version of a logical file counts at a time. A version committed after
//! another of its logical file is held (`market.uncounted_versions`) and counts nowhere until a
//! row of `ingestion.replacements` names it the replacement. The review counts from the
//! ingestion head at its insertion (`effective_batch`): the projector applies it at the next call
//! once Q has reached that batch, without waiting for another batch, under the review's own
//! feed. The replaced version is then withdrawn and the replacement released. A replay applies
//! the review right after that batch, so it changes the same rows with the same batch number.
//! Two edge cases, as `market_engine::knowledge` decides them too:
//!
//! - A review whose replacement was refused (recorded without a batch) withdraws the previous
//!   version and releases nothing: the reviewer said the previous version is wrong, and nothing
//!   readable replaces it. The file counts nothing until a later review replaces the refused
//!   version with one that was committed.
//! - A review of a version that does not count for its file (held and never released, or
//!   replaced already) is never applied: the store refuses it when it is recorded (migration 6).
//!
//! **Quotes too wide to measure.** A quote whose spread, mid or spread over a minute needs more
//! than 28 digits (`market_engine::bars::measurable`) is left out of the quote bars and recorded
//! in `market.quote_rejections` when its batch is projected; the projection goes on.
//!
//! **Recovery.** Nothing is kept in memory between batches: the state is the tables, committed
//! with Q in one transaction. A crash leaves Q at the last batch fully applied, and the next call
//! projects the batch after it. A failed batch is an error and Q stays put; the next call tries
//! the same batch again.
//!
//! **Compressed days.** The minute tables move a day's chunk to the columnstore once the day is
//! over (migration 2), and a batch may still change that day: a late row, a correction, a
//! review. The statements that delete minute rows therefore run once per UTC day the batch
//! changes, each naming that day's series and range of minutes as values (`series_id = ANY(..)`,
//! `minute BETWEEN ..`) beside the per-key join, so that TimescaleDB plans only that day's chunk
//! and decompresses only those series' segments within that range: a batch of the current day's
//! minutes touches no compressed chunk, and one that changes two days far apart decompresses
//! nothing of the days between them. TimescaleDB refuses a statement that decompresses more rows than
//! `timescaledb.max_tuples_decompressed_per_dml_transaction` (100 000 by default), a guard
//! against unbounded statements. The projector's statements are bounded by its batch as above,
//! and that decompression is the work a change to a past day needs, so the projector lifts the
//! limit for its own transaction instead of stopping at a size it cannot choose.
//!
//! **Evicted days.** Eviction (`markets-evict`, migration 9) drops the event rows of a UTC day
//! that a verified release holds; the serving rows, the lifecycle and the versions stay. A batch
//! that would recompute anything of an evicted day (a minute, a chain whose report is gone, a
//! withdrawn version's quotes, a latest quote found again) is refused with
//! [`ProjectError::Evicted`] rather than projected over rows the store no longer holds: the
//! projection stops there (visible as I − Q) until the day is restored from the archive
//! (`markets-evict --restore`, `market.restore_day`, migration 10), which puts its rows back and
//! marks its evictions restored; the same batch is then projected over the whole day.
//!
//! **Pending.** The summaries' `pending` flag marks results waiting on an archive rebuild; the
//! projector writes none, so it is false. Unresolved and orphan corrections are kept in
//! `market.trade_lifecycle` and excluded from every effective figure.

mod days;
pub(crate) mod rows;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use market_core::{
    BatchId, BookLevel, Decimal, IdError, Notation, OrderingKey, QuoteEvent, SeriesId, SourceRow, UtcNanos,
};
use market_engine::bars::{
    self, BarError, DAY_NS, Effective, MINUTE_NS, QuoteStatus, bar_time, day_of, minute_of,
};
use market_engine::knowledge::Revision;
use market_engine::lifecycle::{self, TradeStatus};
use postgres::types::ToSql;
use postgres::{Client, Row, Transaction};

use crate::numeric::Numeric;
use days::{Breakdowns, MinuteBar};
use rows::{HEADER, QUOTE, SeriesKeys, StoredTrade, TRADE, TRADE_BAR};

/// What one call did, with the revision the serving tables are at after it: Q, and the reviews
/// applied (the first `reviews` recorded). Both name the tables' state; a reader that keeps what
/// it read keys it on the revision, never on Q alone, which a review does not move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The batch after Q was applied, with the reviews that count by it; it is now Q.
    Projected(Revision),
    /// No batch to apply, but reviews that count by Q were applied.
    Reviewed(Revision),
    /// Q equals I and every review that counts by Q is applied: nothing to do. The revision,
    /// absent before the first batch.
    UpToDate(Option<Revision>),
}

/// Why a batch could not be projected. Q is unchanged.
#[derive(Debug)]
pub enum ProjectError {
    /// PostgreSQL refused an operation or the connection failed; retrying is safe.
    Database(postgres::Error),
    /// A stored row does not rebuild into a valid domain value: what was wrong.
    Stored(String),
    /// A bar's exact arithmetic does not fit.
    Bar(BarError),
    /// An id read from the store is outside its domain.
    Id(IdError),
    /// The projection head moved during the batch: another projector ran outside the lock.
    HeadMoved,
    /// The batch changes the UTC day starting here, whose event rows have been evicted.
    Evicted(UtcNanos),
}

impl From<postgres::Error> for ProjectError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl From<IdError> for ProjectError {
    fn from(error: IdError) -> Self {
        Self::Id(error)
    }
}

impl From<BarError> for ProjectError {
    fn from(error: BarError) -> Self {
        Self::Bar(error)
    }
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "projector: {error}"),
            Self::Stored(what) => write!(f, "projector: a stored {what} is invalid"),
            Self::Bar(error) => write!(f, "projector: {error}"),
            Self::Id(error) => write!(f, "projector: {error}"),
            Self::HeadMoved => f.write_str("projector: the projection head moved during the batch"),
            Self::Evicted(day) => write!(
                f,
                "projector: the batch changes the UTC day starting at {} ns since 1970, whose event rows were \
                 evicted; it cannot be recomputed until that day is restored (markets-evict --restore YYYY-MM-DD)",
                day.nanos()
            ),
        }
    }
}

impl std::error::Error for ProjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Bar(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Stored(_) | Self::HeadMoved | Self::Evicted(_) => None,
        }
    }
}

/// Applies the batch after Q, if one is committed, in one transaction of its own on `client`,
/// durably before it returns. Reviews of replacements that count by Q are applied first, so a
/// review needs no later batch to show.
///
/// # Errors
/// [`ProjectError`] leaves Q and every table as they were; a retry is safe.
pub fn project_next(client: &mut Client) -> Result<Step, ProjectError> {
    // READ COMMITTED, whatever the session's default: the advisory lock's statement would fix a
    // REPEATABLE READ snapshot before the heads are read, and an eviction committed while the
    // projector waited for them would stay unseen, its dropped rows silently missing.
    let mut tx = client
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::ReadCommitted)
        .start()?;
    tx.batch_execute(
        "SET LOCAL synchronous_commit = on;
         SET LOCAL timescaledb.max_tuples_decompressed_per_dml_transaction = 0;
         SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended('market-store:project', 0));",
    )?;
    let heads = tx.query_one("SELECT projected, ingested, applied FROM ingestion.heads", &[])?;
    let (projected, ingested, applied): (Option<i64>, Option<i64>, i64) =
        (heads.try_get(0)?, heads.try_get(1)?, heads.try_get(2)?);
    let next = projected
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(IdError::NotPositive(0))?;
    let head = projected.map(BatchId::new).transpose()?;
    let mut reviews = applied;
    if let Some(head) = head {
        reviews = apply_reviews(&mut tx, head, reviews)?;
    }
    if ingested.is_none_or(|ingested| next > ingested) {
        let step = match head {
            Some(head) if reviews != applied => {
                advance(&mut tx, (projected, applied), (head.get(), reviews))?;
                Step::Reviewed(revision(head, reviews)?)
            }
            Some(head) => Step::UpToDate(Some(revision(head, reviews)?)),
            None => Step::UpToDate(None),
        };
        tx.commit()?;
        return Ok(step);
    }
    let batch = BatchId::new(next)?;
    Projection::open(&mut tx, batch)?.run()?;
    reviews = apply_reviews(&mut tx, batch, reviews)?;
    tx.execute(
        "UPDATE ingestion.projection_work
            SET projected_ns = (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000
          WHERE batch_id = $1",
        &[&next],
    )?;
    advance(&mut tx, (projected, applied), (next, reviews))?;
    tx.commit()?;
    Ok(Step::Projected(revision(batch, reviews)?))
}

fn revision(batch: BatchId, reviews: i64) -> Result<Revision, ProjectError> {
    let reviews = u64::try_from(reviews).map_err(|_| ProjectError::Stored("review count".to_owned()))?;
    Ok(Revision { batch, reviews })
}

/// Moves the serving revision (Q, reviews applied) from the one read to `to`, conditional on the
/// one read. Q never passes I: the condition and the table's CHECK both refuse it.
fn advance(
    tx: &mut Transaction<'_>,
    (projected, applied): (Option<i64>, i64),
    (to_batch, to_reviews): (i64, i64),
) -> Result<(), ProjectError> {
    let moved = tx.execute(
        "UPDATE ingestion.heads SET projected = $1, applied = $3
          WHERE projected IS NOT DISTINCT FROM $2 AND applied = $4 AND ingested >= $1",
        &[&to_batch, &projected, &to_reviews, &applied],
    )?;
    if moved != 1 {
        return Err(ProjectError::HeadMoved);
    }
    Ok(())
}

/// Applies the reviews that count by `at` and are not applied yet, each under its own feed, with
/// `at` as the batch that changed what they change, in the order they were recorded
/// (`sequence`): the order they were first applied in, which a replay must repeat, since it
/// decides, for one, the scale a day's sums keep. `applied` reviews are applied already; returns
/// how many are after these.
///
/// A review names the version that counts for its file (the store refuses any other when it is
/// recorded, migration 6), or a refused version standing in its place. It withdraws that
/// version whatever its replacement: a replacement that was refused, and so has no batch,
/// releases nothing, and the file counts nothing until a later review replaces it in turn.
fn apply_reviews(tx: &mut Transaction<'_>, at: BatchId, applied: i64) -> Result<i64, ProjectError> {
    let due = tx.query(
        "SELECT r.previous_id, r.replacement_id, r.feed_id::text, r.sequence FROM ingestion.replacements r
          WHERE r.effective_batch <= $1
            AND NOT EXISTS (SELECT 1 FROM market.uncounted_versions u
                             WHERE u.file_version_id = r.previous_id AND u.reason = 'replaced')
          ORDER BY r.sequence",
        &[&at.get()],
    )?;
    let mut applied = applied;
    for review in due {
        let (previous, replacement, feed, sequence): (i64, i64, String, i64) = (
            review.try_get(0)?,
            review.try_get(1)?,
            review.try_get(2)?,
            review.try_get(3)?,
        );
        // The reviews that count by a batch are the first recorded: the next one is due.
        applied = applied
            .checked_add(1)
            .filter(|next| *next == sequence)
            .ok_or_else(|| ProjectError::Stored("review sequence".to_owned()))?;
        let evicted = Evicted::read(tx)?;
        let mut projection = Projection {
            tx: &mut *tx,
            batch: at,
            feed,
            version: previous,
            received: 0,
            keys: SeriesKeys::default(),
            evicted,
        };
        let mut changes = projection.withdraw(previous)?;
        let quotes = projection.release(replacement, &mut changes)?;
        projection.recompute(Vec::new(), &quotes, replacement, changes)?;
    }
    Ok(applied)
}

/// Applies every committed batch after Q, one transaction each, until Q reaches I, and every
/// review that counts by then. Returns Q.
///
/// # Errors
/// The first batch that fails; the batches before it stay applied.
pub fn project_pending(client: &mut Client) -> Result<Option<BatchId>, ProjectError> {
    loop {
        match project_next(client)? {
            Step::Projected(_) | Step::Reviewed(_) => {}
            Step::UpToDate(revision) => return Ok(revision.map(|revision| revision.batch)),
        }
    }
}

/// A report with a transaction id that no chain resolved: a defect, never a stored state.
fn unchained() -> ProjectError {
    ProjectError::Stored("trade chain".to_owned())
}

/// A (series, minute) whose bars must be recomputed.
type MinuteKey = (SeriesId, UtcNanos);

/// What a review changes besides the batch's own events, to be recomputed.
#[derive(Debug, Default)]
struct Changes {
    /// Versions withdrawn.
    withdrawn: Vec<i64>,
    /// Minutes of reports and quotes as published.
    counts: BTreeSet<MinuteKey>,
    /// Minutes where a report was or becomes effective.
    trade_minutes: BTreeSet<MinuteKey>,
    /// Minutes of quotes.
    quote_minutes: BTreeSet<MinuteKey>,
    /// Transaction ids whose chains resolve again.
    transactions: BTreeSet<String>,
}

/// Why a quote is in `market.quote_rejections`.
const UNMEASURABLE: &str = "spread, mid or spread time beyond 28 digits";

/// The stored status of a report of a held version.
const HELD: &str = "held";

/// The file versions that count nowhere: held until their review, or replaced.
const UNCOUNTED: &str = "SELECT file_version_id FROM market.uncounted_versions";

/// The quotes of the series `$1` distributed from `$4` to before `$5`, of batches up to `$3`,
/// without versions that count nowhere nor version `$6` (when not NULL): [`QUOTE`].
///
/// One scan of each event table for all the series, never one per series and minute: a
/// TimescaleDB scan started again for every key costs far more than the rows it finds. Meant as
/// a `MATERIALIZED` common table expression, so the planner cannot turn it into such a loop.
fn quotes_of_series() -> String {
    format!(
        "SELECT {QUOTE} FROM market.quote_events t
          WHERE t.series_id = ANY($1::bigint[]) AND t.batch_id <= $3
            AND t.chunk_time >= market.floor_micros($4) AND t.chunk_time < market.floor_micros($5)
            AND ($6::bigint IS NULL OR t.file_version_id <> $6) AND t.file_version_id NOT IN ({UNCOUNTED})
         UNION ALL
         SELECT {QUOTE} FROM market.late_events t
          WHERE t.stream = 'quote' AND t.series_id = ANY($1::bigint[]) AND t.batch_id <= $3
            AND t.distributed_ns >= $4 AND t.distributed_ns < $5
            AND ($6::bigint IS NULL OR t.file_version_id <> $6) AND t.file_version_id NOT IN ({UNCOUNTED})"
    )
}

fn plus(at: UtcNanos, span: i64) -> Result<i64, ProjectError> {
    at.nanos()
        .checked_add(span)
        .ok_or_else(|| ProjectError::Stored("time".to_owned()))
}

/// The instant `at` as the store keeps it, floored to the microsecond (`market.floor_micros`),
/// for a `timestamptz` parameter: computed here once rather than by that function for every row.
fn stored_time(at: UtcNanos) -> Result<SystemTime, ProjectError> {
    let micros = at.floor_to_micros();
    let span = Duration::from_micros(micros.unsigned_abs());
    if micros >= 0 {
        UNIX_EPOCH.checked_add(span)
    } else {
        UNIX_EPOCH.checked_sub(span)
    }
    .ok_or_else(|| ProjectError::Stored("time".to_owned()))
}

/// Where the event row of a trade report is kept: the UTC day of its chunk, and whether among
/// the late events or the trade reports.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Kept {
    day: UtcNanos,
    late: bool,
}

impl Kept {
    /// The event rows `t` of the keys `k` that [`EventRows::query`] passes as `$1` to `$10`. The
    /// times, series and file versions are also given as values beside the join, so that
    /// TimescaleDB plans only that day's chunk and decompresses only the segments they can be in:
    /// a join alone reads every event of every day kept.
    fn event_rows(self) -> String {
        let (table, stream) = if self.late {
            ("market.late_events", "AND t.stream = 'trade'")
        } else {
            ("market.trade_reports", "")
        };
        format!(
            "unnest($1::text[], $2::timestamptz[], $3::bigint[], $4::bigint[], $5::text[])
                 AS k(feed_id, chunk_time, file_version_id, line, status)
               JOIN {table} t ON t.feed_id = k.feed_id AND t.chunk_time = k.chunk_time
                AND t.file_version_id = k.file_version_id AND t.line = k.line {stream}
                AND t.chunk_time BETWEEN $6 AND $7 AND t.series_id = ANY($8::bigint[])
                AND t.file_version_id BETWEEN $9 AND $10"
        )
    }
}

/// The keys and statuses of reports kept in one place.
#[derive(Default)]
struct EventRows {
    feed: Vec<String>,
    at: Vec<SystemTime>,
    version: Vec<i64>,
    line: Vec<i64>,
    status: Vec<String>,
    series: BTreeSet<i64>,
}

impl EventRows {
    /// Runs `sql` over [`Kept::event_rows`] of these keys; `more` are its parameters from `$11`.
    fn query(
        &self,
        tx: &mut Transaction<'_>,
        sql: &str,
        more: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, ProjectError> {
        let (Some(first), Some(last), Some(lowest), Some(highest)) = (
            self.at.iter().min(),
            self.at.iter().max(),
            self.version.iter().min(),
            self.version.iter().max(),
        ) else {
            return Ok(Vec::new());
        };
        let series: Vec<i64> = self.series.iter().copied().collect();
        let keys: [&(dyn ToSql + Sync); 10] = [
            &self.feed,
            &self.at,
            &self.version,
            &self.line,
            &self.status,
            first,
            last,
            &series,
            lowest,
            highest,
        ];
        let params: Vec<&(dyn ToSql + Sync)> = keys.iter().chain(more).copied().collect();
        Ok(tx.query(sql, &params)?)
    }
}

/// The minute keys of one UTC day, and the first and last of those minutes as stored times.
struct DayKeys {
    series: Vec<i64>,
    starts: Vec<i64>,
    first: SystemTime,
    last: SystemTime,
}

/// `minutes` by UTC day, for a statement over minute rows that runs once per day with that day's
/// keys and bounds, so that it reaches only that day's chunk and, in it, the columnstore segments
/// of those series within that day's range of minutes (see "Compressed days").
fn by_day(minutes: &BTreeSet<MinuteKey>) -> Result<Vec<DayKeys>, ProjectError> {
    let mut days: BTreeMap<UtcNanos, (Vec<i64>, Vec<i64>)> = BTreeMap::new();
    for &(series, minute) in minutes {
        let (day_series, day_starts) = days.entry(day_of(minute)).or_default();
        day_series.push(series.get());
        day_starts.push(minute.nanos());
    }
    days.into_values()
        .map(|(series, starts)| {
            let bound = |at: Option<&i64>| {
                at.ok_or_else(|| ProjectError::Stored("empty day of minutes".to_owned()))
                    .and_then(|&at| stored_time(UtcNanos::from_nanos(at)))
            };
            let (first, last) = (bound(starts.iter().min())?, bound(starts.iter().max())?);
            Ok(DayKeys {
                series,
                starts,
                first,
                last,
            })
        })
        .collect()
}

/// [`stored_time`] of each instant in nanoseconds.
fn stored_times(nanos: &[i64]) -> Result<Vec<SystemTime>, ProjectError> {
    nanos
        .iter()
        .map(|&at| stored_time(UtcNanos::from_nanos(at)))
        .collect()
}

fn count(value: u64) -> Result<i64, ProjectError> {
    i64::try_from(value).map_err(|_| ProjectError::Bar(BarError::Count))
}

fn numeric(value: Option<Decimal>) -> Option<Numeric> {
    value.map(Numeric)
}

/// One batch being applied inside the caller's transaction.
struct Projection<'a, 'c> {
    tx: &'a mut Transaction<'c>,
    batch: BatchId,
    feed: String,
    /// The batch's file version (for a review, the version withdrawn).
    version: i64,
    received: i64,
    keys: SeriesKeys,
    /// What eviction has removed.
    evicted: Evicted,
}

/// What eviction has removed from the store (`ingestion.evictions`).
#[derive(Debug, Default)]
struct Evicted {
    /// The start of each UTC day whose event rows were evicted.
    days: BTreeSet<UtcNanos>,
    /// Late quotes are kept by their receipt, so an evicted day also removed quotes distributed
    /// on other days: for each late-events file of an evicted day, the day and the first and
    /// last distribution time of its quotes, as the release recorded them.
    late_quotes: Vec<(UtcNanos, i64, i64)>,
}

impl Evicted {
    fn read(tx: &mut Transaction<'_>) -> Result<Self, ProjectError> {
        let days = tx
            .query(
                "SELECT DISTINCT day::bigint * $1 FROM ingestion.evictions WHERE restored_ns IS NULL",
                &[&DAY_NS],
            )?
            .iter()
            .map(|row| Ok(UtcNanos::from_nanos(row.try_get(0)?)))
            .collect::<Result<_, ProjectError>>()?;
        let late_quotes = tx
            .query(
                "SELECT DISTINCT e.day::bigint * $1, f.quotes_first_ns, f.quotes_last_ns
                   FROM ingestion.evictions e
                   JOIN ingestion.release_files f
                     ON f.day = e.day AND f.table_name = 'late_events' AND f.last_batch <= e.through_batch
                  WHERE f.quotes_first_ns IS NOT NULL AND e.restored_ns IS NULL",
                &[&DAY_NS],
            )?
            .iter()
            .map(|row| {
                Ok((
                    UtcNanos::from_nanos(row.try_get(0)?),
                    row.try_get(1)?,
                    row.try_get(2)?,
                ))
            })
            .collect::<Result<_, ProjectError>>()?;
        Ok(Self { days, late_quotes })
    }

    fn is_empty(&self) -> bool {
        self.days.is_empty()
    }

    /// The evicted day that held rows of the minute starting at `minute`: its own day, or, for
    /// `quotes`, the day an evicted late quote distributed in it was received.
    fn holding(&self, minute: UtcNanos, quotes: bool) -> Option<UtcNanos> {
        let day = day_of(minute);
        if self.days.contains(&day) {
            return Some(day);
        }
        if !quotes {
            return None;
        }
        let end = minute.nanos().saturating_add(MINUTE_NS);
        self.late_quotes
            .iter()
            .find(|&&(_, first, last)| first < end && last >= minute.nanos())
            .map(|&(day, _, _)| day)
    }
}

impl<'a, 'c> Projection<'a, 'c> {
    fn open(tx: &'a mut Transaction<'c>, batch: BatchId) -> Result<Self, ProjectError> {
        let row = tx.query_one(
            "SELECT f.feed_id::text, f.received_ns, f.file_version_id
               FROM ingestion.batches b JOIN ingestion.file_versions f ON f.file_version_id = b.file_version_id
              WHERE b.batch_id = $1",
            &[&batch.get()],
        )?;
        let evicted = Evicted::read(tx)?;
        Ok(Self {
            tx,
            batch,
            feed: row.try_get(0)?,
            received: row.try_get(1)?,
            version: row.try_get(2)?,
            keys: SeriesKeys::default(),
            evicted,
        })
    }

    /// Refuses the batch if any minute starting at one of `minutes` held rows that were evicted;
    /// with `quotes`, late quotes distributed in it included.
    fn refuse_evicted(
        &self,
        minutes: impl IntoIterator<Item = UtcNanos>,
        quotes: bool,
    ) -> Result<(), ProjectError> {
        if self.evicted.is_empty() {
            return Ok(());
        }
        match minutes
            .into_iter()
            .find_map(|minute| self.evicted.holding(minute, quotes))
        {
            Some(day) => Err(ProjectError::Evicted(day)),
            None => Ok(()),
        }
    }

    /// Refuses the batch if `batch` (another version's, withdrawn or released) has events on an
    /// evicted day: its rows there cannot be found to be recomputed. Its affected ranges and its
    /// receipt (the late rows' day) bound them.
    fn refuse_evicted_batch(&mut self, batch: i64, received: i64) -> Result<(), ProjectError> {
        if self.evicted.is_empty() {
            return Ok(());
        }
        self.refuse_evicted([minute_of(UtcNanos::from_nanos(received))], false)?;
        let range = self.tx.query_one(
            "SELECT min(first_ns), max(last_ns) FROM ingestion.affected_ranges WHERE batch_id = $1",
            &[&batch],
        )?;
        if let (Some(first), Some(last)) = (
            range.try_get::<_, Option<i64>>(0)?,
            range.try_get::<_, Option<i64>>(1)?,
        ) {
            let (first, last) = (
                day_of(UtcNanos::from_nanos(first)),
                day_of(UtcNanos::from_nanos(last)),
            );
            if let Some(day) = self.evicted.days.range(first..=last).next() {
                return Err(ProjectError::Evicted(*day));
            }
        }
        Ok(())
    }

    fn run(mut self) -> Result<(), ProjectError> {
        let ranges = self.tx.query(
            "SELECT stream::text, min(first_ns), max(last_ns)
               FROM ingestion.affected_ranges WHERE batch_id = $1 GROUP BY stream",
            &[&self.batch.get()],
        )?;
        let mut trades = Vec::new();
        let mut quotes = Vec::new();
        for range in ranges {
            let (stream, first, last): (String, i64, i64) =
                (range.try_get(0)?, range.try_get(1)?, range.try_get(2)?);
            match stream.as_str() {
                "trade" => trades = self.batch_trades(first, last)?,
                "quote" => quotes = self.batch_quotes(first, last)?,
                _ => return Err(ProjectError::Stored("stream".to_owned())),
            }
        }
        self.reject_unmeasurable(&quotes)?;
        if self.held()? {
            return self.hold(&trades);
        }
        let version = self.version;
        self.recompute(trades, &quotes, version, Changes::default())
    }

    /// Records the batch's quotes that cannot be measured ([`bars::measurable`]): the quote bars
    /// leave them out. A replay finds them recorded.
    fn reject_unmeasurable(&mut self, quotes: &[(SeriesId, QuoteEvent)]) -> Result<(), ProjectError> {
        let (mut fv, mut line, mut series) = (Vec::new(), Vec::new(), Vec::new());
        for (id, quote) in quotes.iter().filter(|(_, quote)| !bars::measurable(quote)) {
            let source = quote.ordering_key().source;
            fv.push(source.file_version.get());
            line.push(i64::from(source.line.get()));
            series.push(id.get());
        }
        if fv.is_empty() {
            return Ok(());
        }
        self.tx.execute(
            "INSERT INTO market.quote_rejections (file_version_id, line, batch_id, series_id, reason)
             SELECT r.fv, r.line, $1, r.series, $2::text
               FROM unnest($3::bigint[], $4::bigint[], $5::bigint[]) AS r(fv, line, series)
             ON CONFLICT DO NOTHING",
            &[&self.batch.get(), &UNMEASURABLE, &fv, &line, &series],
        )?;
        Ok(())
    }

    /// Whether the batch's version comes after another version of its logical file with a batch:
    /// it then counts only once a review names it the replacement.
    fn held(&mut self) -> Result<bool, ProjectError> {
        Ok(self
            .tx
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM ingestion.file_versions me
                       JOIN ingestion.file_versions f
                         ON f.feed_id = me.feed_id AND f.logical_name = me.logical_name
                       JOIN ingestion.batches b ON b.file_version_id = f.file_version_id
                      WHERE me.file_version_id = $1 AND b.batch_id < $2)",
                &[&self.version, &self.batch.get()],
            )?
            .try_get(0)?)
    }

    /// Records a held version: its reports, all `held`, and the version among the uncounted.
    fn hold(&mut self, trades: &[StoredTrade]) -> Result<(), ProjectError> {
        self.tx.execute(
            "INSERT INTO market.uncounted_versions (file_version_id, reason, changed_batch)
             VALUES ($1, 'held', $2)",
            &[&self.version, &self.batch.get()],
        )?;
        self.record(trades, &BTreeMap::new(), &mut BTreeSet::new(), true)
    }

    /// Applies new reports and quotes (the batch's, or a released version's) and recomputes
    /// everything they and `changes` touch. `quotes` are every quote of file version
    /// `quotes_version`.
    fn recompute(
        &mut self,
        trades: Vec<StoredTrade>,
        quotes: &[(SeriesId, QuoteEvent)],
        quotes_version: i64,
        changes: Changes,
    ) -> Result<(), ProjectError> {
        let mut counts = changes.counts;
        counts.extend(
            quotes
                .iter()
                .map(|(series, quote)| (*series, minute_of(quote.ordering_key().at))),
        );
        counts.extend(
            trades
                .iter()
                .map(|trade| (trade.series, minute_of(trade.event.ordering_key().at))),
        );
        let mut minutes = self.lifecycles(trades, &changes.transactions)?;
        minutes.extend(changes.trade_minutes);
        // Counts and quote minutes read late quotes by distribution time; trade minutes read
        // the lifecycle, whose rows' days `projected_trades` checks.
        self.refuse_evicted(
            counts
                .iter()
                .chain(&changes.quote_minutes)
                .map(|&(_, minute)| minute),
            true,
        )?;
        self.refuse_evicted(minutes.iter().map(|&(_, minute)| minute), false)?;
        self.trade_minutes(&minutes)?;
        self.latest_trades(minutes.iter().map(|&(series, _)| series).collect())?;
        self.quotes(quotes, quotes_version, changes.quote_minutes, &changes.withdrawn)?;
        self.counts(&counts)?;
        Ok(())
    }

    /// Releases a held version a review names the replacement: its reports join their chains
    /// (resolved again with the rest) and its quotes are returned to be applied.
    fn release(
        &mut self,
        version: i64,
        changes: &mut Changes,
    ) -> Result<Vec<(SeriesId, QuoteEvent)>, ProjectError> {
        let released = self.tx.execute(
            "DELETE FROM market.uncounted_versions WHERE file_version_id = $1 AND reason = 'held'",
            &[&version],
        )?;
        if released == 0 {
            return Ok(Vec::new());
        }
        let reports = self.tx.query(
            "UPDATE market.trade_lifecycle
                SET status = CASE WHEN transaction_id IS NULL THEN 'effective' ELSE 'unresolved' END
                               ::market.trade_status,
                    changed_batch = $1
              WHERE file_version_id = $2 AND status = 'held'
             RETURNING series_id, at_ns, bar_ns, transaction_id::text",
            &[&self.batch.get(), &version],
        )?;
        for report in reports {
            let series = SeriesId::new(report.try_get(0)?)?;
            changes
                .counts
                .insert((series, minute_of(UtcNanos::from_nanos(report.try_get(1)?))));
            match report.try_get::<_, Option<String>>(3)? {
                Some(id) => {
                    changes.transactions.insert(id);
                }
                None => {
                    changes
                        .trade_minutes
                        .insert((series, minute_of(UtcNanos::from_nanos(report.try_get(2)?))));
                }
            }
        }
        let row = self.tx.query_one(
            "SELECT b.batch_id, f.received_ns FROM ingestion.batches b
               JOIN ingestion.file_versions f ON f.file_version_id = b.file_version_id
              WHERE b.file_version_id = $1",
            &[&version],
        )?;
        let (batch, received): (i64, i64) = (row.try_get(0)?, row.try_get(1)?);
        self.refuse_evicted_batch(batch, received)?;
        let range = self.tx.query_one(
            "SELECT min(first_ns), max(last_ns) FROM ingestion.affected_ranges
              WHERE batch_id = $1 AND stream = 'quote'",
            &[&batch],
        )?;
        match (
            range.try_get::<_, Option<i64>>(0)?,
            range.try_get::<_, Option<i64>>(1)?,
        ) {
            (Some(first), Some(last)) => self.quotes_of(batch, first, last, received),
            (_, _) => Ok(Vec::new()),
        }
    }

    /// Withdraws a version a review replaces: its reports leave their chains (status
    /// `replaced`), and what it counted in is returned to be recomputed without it.
    fn withdraw(&mut self, version: i64) -> Result<Changes, ProjectError> {
        let mut withdrawn = Changes::default();
        self.tx.execute(
            "INSERT INTO market.uncounted_versions (file_version_id, reason, changed_batch)
             VALUES ($1, 'replaced', $2)
             ON CONFLICT (file_version_id) DO UPDATE SET reason = 'replaced', changed_batch = $2",
            &[&version, &self.batch.get()],
        )?;
        let pending = self.tx.query(
            "SELECT b.batch_id, f.received_ns FROM ingestion.batches b
               JOIN ingestion.file_versions f ON f.file_version_id = b.file_version_id
              WHERE b.file_version_id = $1",
            &[&version],
        )?;
        for row in pending {
            let (batch, received): (i64, i64) = (row.try_get(0)?, row.try_get(1)?);
            self.refuse_evicted_batch(batch, received)?;
            withdrawn.withdrawn.push(version);
            let reports = self.tx.query(
                "WITH old AS (
                     SELECT file_version_id, line, status FROM market.trade_lifecycle
                      WHERE file_version_id = $2 AND status <> 'replaced' FOR UPDATE)
                 UPDATE market.trade_lifecycle l SET status = 'replaced', changed_batch = $1
                   FROM old WHERE l.file_version_id = old.file_version_id AND l.line = old.line
                 RETURNING l.series_id, l.at_ns, l.bar_ns, l.transaction_id::text, old.status = 'effective'",
                &[&self.batch.get(), &version],
            )?;
            for report in reports {
                let series = SeriesId::new(report.try_get(0)?)?;
                withdrawn
                    .counts
                    .insert((series, minute_of(UtcNanos::from_nanos(report.try_get(1)?))));
                if report.try_get::<_, bool>(4)? {
                    withdrawn
                        .trade_minutes
                        .insert((series, minute_of(UtcNanos::from_nanos(report.try_get(2)?))));
                }
                if let Some(id) = report.try_get::<_, Option<String>>(3)? {
                    withdrawn.transactions.insert(id);
                }
            }
            let quotes = self.tx.query(
                "SELECT t.series_id, t.distributed_ns FROM market.quote_events t
                   JOIN (SELECT min(first_ns) AS first, max(last_ns) AS last FROM ingestion.affected_ranges
                          WHERE batch_id = $2 AND stream = 'quote') r ON true
                  WHERE t.feed_id = $1::text AND t.batch_id = $2
                    AND t.chunk_time BETWEEN market.floor_micros(r.first) AND market.floor_micros(r.last)
                 UNION ALL
                 SELECT t.series_id, t.distributed_ns FROM market.late_events t
                  WHERE t.stream = 'quote' AND t.feed_id = $1::text AND t.batch_id = $2
                    AND t.chunk_time = market.floor_micros($3)",
                &[&self.feed, &batch, &received],
            )?;
            for quote in quotes {
                let key = (
                    SeriesId::new(quote.try_get(0)?)?,
                    minute_of(UtcNanos::from_nanos(quote.try_get(1)?)),
                );
                withdrawn.counts.insert(key);
                withdrawn.quote_minutes.insert(key);
            }
        }
        Ok(withdrawn)
    }

    fn decode_trades(&mut self, rows: &[Row]) -> Result<Vec<StoredTrade>, ProjectError> {
        let series = rows
            .iter()
            .map(|row| row.try_get(2))
            .collect::<Result<Vec<i64>, _>>()?;
        self.keys.load(self.tx, series)?;
        rows.iter().map(|row| rows::trade(row, &self.keys)).collect()
    }

    fn decode_quotes(&mut self, rows: &[Row]) -> Result<Vec<(SeriesId, QuoteEvent)>, ProjectError> {
        let series = rows
            .iter()
            .map(|row| row.try_get(2))
            .collect::<Result<Vec<i64>, _>>()?;
        self.keys.load(self.tx, series)?;
        rows.iter().map(|row| rows::quote(row, &self.keys)).collect()
    }

    /// The batch's trade reports, kept on time or late.
    fn batch_trades(&mut self, first: i64, last: i64) -> Result<Vec<StoredTrade>, ProjectError> {
        let sql = format!(
            "SELECT {TRADE}, false, f.available_ns, NULL::text, {HEADER} FROM market.trade_reports t
               JOIN ingestion.file_versions f ON f.file_version_id = t.file_version_id
              WHERE t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time BETWEEN market.floor_micros($3) AND market.floor_micros($4)
             UNION ALL
             SELECT {TRADE}, true, f.available_ns, NULL::text, {HEADER} FROM market.late_events t
               JOIN ingestion.file_versions f ON f.file_version_id = t.file_version_id
              WHERE t.stream = 'trade' AND t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time = market.floor_micros($5)"
        );
        let rows = self.tx.query(
            &sql,
            &[&self.feed, &self.batch.get(), &first, &last, &self.received],
        )?;
        self.decode_trades(&rows)
    }

    /// The lifecycle rows `l` that `from` joins and `filter` keeps, by where their event rows are.
    fn event_rows(
        &mut self,
        from: &str,
        filter: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<BTreeMap<Kept, EventRows>, ProjectError> {
        let rows = self.tx.query(
            &format!(
                "SELECT floor(extract(epoch FROM l.chunk_time) / 86400)::bigint * {DAY_NS}, l.late,
                        l.feed_id::text, l.chunk_time, l.file_version_id, l.line::bigint, l.status::text,
                        l.series_id
                   FROM {from} WHERE {filter}"
            ),
            params,
        )?;
        let mut kept: BTreeMap<Kept, EventRows> = BTreeMap::new();
        for row in &rows {
            let place = Kept {
                day: UtcNanos::from_nanos(row.try_get(0)?),
                late: row.try_get(1)?,
            };
            let keys = kept.entry(place).or_default();
            keys.feed.push(row.try_get(2)?);
            keys.at.push(row.try_get(3)?);
            keys.version.push(row.try_get(4)?);
            keys.line.push(row.try_get(5)?);
            keys.status.push(row.try_get(6)?);
            keys.series.insert(row.try_get(7)?);
        }
        Ok(kept)
    }

    /// Projected reports of the lifecycle rows `l` that `from` joins and `filter` keeps, with
    /// their status.
    fn projected_trades(
        &mut self,
        from: &str,
        filter: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<StoredTrade>, ProjectError> {
        let mut trades = Vec::new();
        for (place, keys) in self.event_rows(from, filter, params)? {
            let found = keys.query(
                self.tx,
                &format!(
                    "SELECT {TRADE}, {late}, f.available_ns, k.status, {HEADER} FROM {rows}
                       JOIN ingestion.file_versions f ON f.file_version_id = k.file_version_id",
                    late = place.late,
                    rows = place.event_rows(),
                ),
                &[],
            )?;
            // A lifecycle row whose event row is gone: its day was evicted.
            if found.len() < keys.line.len() && !self.evicted.is_empty() {
                return Err(ProjectError::Evicted(place.day));
            }
            trades.extend(self.decode_trades(&found)?);
        }
        Ok(trades)
    }

    /// The batch's quotes, kept on time or late.
    fn batch_quotes(&mut self, first: i64, last: i64) -> Result<Vec<(SeriesId, QuoteEvent)>, ProjectError> {
        let (batch, received) = (self.batch.get(), self.received);
        self.quotes_of(batch, first, last, received)
    }

    /// The quotes of `batch`, whose events lie between `first` and `last` and whose file was
    /// received at `received`.
    fn quotes_of(
        &mut self,
        batch: i64,
        first: i64,
        last: i64,
        received: i64,
    ) -> Result<Vec<(SeriesId, QuoteEvent)>, ProjectError> {
        let sql = format!(
            "SELECT {QUOTE} FROM market.quote_events t
              WHERE t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time BETWEEN market.floor_micros($3) AND market.floor_micros($4)
             UNION ALL
             SELECT {QUOTE} FROM market.late_events t
              WHERE t.stream = 'quote' AND t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time = market.floor_micros($5)"
        );
        let rows = self
            .tx
            .query(&sql, &[&self.feed, &batch, &first, &last, &received])?;
        self.decode_quotes(&rows)
    }

    /// Counts as published per series and minute, recomputed from the events of batches up to this
    /// one without withdrawn versions, then the feed's minutes, and its days by the series and
    /// minutes that changed.
    fn counts(&mut self, keys: &BTreeSet<MinuteKey>) -> Result<(), ProjectError> {
        if keys.is_empty() {
            return Ok(());
        }
        let series: Vec<i64> = keys.iter().map(|(series, _)| series.get()).collect();
        let starts: Vec<i64> = keys.iter().map(|(_, minute)| minute.nanos()).collect();
        let (feed, batch) = (self.feed.clone(), self.batch.get());
        let replaced = UNCOUNTED;
        let (Some(first), Some(last)) = (starts.iter().min(), starts.iter().max()) else {
            return Ok(());
        };
        // One scan of each event table for all the keys (see `quotes_of_series`).
        let counted = self.tx.query(
            &format!(
                "WITH k AS (SELECT * FROM unnest($2::bigint[], $3::bigint[]) AS k(series, minute)),
                 q AS MATERIALIZED (
                     SELECT t.series_id, t.distributed_ns, t.file_version_id FROM market.quote_events t
                      WHERE t.series_id = ANY($2::bigint[]) AND t.batch_id <= $1
                        AND t.chunk_time >= market.floor_micros($4) AND t.chunk_time < market.floor_micros($5)
                     UNION ALL
                     SELECT t.series_id, t.distributed_ns, t.file_version_id FROM market.late_events t
                      WHERE t.stream = 'quote' AND t.series_id = ANY($2::bigint[]) AND t.batch_id <= $1
                        AND t.distributed_ns >= $4 AND t.distributed_ns < $5),
                 e AS (
                     SELECT k.series, k.minute, q.file_version_id, true AS quote
                       FROM k JOIN q ON q.series_id = k.series
                        AND q.distributed_ns >= k.minute AND q.distributed_ns < k.minute + {MINUTE_NS}
                     UNION ALL
                     SELECT k.series, k.minute, l.file_version_id, false
                       FROM k JOIN market.trade_lifecycle l ON l.series_id = k.series
                        AND l.status NOT IN ('replaced', 'held')
                        AND l.at_ns >= k.minute AND l.at_ns < k.minute + {MINUTE_NS})
                 SELECT e.series, e.minute, count(*) FILTER (WHERE e.quote), count(*) FILTER (WHERE NOT e.quote),
                        max(f.available_ns)
                   FROM e JOIN ingestion.file_versions f ON f.file_version_id = e.file_version_id
                  WHERE e.file_version_id NOT IN ({replaced})
                  GROUP BY e.series, e.minute"
            ),
            &[&batch, &series, &starts, first, &plus(UtcNanos::from_nanos(*last), MINUTE_NS)?],
        )?;
        let mut new = Counted::default();
        for row in &counted {
            new.series.push(row.try_get(0)?);
            new.minute.push(row.try_get(1)?);
            new.quotes.push(row.try_get(2)?);
            new.reports.push(row.try_get(3)?);
            new.available.push(row.try_get(4)?);
        }
        let old = self.tx.query(
            "DELETE FROM serving_v2.series_minute s
              USING unnest($1::bigint[], $2::bigint[], $3::timestamptz[]) AS k(series, minute, at)
              WHERE s.series_id = k.series AND s.minute = k.at
             RETURNING k.series, k.minute",
            &[&series, &starts, &stored_times(&starts)?],
        )?;
        // Whether each series counts in each day in its touched minutes, before and after.
        let mut presence: BTreeMap<(UtcNanos, i64), (bool, bool)> = BTreeMap::new();
        for row in &old {
            let day = day_of(UtcNanos::from_nanos(row.try_get(1)?));
            presence.entry((day, row.try_get(0)?)).or_default().0 = true;
        }
        for (series, minute) in new.series.iter().zip(&new.minute) {
            let day = day_of(UtcNanos::from_nanos(*minute));
            presence.entry((day, *series)).or_default().1 = true;
        }
        let changed: Vec<(UtcNanos, i64, bool)> = presence
            .iter()
            .filter(|(_, (old, new))| old != new)
            .map(|(&(day, series), &(_, new))| (day, series, new))
            .collect();
        let elsewhere = self.counted_elsewhere(&changed)?;
        let mut joined: BTreeMap<UtcNanos, i64> =
            keys.iter().map(|&(_, minute)| (day_of(minute), 0)).collect();
        for ((day, _, joins), kept) in changed.iter().zip(elsewhere) {
            if kept {
                continue;
            }
            let delta = joined.entry(*day).or_default();
            *delta = if *joins {
                delta.checked_add(1)
            } else {
                delta.checked_sub(1)
            }
            .ok_or_else(|| ProjectError::Stored("feed day series".to_owned()))?;
        }
        if !new.series.is_empty() {
            self.tx.execute(
                "INSERT INTO serving_v2.series_minute
                     (series_id, feed_id, minute, batch_id, quotes, reports, last_available_ns)
                 SELECT r.series, $1::text, r.minute, $2, r.quotes, r.reports, r.available
                   FROM unnest($3::bigint[], $4::timestamptz[], $5::bigint[], $6::bigint[], $7::bigint[])
                        AS r(series, minute, quotes, reports, available)",
                &[
                    &feed,
                    &batch,
                    &new.series,
                    &stored_times(&new.minute)?,
                    &new.quotes,
                    &new.reports,
                    &new.available,
                ],
            )?;
        }
        let minutes: Vec<i64> = starts
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.tx.execute(
            "DELETE FROM serving_v2.feed_minute
              WHERE feed_id = $1::text AND minute IN (SELECT market.floor_micros(m) FROM unnest($2::bigint[]) AS m)",
            &[&feed, &minutes],
        )?;
        self.tx.execute(
            "INSERT INTO serving_v2.feed_minute
                 (feed_id, batch_id, last_available_ns, pending, quotes, reports, series_count, minute)
             SELECT $1::text, $2, max(s.last_available_ns), false, sum(s.quotes), sum(s.reports), count(*), s.minute
               FROM serving_v2.series_minute s
              WHERE s.feed_id = $1::text
                AND s.minute IN (SELECT market.floor_micros(m) FROM unnest($3::bigint[]) AS m)
              GROUP BY s.minute",
            &[&feed, &batch, &minutes],
        )?;
        for (day, delta) in joined {
            self.feed_day(day, delta)?;
        }
        Ok(())
    }

    /// For each (day, series), whether the series has a count in another minute of that day.
    fn counted_elsewhere(&mut self, probes: &[(UtcNanos, i64, bool)]) -> Result<Vec<bool>, ProjectError> {
        if probes.is_empty() {
            return Ok(Vec::new());
        }
        let mut series = Vec::new();
        let mut from = Vec::new();
        let mut to = Vec::new();
        for (day, id, _) in probes {
            series.push(*id);
            from.push(stored_time(*day)?);
            to.push(stored_time(UtcNanos::from_nanos(plus(*day, DAY_NS)?))?);
        }
        let found = self.tx.query(
            "SELECT k.n FROM unnest($1::bigint[], $2::timestamptz[], $3::timestamptz[])
                 WITH ORDINALITY AS k(series, from_at, to_at, n)
              WHERE EXISTS (SELECT 1 FROM serving_v2.series_minute s
                             WHERE s.series_id = k.series AND s.minute >= k.from_at AND s.minute < k.to_at)",
            &[&series, &from, &to],
        )?;
        let found: BTreeSet<i64> = found.iter().map(|row| row.try_get(0)).collect::<Result<_, _>>()?;
        Ok((1_i64..).take(probes.len()).map(|n| found.contains(&n)).collect())
    }

    /// A feed's day: the sums of its minutes, and its series as before plus those that joined
    /// less those that left.
    fn feed_day(&mut self, day: UtcNanos, joined: i64) -> Result<(), ProjectError> {
        let feed = self.feed.clone();
        let day_sql = "(market.floor_micros($2) AT TIME ZONE 'UTC')::date";
        let before: i64 = self
            .tx
            .query_opt(
                &format!("SELECT series_count FROM serving_v2.feed_day WHERE feed_id = $1::text AND day = {day_sql}"),
                &[&feed, &day.nanos()],
            )?
            .map(|row| row.try_get(0))
            .transpose()?
            .unwrap_or(0);
        let series = before
            .checked_add(joined)
            .filter(|series| *series >= 0)
            .ok_or_else(|| ProjectError::Stored("feed day series".to_owned()))?;
        self.tx.execute(
            &format!("DELETE FROM serving_v2.feed_day WHERE feed_id = $1::text AND day = {day_sql}"),
            &[&feed, &day.nanos()],
        )?;
        let written = self.tx.execute(
            &format!(
                "INSERT INTO serving_v2.feed_day
                     (feed_id, batch_id, last_available_ns, pending, quotes, reports, series_count, day)
                 SELECT $1::text, $3, max(m.last_available_ns), false, sum(m.quotes), sum(m.reports), $5,
                        {day_sql}
                   FROM serving_v2.feed_minute m
                  WHERE m.feed_id = $1::text
                    AND m.minute >= market.floor_micros($2) AND m.minute < market.floor_micros($4)
                 HAVING count(*) > 0"
            ),
            &[
                &feed,
                &day.nanos(),
                &self.batch.get(),
                &plus(day, DAY_NS)?,
                &series,
            ],
        )?;
        // A day with minutes has series, and one without has none.
        if (written == 1) != (series > 0) {
            return Err(ProjectError::Stored("feed day series".to_owned()));
        }
        Ok(())
    }
    /// Records the batch's reports in their chains, resolves every chain they or the withdrawn
    /// reports touch again, and returns the minutes whose effective trades changed.
    fn lifecycles(
        &mut self,
        trades: Vec<StoredTrade>,
        withdrawn: &BTreeSet<String>,
    ) -> Result<BTreeSet<MinuteKey>, ProjectError> {
        let ids: Vec<String> = trades
            .iter()
            .filter_map(|trade| trade.event.fields().transaction_id.as_ref())
            .map(|id| id.as_str().to_owned())
            .chain(withdrawn.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let held = if ids.is_empty() {
            Vec::new()
        } else {
            let feed = self.feed.clone();
            self.projected_trades(
                "market.trade_lifecycle l",
                "l.feed_id = $1::text AND l.transaction_id = ANY($2::text[])
                 AND l.status NOT IN ('replaced', 'held')",
                &[&feed, &ids],
            )?
        };
        // Every chain touched: the reports held and the batch's, in one list each.
        let mut chains: BTreeMap<&str, Vec<&StoredTrade>> = BTreeMap::new();
        for trade in held.iter().chain(&trades) {
            if let Some(id) = &trade.event.fields().transaction_id {
                chains.entry(id.as_str()).or_default().push(trade);
            }
        }
        let mut decided: BTreeMap<SourceRow, TradeStatus> = BTreeMap::new();
        for chain in chains.values() {
            let reports: Vec<_> = chain.iter().map(|trade| &trade.event).collect();
            for (trade, status) in chain.iter().zip(lifecycle::resolve(&reports)) {
                decided.insert(trade.event.fields().source, status);
            }
        }
        let mut minutes = BTreeSet::new();
        let mut changed: (Vec<i64>, Vec<i64>, Vec<&str>) = Default::default();
        for trade in &held {
            let source = trade.event.fields().source;
            let status = decided.get(&source).copied().ok_or_else(unchained)?;
            if trade.status != Some(status) {
                changed.0.push(source.file_version.get());
                changed.1.push(i64::from(source.line.get()));
                changed.2.push(status.code());
                if trade.status == Some(TradeStatus::Effective) || status == TradeStatus::Effective {
                    minutes.insert((trade.series, minute_of(bar_time(&trade.event))));
                }
            }
        }
        if !changed.0.is_empty() {
            self.tx.execute(
                "UPDATE market.trade_lifecycle l SET status = c.status::market.trade_status, changed_batch = $1
                   FROM unnest($2::bigint[], $3::bigint[], $4::text[]) AS c(fv, line, status)
                  WHERE l.file_version_id = c.fv AND l.line = c.line",
                &[&self.batch.get(), &changed.0, &changed.1, &changed.2],
            )?;
        }
        self.record(&trades, &decided, &mut minutes, false)?;
        Ok(minutes)
    }

    /// Inserts the batch's reports into `market.trade_lifecycle` with their statuses.
    fn record(
        &mut self,
        trades: &[StoredTrade],
        decided: &BTreeMap<SourceRow, TradeStatus>,
        minutes: &mut BTreeSet<MinuteKey>,
        held: bool,
    ) -> Result<(), ProjectError> {
        if trades.is_empty() {
            return Ok(());
        }
        #[derive(Default)]
        struct Columns<'t> {
            fv: Vec<i64>,
            line: Vec<i64>,
            series: Vec<i64>,
            late: Vec<bool>,
            chunk: Vec<SystemTime>,
            at: Vec<i64>,
            sequence: Vec<Option<String>>,
            bar: Vec<i64>,
            transaction: Vec<Option<&'t str>>,
            status: Vec<&'static str>,
        }
        let mut c = Columns::default();
        for trade in trades {
            let fields = trade.event.fields();
            let key = trade.event.ordering_key();
            // A held report is in no chain: its status is not the rule's.
            let status = match (&fields.transaction_id, held) {
                (_, true) => HELD,
                (None, false) => TradeStatus::Effective.code(),
                (Some(_), false) => decided.get(&fields.source).copied().ok_or_else(unchained)?.code(),
            };
            let at = bar_time(&trade.event);
            if status == TradeStatus::Effective.code() {
                minutes.insert((trade.series, minute_of(at)));
            }
            c.fv.push(fields.source.file_version.get());
            c.line.push(i64::from(fields.source.line.get()));
            c.series.push(trade.series.get());
            c.late.push(trade.late);
            // Where the event row is kept: its time, or for a late row its receipt.
            c.chunk.push(stored_time(if trade.late {
                UtcNanos::from_nanos(trade.received)
            } else {
                key.at
            })?);
            c.at.push(key.at.nanos());
            c.sequence.push(key.sequence.map(|value| value.get().to_string()));
            c.bar.push(at.nanos());
            c.transaction
                .push(fields.transaction_id.as_ref().map(|id| id.as_str()));
            c.status.push(status);
        }
        let version = i32::from(lifecycle::RULE_VERSION);
        self.tx.execute(
            "INSERT INTO market.trade_lifecycle (file_version_id, line, batch_id, feed_id, series_id, late,
                 chunk_time, at_ns, source_sequence, bar_ns, transaction_id, status, rule_name, rule_version,
                 changed_batch)
             SELECT r.fv, r.line, $1, $2::text, r.series, r.late,
                    r.chunk, r.at, r.seq::numeric,
                    r.bar, r.tid, r.status::market.trade_status,
                    CASE WHEN r.tid IS NOT NULL THEN $3::text END,
                    CASE WHEN r.tid IS NOT NULL THEN $4::integer END, $1
               FROM unnest($5::bigint[], $6::bigint[], $7::bigint[], $8::boolean[], $9::timestamptz[],
                           $10::bigint[], $11::text[], $12::bigint[], $13::text[], $14::text[])
                    AS r(fv, line, series, late, chunk, at, seq, bar, tid, status)",
            &[
                &self.batch.get(),
                &self.feed,
                &lifecycle::RULE_NAME,
                &version,
                &c.fv,
                &c.line,
                &c.series,
                &c.late,
                &c.chunk,
                &c.at,
                &c.sequence,
                &c.bar,
                &c.transaction,
                &c.status,
            ],
        )?;
        Ok(())
    }

    /// Recomputes the trade bars of every minute in `minutes` from its effective reports, and
    /// the day breakdowns by the bars replaced and written: one read and one insert for all the
    /// minutes, and one delete per UTC day among them.
    fn trade_minutes(&mut self, minutes: &BTreeSet<MinuteKey>) -> Result<(), ProjectError> {
        if minutes.is_empty() {
            return Ok(());
        }
        let series: Vec<i64> = minutes.iter().map(|(series, _)| series.get()).collect();
        let starts: Vec<i64> = minutes.iter().map(|(_, minute)| minute.nanos()).collect();
        let effective = self.projected_trades(
            &format!(
                "unnest($1::bigint[], $2::bigint[]) AS k(series, minute)
                 JOIN market.trade_lifecycle l ON l.series_id = k.series AND l.status = 'effective'
                  AND l.bar_ns >= k.minute AND l.bar_ns < k.minute + {MINUTE_NS}"
            ),
            "true",
            &[&series, &starts],
        )?;
        let mut by_minute: BTreeMap<MinuteKey, Vec<Effective<'_>>> = BTreeMap::new();
        for trade in &effective {
            by_minute
                .entry((trade.series, minute_of(bar_time(&trade.event))))
                .or_default()
                .push(Effective {
                    report: &trade.event,
                    available: trade.available,
                });
        }
        let mut new = Vec::new();
        for &(series, minute) in minutes {
            let inputs = by_minute.get(&(series, minute)).map_or(&[][..], Vec::as_slice);
            for (key, bar) in bars::trade_bars(minute, inputs)? {
                new.push(MinuteBar {
                    series,
                    minute,
                    key,
                    bar,
                });
            }
        }
        let mut old = Vec::new();
        for day in by_day(minutes)? {
            let deleted = self.tx.query(
                &format!(
                    "DELETE FROM serving_v2.trade_minute m
                      USING unnest($1::bigint[], $2::bigint[], $3::timestamptz[]) AS k(series, minute, at)
                      WHERE m.series_id = k.series AND m.minute = k.at
                        AND m.series_id = ANY($1) AND m.minute BETWEEN $4 AND $5
                     RETURNING {TRADE_BAR}, k.minute"
                ),
                &[
                    &day.series,
                    &day.starts,
                    &stored_times(&day.starts)?,
                    &day.first,
                    &day.last,
                ],
            )?;
            for row in &deleted {
                let (series, key, bar) = rows::trade_bar(row)?;
                old.push(MinuteBar {
                    series,
                    minute: UtcNanos::from_nanos(row.try_get(18)?),
                    key,
                    bar,
                });
            }
        }
        let breakdowns = Breakdowns::prepare(self.tx, &old, &new)?;
        self.insert_trade_bars(&new)?;
        breakdowns.apply(self.tx, &self.feed, self.batch.get())?;
        let days = minutes.iter().map(|&(_, minute)| day_of(minute)).collect();
        days::stamp(self.tx, &self.feed, self.batch.get(), &days)
    }

    fn insert_trade_bars(&mut self, bars: &[MinuteBar]) -> Result<(), ProjectError> {
        if bars.is_empty() {
            return Ok(());
        }
        let mut c = TradeBars::default();
        for MinuteBar {
            series,
            minute,
            key,
            bar,
        } in bars
        {
            let price =
                |pick: fn(&bars::Range) -> Decimal| bar.prices.as_ref().map(|range| pick(range).to_string());
            let text = |value: Option<Decimal>| value.map(|value| value.to_string());
            c.minute.push(stored_time(*minute)?);
            c.series.push(series.get());
            c.unit.push(key.unit.code().to_owned());
            c.notation.push(key.notation.map(Notation::code));
            c.first.push(bar.first.nanos());
            c.last.push(bar.last.nanos());
            c.open.push(price(|range| range.open));
            c.high.push(price(|range| range.high));
            c.low.push(price(|range| range.low));
            c.close.push(price(|range| range.close));
            c.mic.push(key.venue.as_ref().map(|mic| mic.as_str().to_owned()));
            c.reports.push(count(bar.reports)?);
            c.priced_first.push(bar.prices.map(|range| range.first.nanos()));
            c.priced_last.push(bar.prices.map(|range| range.last.nanos()));
            c.quantity.push(text(bar.quantity));
            c.priced_quantity.push(text(bar.priced_quantity));
            c.price_quantity.push(text(bar.price_quantity));
            c.cash_turnover.push(text(bar.cash_turnover));
            c.available.push(bar.last_available.nanos());
        }
        self.tx.execute(
            "INSERT INTO serving_v2.trade_minute (minute, series_id, unit, notation, batch_id, first_ns, last_ns,
                 open, high, low, close, execution_mic, reports, priced_first_ns, priced_last_ns,
                 quantity, priced_quantity, price_quantity, cash_turnover, last_available_ns)
             SELECT r.minute, r.series, r.unit, r.notation::market.notation, $1, r.first,
                    r.last, r.open::numeric, r.high::numeric, r.low::numeric, r.close::numeric, r.mic, r.reports,
                    r.priced_first, r.priced_last, r.quantity::numeric, r.priced_quantity::numeric,
                    r.price_quantity::numeric, r.cash_turnover::numeric, r.available
               FROM unnest($2::timestamptz[], $3::bigint[], $4::text[], $5::text[], $6::bigint[], $7::bigint[],
                           $8::text[], $9::text[], $10::text[], $11::text[], $12::text[], $13::bigint[],
                           $14::bigint[], $15::bigint[], $16::text[], $17::text[], $18::text[], $19::text[],
                           $20::bigint[])
                    AS r(minute, series, unit, notation, first, last, open, high, low, close, mic, reports,
                         priced_first, priced_last, quantity, priced_quantity, price_quantity, cash_turnover,
                         available)",
            &[
                &self.batch.get(),
                &c.minute,
                &c.series,
                &c.unit,
                &c.notation,
                &c.first,
                &c.last,
                &c.open,
                &c.high,
                &c.low,
                &c.close,
                &c.mic,
                &c.reports,
                &c.priced_first,
                &c.priced_last,
                &c.quantity,
                &c.priced_quantity,
                &c.price_quantity,
                &c.cash_turnover,
                &c.available,
            ],
        )?;
        Ok(())
    }

    /// The latest effective report of each series, by publication order, copied from its stored
    /// row; a series without one has none. One statement for all the series whose reports are
    /// kept in one place.
    fn latest_trades(&mut self, series: BTreeSet<SeriesId>) -> Result<(), ProjectError> {
        if series.is_empty() {
            return Ok(());
        }
        let ids: Vec<i64> = series.iter().map(|series| series.get()).collect();
        let columns = "published_ns, executed_ns, execution_mic, lifecycle, transaction_id, flags, price,
                       price_unit, notation, missing_price, quantity, notional, notional_currency";
        let reported =
            "t.published_ns, t.executed_ns, t.execution_mic, t.lifecycle, t.transaction_id, t.flags,
                        t.price, t.price_unit, t.notation, t.missing_price, t.quantity, t.notional,
                        t.notional_currency";
        let latest = self.event_rows(
            "unnest($1::bigint[]) AS k(series) CROSS JOIN LATERAL (
                 SELECT * FROM market.trade_lifecycle
                  WHERE series_id = k.series AND status = 'effective'
                  ORDER BY at_ns DESC, source_sequence DESC NULLS LAST, file_version_id DESC, line DESC
                  LIMIT 1) l",
            "true",
            &[&ids],
        )?;
        for (place, keys) in latest {
            keys.query(
                self.tx,
                &format!(
                    "INSERT INTO serving_v2.latest_trade
                         (series_id, batch_id, file_version_id, line, status, {columns})
                     SELECT t.series_id, $11::bigint, t.file_version_id, t.line, k.status, {reported}
                       FROM {}
                     ON CONFLICT (series_id) DO UPDATE SET
                         (batch_id, file_version_id, line, status, {columns}) =
                         (EXCLUDED.batch_id, EXCLUDED.file_version_id, EXCLUDED.line, EXCLUDED.status,
                          EXCLUDED.published_ns, EXCLUDED.executed_ns, EXCLUDED.execution_mic,
                          EXCLUDED.lifecycle, EXCLUDED.transaction_id, EXCLUDED.flags, EXCLUDED.price,
                          EXCLUDED.price_unit, EXCLUDED.notation, EXCLUDED.missing_price, EXCLUDED.quantity,
                          EXCLUDED.notional, EXCLUDED.notional_currency)
                     WHERE (latest_trade.file_version_id, latest_trade.line)
                           IS DISTINCT FROM (EXCLUDED.file_version_id, EXCLUDED.line)",
                    place.event_rows()
                ),
                &[&self.batch.get()],
            )?;
        }
        self.tx.execute(
            "DELETE FROM serving_v2.latest_trade d
              WHERE d.series_id = ANY($1::bigint[])
                AND NOT EXISTS (SELECT 1 FROM market.trade_lifecycle l
                                 WHERE l.series_id = d.series_id AND l.status = 'effective')",
            &[&ids],
        )?;
        Ok(())
    }
    /// The latest quote of each series, and every minute the batch's quotes fall in. `quotes`
    /// are every quote of file version `version`.
    fn quotes(
        &mut self,
        quotes: &[(SeriesId, QuoteEvent)],
        version: i64,
        mut minutes: BTreeSet<MinuteKey>,
        withdrawn: &[i64],
    ) -> Result<(), ProjectError> {
        if !withdrawn.is_empty() {
            let stale = self.tx.query(
                "SELECT series_id FROM serving_v2.latest_quote WHERE file_version_id = ANY($1::bigint[])",
                &[&withdrawn],
            )?;
            for row in stale {
                self.refresh_latest_quote(SeriesId::new(row.try_get(0)?)?)?;
            }
        }
        let mut latest: BTreeMap<SeriesId, &QuoteEvent> = BTreeMap::new();
        for (series, quote) in quotes {
            minutes.insert((*series, minute_of(quote.ordering_key().at)));
            match latest.get(series) {
                Some(held) if held.ordering_key() >= quote.ordering_key() => {}
                Some(_) | None => {
                    latest.insert(*series, quote);
                }
            }
        }
        if !latest.is_empty() {
            self.latest_quotes(&latest)?;
        }
        self.quote_minutes(&minutes, quotes, version)
    }

    /// Recomputes the quote bars of every minute in `minutes` from its quotes of batches up to
    /// this one, without withdrawn versions: one read and one insert for all, and one delete per
    /// UTC day among them. The quotes of `version`, every one of them in `known` when it holds
    /// any, are not read again.
    fn quote_minutes(
        &mut self,
        minutes: &BTreeSet<MinuteKey>,
        known: &[(SeriesId, QuoteEvent)],
        version: i64,
    ) -> Result<(), ProjectError> {
        let (Some(&(_, first)), Some(&(_, last))) = (
            minutes.iter().min_by_key(|(_, minute)| *minute),
            minutes.iter().max_by_key(|(_, minute)| *minute),
        ) else {
            return Ok(());
        };
        let series: Vec<i64> = minutes.iter().map(|(series, _)| series.get()).collect();
        let starts: Vec<i64> = minutes.iter().map(|(_, minute)| minute.nanos()).collect();
        let held = quotes_of_series();
        let sql = format!(
            "WITH q AS MATERIALIZED ({held})
             SELECT q.* FROM q
              WHERE EXISTS (SELECT 1 FROM unnest($1::bigint[], $2::bigint[]) AS k(series, minute)
                             WHERE k.series = q.series_id
                               AND q.distributed_ns >= k.minute AND q.distributed_ns < k.minute + {MINUTE_NS})"
        );
        let rows = self.tx.query(
            &sql,
            &[
                &series,
                &starts,
                &self.batch.get(),
                &first.nanos(),
                &plus(last, MINUTE_NS)?,
                &(!known.is_empty()).then_some(version),
            ],
        )?;
        let held = self.decode_quotes(&rows)?;
        let mut by_minute: BTreeMap<MinuteKey, Vec<&QuoteEvent>> = BTreeMap::new();
        for (series, quote) in held.iter().chain(known) {
            by_minute
                .entry((*series, minute_of(quote.ordering_key().at)))
                .or_default()
                .push(quote);
        }
        let mut c = QuoteBars::default();
        for &(series, minute) in minutes {
            let quotes = by_minute.get(&(series, minute)).map_or(&[][..], Vec::as_slice);
            for (key, bar) in bars::quote_bars(minute, quotes)? {
                let mids = bar.mids;
                let mid =
                    |pick: fn(&bars::Range) -> Decimal| mids.as_ref().map(|range| pick(range).to_string());
                let level = |level: Option<&BookLevel>| {
                    level.map_or((None, None, None, None), |level| {
                        (
                            Some(level.price.value.to_string()),
                            Some(level.price.unit.code().to_owned()),
                            level.price.notation.map(Notation::code),
                            Some(level.size.value().to_string()),
                        )
                    })
                };
                let (bid, offer) = (level(bar.bid.as_ref()), level(bar.offer.as_ref()));
                c.minute.push(stored_time(minute)?);
                c.series.push(series.get());
                c.unit.push(key.unit.as_ref().map(|unit| unit.code().to_owned()));
                c.notation.push(key.notation.map(Notation::code));
                c.first.push(bar.first.nanos());
                c.last.push(bar.last.nanos());
                c.open.push(mid(|range| range.open));
                c.high.push(mid(|range| range.high));
                c.low.push(mid(|range| range.low));
                c.close.push(mid(|range| range.close));
                c.bid.push(bid.0);
                c.bid_unit.push(bid.1);
                c.bid_notation.push(bid.2);
                c.bid_size.push(bid.3);
                c.offer.push(offer.0);
                c.offer_unit.push(offer.1);
                c.offer_notation.push(offer.2);
                c.offer_size.push(offer.3);
                c.updates.push(count(bar.updates)?);
                c.spread_time.push(bar.spread_time.map(|sum| sum.to_string()));
                c.valid.push(bar.valid_ns);
            }
        }
        for day in by_day(minutes)? {
            self.tx.execute(
                "DELETE FROM serving_v2.quote_minute m
                  USING unnest($1::bigint[], $2::timestamptz[]) AS k(series, at)
                  WHERE m.series_id = k.series AND m.minute = k.at
                    AND m.series_id = ANY($1) AND m.minute BETWEEN $3 AND $4",
                &[&day.series, &stored_times(&day.starts)?, &day.first, &day.last],
            )?;
        }
        if c.minute.is_empty() {
            return Ok(());
        }
        self.tx.execute(
            "INSERT INTO serving_v2.quote_minute (minute, series_id, unit, notation, batch_id, first_ns,
                 last_ns, open, high, low, close, bid, bid_unit, bid_notation, bid_size, offer, offer_unit,
                 offer_notation, offer_size, updates, spread_time_sum, valid_ns)
             SELECT r.minute, r.series, r.unit, r.notation::market.notation, $1, r.first,
                    r.last, r.open::numeric, r.high::numeric, r.low::numeric, r.close::numeric,
                    r.bid::numeric, r.bid_unit, r.bid_notation::market.notation, r.bid_size::numeric,
                    r.offer::numeric, r.offer_unit, r.offer_notation::market.notation, r.offer_size::numeric,
                    r.updates, r.spread::numeric, r.valid
               FROM unnest($2::timestamptz[], $3::bigint[], $4::text[], $5::text[], $6::bigint[], $7::bigint[],
                           $8::text[], $9::text[], $10::text[], $11::text[], $12::text[], $13::text[],
                           $14::text[], $15::text[], $16::text[], $17::text[], $18::text[], $19::text[],
                           $20::bigint[], $21::text[], $22::bigint[])
                    AS r(minute, series, unit, notation, first, last, open, high, low, close, bid, bid_unit,
                         bid_notation, bid_size, offer, offer_unit, offer_notation, offer_size, updates,
                         spread, valid)",
            &[
                &self.batch.get(),
                &c.minute,
                &c.series,
                &c.unit,
                &c.notation,
                &c.first,
                &c.last,
                &c.open,
                &c.high,
                &c.low,
                &c.close,
                &c.bid,
                &c.bid_unit,
                &c.bid_notation,
                &c.bid_size,
                &c.offer,
                &c.offer_unit,
                &c.offer_notation,
                &c.offer_size,
                &c.updates,
                &c.spread_time,
                &c.valid,
            ],
        )?;
        Ok(())
    }

    /// Replaces a series' latest quote when the batch has a later one in the ordering key.
    fn latest_quotes(&mut self, latest: &BTreeMap<SeriesId, &QuoteEvent>) -> Result<(), ProjectError> {
        let ids: Vec<i64> = latest.keys().map(|series| series.get()).collect();
        let stored = self.tx.query(
            "SELECT series_id, distributed_ns, source_sequence::text, file_version_id, line::bigint
               FROM serving_v2.latest_quote WHERE series_id = ANY($1::bigint[])",
            &[&ids],
        )?;
        let mut held: BTreeMap<i64, OrderingKey> = BTreeMap::new();
        for row in &stored {
            let sequence = row
                .try_get::<_, Option<String>>(2)?
                .map(|text| text.parse::<u64>().map(market_core::SourceSequence::new))
                .transpose()
                .map_err(|_| ProjectError::Stored("source sequence".to_owned()))?;
            let line = u32::try_from(row.try_get::<_, i64>(4)?)
                .ok()
                .and_then(|line| market_core::LineNumber::new(line).ok())
                .ok_or_else(|| ProjectError::Stored("line".to_owned()))?;
            held.insert(
                row.try_get(0)?,
                OrderingKey {
                    at: UtcNanos::from_nanos(row.try_get(1)?),
                    sequence,
                    source: SourceRow {
                        file_version: market_core::FileVersionId::new(row.try_get(3)?)?,
                        line,
                    },
                },
            );
        }
        let later: Vec<(SeriesId, &QuoteEvent)> = latest
            .iter()
            .filter(|(series, quote)| {
                held.get(&series.get())
                    .is_none_or(|stored| *stored < quote.ordering_key())
            })
            .map(|(series, quote)| (*series, *quote))
            .collect();
        self.write_latest_quotes(&later)
    }

    /// The latest quote of `series` found again among the events of batches up to this one,
    /// without withdrawn versions, after its latest quote was withdrawn.
    fn refresh_latest_quote(&mut self, series: SeriesId) -> Result<(), ProjectError> {
        let columns = "file_version_id, line, series_id, source_sequence, scheme, instrument, distributed_ns,
                       bid, bid_unit, bid_notation, bid_size, offer, offer_unit, offer_notation, offer_size";
        let replaced = UNCOUNTED;
        let rows = self.tx.query(
            &format!(
                "SELECT {QUOTE} FROM (
                     SELECT {columns} FROM market.quote_events
                      WHERE series_id = $1 AND batch_id <= $2 AND file_version_id NOT IN ({replaced})
                     UNION ALL
                     SELECT {columns} FROM market.late_events
                      WHERE stream = 'quote' AND series_id = $1 AND batch_id <= $2
                        AND file_version_id NOT IN ({replaced})) t
                 ORDER BY t.distributed_ns DESC, t.source_sequence DESC NULLS LAST, t.file_version_id DESC,
                          t.line DESC
                 LIMIT 1"
            ),
            &[&series.get(), &self.batch.get()],
        )?;
        let found = self.decode_quotes(&rows)?;
        // A later quote may have been on an evicted day after the one found, or an evicted late
        // quote distributed after it.
        let found_at = found.first().map(|(_, quote)| quote.ordering_key().at);
        if let Some(last) = self.evicted.days.last().copied()
            && found_at.is_none_or(|at| day_of(at) < last)
        {
            return Err(ProjectError::Evicted(last));
        }
        if let Some(&(day, _, _)) = self
            .evicted
            .late_quotes
            .iter()
            .find(|&&(_, _, last)| found_at.is_none_or(|at| last >= at.nanos()))
        {
            return Err(ProjectError::Evicted(day));
        }
        match found.first() {
            Some((_, quote)) => self.write_latest_quotes(&[(series, quote)]),
            None => {
                self.tx.execute(
                    "DELETE FROM serving_v2.latest_quote WHERE series_id = $1",
                    &[&series.get()],
                )?;
                Ok(())
            }
        }
    }

    /// Writes each series' latest quote, in one statement.
    fn write_latest_quotes(&mut self, quotes: &[(SeriesId, &QuoteEvent)]) -> Result<(), ProjectError> {
        if quotes.is_empty() {
            return Ok(());
        }
        let mut c = LatestQuotes::default();
        for (series, quote) in quotes {
            let key = quote.ordering_key();
            let fields = quote.fields();
            let level = |level: Option<&BookLevel>| {
                level.map_or((None, None, None, None), |level| {
                    (
                        Some(level.price.value.to_string()),
                        Some(level.price.unit.code().to_owned()),
                        level.price.notation.map(Notation::code),
                        Some(level.size.value().to_string()),
                    )
                })
            };
            let (bid, offer) = (level(fields.bid.as_ref()), level(fields.offer.as_ref()));
            c.series.push(series.get());
            c.file_version.push(key.source.file_version.get());
            c.line.push(i64::from(key.source.line.get()));
            c.distributed.push(key.at.nanos());
            c.status.push(QuoteStatus::of(quote).code());
            c.sequence.push(key.sequence.map(|value| value.get().to_string()));
            c.bid.push(bid.0);
            c.bid_unit.push(bid.1);
            c.bid_notation.push(bid.2);
            c.bid_size.push(bid.3);
            c.offer.push(offer.0);
            c.offer_unit.push(offer.1);
            c.offer_notation.push(offer.2);
            c.offer_size.push(offer.3);
        }
        self.tx.execute(
            "INSERT INTO serving_v2.latest_quote (series_id, batch_id, file_version_id, line, distributed_ns,
                 status, source_sequence, bid, bid_unit, bid_notation, bid_size, offer, offer_unit,
                 offer_notation, offer_size)
             SELECT r.series, $1, r.fv, r.line, r.distributed, r.status, r.seq::numeric, r.bid::numeric,
                    r.bid_unit, r.bid_notation::market.notation, r.bid_size::numeric, r.offer::numeric,
                    r.offer_unit, r.offer_notation::market.notation, r.offer_size::numeric
               FROM unnest($2::bigint[], $3::bigint[], $4::bigint[], $5::bigint[], $6::text[], $7::text[],
                           $8::text[], $9::text[], $10::text[], $11::text[], $12::text[], $13::text[],
                           $14::text[], $15::text[])
                    AS r(series, fv, line, distributed, status, seq, bid, bid_unit, bid_notation, bid_size,
                         offer, offer_unit, offer_notation, offer_size)
             ON CONFLICT (series_id) DO UPDATE SET
                 (batch_id, file_version_id, line, distributed_ns, status, source_sequence, bid, bid_unit,
                  bid_notation, bid_size, offer, offer_unit, offer_notation, offer_size) =
                 (EXCLUDED.batch_id, EXCLUDED.file_version_id, EXCLUDED.line, EXCLUDED.distributed_ns,
                  EXCLUDED.status, EXCLUDED.source_sequence, EXCLUDED.bid, EXCLUDED.bid_unit,
                  EXCLUDED.bid_notation, EXCLUDED.bid_size, EXCLUDED.offer, EXCLUDED.offer_unit,
                  EXCLUDED.offer_notation, EXCLUDED.offer_size)",
            &[
                &self.batch.get(),
                &c.series,
                &c.file_version,
                &c.line,
                &c.distributed,
                &c.status,
                &c.sequence,
                &c.bid,
                &c.bid_unit,
                &c.bid_notation,
                &c.bid_size,
                &c.offer,
                &c.offer_unit,
                &c.offer_notation,
                &c.offer_size,
            ],
        )?;
        Ok(())
    }
}

/// Counts per series and minute, column by column, for one insert.
#[derive(Default)]
struct Counted {
    series: Vec<i64>,
    minute: Vec<i64>,
    quotes: Vec<i64>,
    reports: Vec<i64>,
    available: Vec<i64>,
}

/// Quote bars, column by column, for one insert.
#[derive(Default)]
struct QuoteBars {
    minute: Vec<SystemTime>,
    series: Vec<i64>,
    unit: Vec<Option<String>>,
    notation: Vec<Option<&'static str>>,
    first: Vec<i64>,
    last: Vec<i64>,
    open: Vec<Option<String>>,
    high: Vec<Option<String>>,
    low: Vec<Option<String>>,
    close: Vec<Option<String>>,
    bid: Vec<Option<String>>,
    bid_unit: Vec<Option<String>>,
    bid_notation: Vec<Option<&'static str>>,
    bid_size: Vec<Option<String>>,
    offer: Vec<Option<String>>,
    offer_unit: Vec<Option<String>>,
    offer_notation: Vec<Option<&'static str>>,
    offer_size: Vec<Option<String>>,
    updates: Vec<i64>,
    spread_time: Vec<Option<String>>,
    valid: Vec<i64>,
}

/// Latest quotes, column by column, for one upsert.
#[derive(Default)]
struct LatestQuotes {
    series: Vec<i64>,
    file_version: Vec<i64>,
    line: Vec<i64>,
    distributed: Vec<i64>,
    status: Vec<&'static str>,
    sequence: Vec<Option<String>>,
    bid: Vec<Option<String>>,
    bid_unit: Vec<Option<String>>,
    bid_notation: Vec<Option<&'static str>>,
    bid_size: Vec<Option<String>>,
    offer: Vec<Option<String>>,
    offer_unit: Vec<Option<String>>,
    offer_notation: Vec<Option<&'static str>>,
    offer_size: Vec<Option<String>>,
}

/// Trade bars, column by column, for one insert.
#[derive(Default)]
struct TradeBars {
    minute: Vec<SystemTime>,
    series: Vec<i64>,
    unit: Vec<String>,
    notation: Vec<Option<&'static str>>,
    first: Vec<i64>,
    last: Vec<i64>,
    open: Vec<Option<String>>,
    high: Vec<Option<String>>,
    low: Vec<Option<String>>,
    close: Vec<Option<String>>,
    mic: Vec<Option<String>>,
    reports: Vec<i64>,
    priced_first: Vec<Option<i64>>,
    priced_last: Vec<Option<i64>>,
    quantity: Vec<Option<String>>,
    priced_quantity: Vec<Option<String>>,
    price_quantity: Vec<Option<String>>,
    cash_turnover: Vec<Option<String>>,
    available: Vec<i64>,
}
