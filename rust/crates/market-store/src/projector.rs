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
//!   ├─ every minute whose effective trades changed → trade_minute, latest_trade,
//!   │    then its day → venue_day, currency_day
//!   ├─ every minute with new or withdrawn quotes → quote_minute; latest_quote
//!   ├─ every series and minute counted in (as published) → series_minute, feed_minute, feed_day
//!   ├─ reviews due by Q + 1, as above
//!   └─ Q = Q + 1, conditional on the Q read
//! ```
//!
//! **Determinism.** Each changed row is recomputed whole from the events of batches up to the one
//! projected (never `batch_id > Q + 1`, even when the writer has committed more), and chains are
//! resolved in publication order over every report held. The serving tables at head Q are
//! therefore a function of batches 1..=Q and of the reviewed replacements that count by then,
//! and replaying from empty gives the same rows.
//!
//! **Replacements.** One version of a logical file counts at a time. A version committed after
//! another of its logical file is held (`market.uncounted_versions`) and counts nowhere until a
//! row of `ingestion.replacements` names it the replacement. The review counts from the
//! ingestion head at its insertion (`effective_batch`): the projector applies it at the next call
//! once Q has reached that batch, without waiting for another batch, under the review's own
//! feed. The replaced version is then withdrawn and the replacement released. A replay applies
//! the review right after that batch, so it changes the same rows with the same batch number.
//!
//! **Recovery.** Nothing is kept in memory between batches: the state is the tables, committed
//! with Q in one transaction. A crash leaves Q at the last batch fully applied, and the next call
//! projects the batch after it. A failed batch is an error and Q stays put; the next call tries
//! the same batch again.
//!
//! **Pending.** The summaries' `pending` flag marks results waiting on an archive rebuild; the
//! projector writes none, so it is false. Unresolved and orphan corrections are kept in
//! `market.trade_lifecycle` and excluded from every effective figure.

pub(crate) mod rows;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use market_core::{
    BatchId, Decimal, IdError, Notation, OrderingKey, QuoteEvent, SeriesId, SourceRow, UtcNanos,
};
use market_engine::bars::{
    self, BarError, Breakdown, DAY_NS, Effective, MINUTE_NS, QuoteStatus, SeriesBar, TradeBar, TradeBarKey,
    bar_time, day_of, minute_of,
};
use market_engine::lifecycle::{self, TradeStatus};
use postgres::types::ToSql;
use postgres::{Client, Row, Transaction};

use crate::ledger::{self, side, trade as trade_columns};
use crate::numeric::Numeric;
use rows::{QUOTE, SeriesKeys, StoredTrade, TRADE, TRADE_BAR};

/// What one call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// This batch was applied; it is now the projection head Q.
    Projected(BatchId),
    /// Q equals I: nothing to apply. The head, absent before the first batch.
    UpToDate(Option<BatchId>),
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
        }
    }
}

impl std::error::Error for ProjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Bar(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Stored(_) | Self::HeadMoved => None,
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
    let mut tx = client.transaction()?;
    tx.batch_execute(
        "SET LOCAL synchronous_commit = on;
         SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended('market-store:project', 0));",
    )?;
    let heads = tx.query_one("SELECT projected, ingested FROM ingestion.heads", &[])?;
    let (projected, ingested): (Option<i64>, Option<i64>) = (heads.try_get(0)?, heads.try_get(1)?);
    let next = projected
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(IdError::NotPositive(0))?;
    let head = projected.map(BatchId::new).transpose()?;
    if let Some(head) = head {
        apply_reviews(&mut tx, head)?;
    }
    if ingested.is_none_or(|ingested| next > ingested) {
        tx.commit()?;
        return Ok(Step::UpToDate(head));
    }
    let batch = BatchId::new(next)?;
    Projection::open(&mut tx, batch)?.run()?;
    apply_reviews(&mut tx, batch)?;
    tx.execute(
        "UPDATE ingestion.projection_work
            SET projected_ns = (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000
          WHERE batch_id = $1",
        &[&next],
    )?;
    // Q never passes I: the condition and the table's CHECK both refuse it.
    let moved = tx.execute(
        "UPDATE ingestion.heads SET projected = $1
          WHERE projected IS NOT DISTINCT FROM $2 AND ingested >= $1",
        &[&next, &projected],
    )?;
    if moved != 1 {
        return Err(ProjectError::HeadMoved);
    }
    tx.commit()?;
    Ok(Step::Projected(batch))
}

/// Applies the reviews that count by `at` and are not applied yet, each under its own feed, with
/// `at` as the batch that changed what they change.
fn apply_reviews(tx: &mut Transaction<'_>, at: BatchId) -> Result<(), ProjectError> {
    let due = tx.query(
        "SELECT r.previous_id, r.replacement_id, r.feed_id::text FROM ingestion.replacements r
          WHERE r.effective_batch <= $1
            AND NOT EXISTS (SELECT 1 FROM market.uncounted_versions u
                             WHERE u.file_version_id = r.previous_id AND u.reason = 'replaced')
          ORDER BY r.effective_batch, r.previous_id",
        &[&at.get()],
    )?;
    for review in due {
        let (previous, replacement, feed): (i64, i64, String) =
            (review.try_get(0)?, review.try_get(1)?, review.try_get(2)?);
        let mut projection = Projection {
            tx: &mut *tx,
            batch: at,
            feed,
            version: previous,
            received: 0,
            keys: SeriesKeys::default(),
        };
        let mut changes = projection.withdraw(previous)?;
        let quotes = projection.release(replacement, &mut changes)?;
        projection.recompute(Vec::new(), &quotes, changes)?;
    }
    Ok(())
}

/// Applies every committed batch after Q, one transaction each, until Q reaches I. Returns Q.
///
/// # Errors
/// The first batch that fails; the batches before it stay applied.
pub fn project_pending(client: &mut Client) -> Result<Option<BatchId>, ProjectError> {
    loop {
        match project_next(client)? {
            Step::Projected(_) => {}
            Step::UpToDate(head) => return Ok(head),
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

/// The stored status of a report of a held version.
const HELD: &str = "held";

/// The file versions that count nowhere: held until their review, or replaced.
const UNCOUNTED: &str = "SELECT file_version_id FROM market.uncounted_versions";

fn plus(at: UtcNanos, span: i64) -> Result<i64, ProjectError> {
    at.nanos()
        .checked_add(span)
        .ok_or_else(|| ProjectError::Stored("time".to_owned()))
}

fn count(value: u64) -> Result<i64, ProjectError> {
    i64::try_from(value).map_err(|_| ProjectError::Bar(BarError::Count))
}

fn numeric(value: Option<Decimal>) -> Option<Numeric> {
    value.map(Numeric)
}

fn sequence(key: &OrderingKey) -> Result<Option<Numeric>, ProjectError> {
    key.sequence
        .map(|value| Decimal::from_parts(i128::from(value.get()), 0).map(Numeric))
        .transpose()
        .map_err(|_| ProjectError::Stored("source sequence".to_owned()))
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
}

impl<'a, 'c> Projection<'a, 'c> {
    fn open(tx: &'a mut Transaction<'c>, batch: BatchId) -> Result<Self, ProjectError> {
        let row = tx.query_one(
            "SELECT f.feed_id::text, f.received_ns, f.file_version_id
               FROM ingestion.batches b JOIN ingestion.file_versions f ON f.file_version_id = b.file_version_id
              WHERE b.batch_id = $1",
            &[&batch.get()],
        )?;
        Ok(Self {
            tx,
            batch,
            feed: row.try_get(0)?,
            received: row.try_get(1)?,
            version: row.try_get(2)?,
            keys: SeriesKeys::default(),
        })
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
        if self.held()? {
            return self.hold(&trades);
        }
        self.recompute(trades, &quotes, Changes::default())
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
    /// everything they and `changes` touch.
    fn recompute(
        &mut self,
        trades: Vec<StoredTrade>,
        quotes: &[(SeriesId, QuoteEvent)],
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
        self.trade_minutes(&minutes)?;
        self.latest_trades(minutes.iter().map(|&(series, _)| series).collect())?;
        let days: BTreeSet<UtcNanos> = minutes.iter().map(|&(_, minute)| day_of(minute)).collect();
        for day in days {
            self.breakdowns(day)?;
        }
        self.quotes(quotes, changes.quote_minutes, &changes.withdrawn)?;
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
            "SELECT {TRADE}, false, f.available_ns, NULL::text, f.header FROM market.trade_reports t
               JOIN ingestion.file_versions f ON f.file_version_id = t.file_version_id
              WHERE t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time BETWEEN market.floor_micros($3) AND market.floor_micros($4)
             UNION ALL
             SELECT {TRADE}, true, f.available_ns, NULL::text, f.header FROM market.late_events t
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

    /// Projected reports selected by `filter` over `market.trade_lifecycle l`, with their status.
    fn projected_trades(
        &mut self,
        filter: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<StoredTrade>, ProjectError> {
        let join = "t.feed_id = l.feed_id AND t.chunk_time = l.chunk_time
                    AND t.file_version_id = l.file_version_id AND t.line = l.line";
        let sql = format!(
            "SELECT {TRADE}, l.late, f.available_ns, l.status::text, f.header FROM market.trade_lifecycle l
               JOIN market.trade_reports t ON NOT l.late AND {join}
               JOIN ingestion.file_versions f ON f.file_version_id = l.file_version_id
              WHERE {filter}
             UNION ALL
             SELECT {TRADE}, l.late, f.available_ns, l.status::text, f.header FROM market.trade_lifecycle l
               JOIN market.late_events t ON l.late AND t.stream = 'trade' AND {join}
               JOIN ingestion.file_versions f ON f.file_version_id = l.file_version_id
              WHERE {filter}"
        );
        let rows = self.tx.query(&sql, params)?;
        self.decode_trades(&rows)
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
    /// one without withdrawn versions, then the feed's minutes and days they fall in.
    fn counts(&mut self, keys: &BTreeSet<MinuteKey>) -> Result<(), ProjectError> {
        if keys.is_empty() {
            return Ok(());
        }
        let series: Vec<i64> = keys.iter().map(|(series, _)| series.get()).collect();
        let starts: Vec<i64> = keys.iter().map(|(_, minute)| minute.nanos()).collect();
        let (feed, batch) = (self.feed.clone(), self.batch.get());
        self.tx.execute(
            "DELETE FROM serving_v2.series_minute s
              USING unnest($1::bigint[], $2::bigint[]) AS k(series, minute)
              WHERE s.series_id = k.series AND s.minute = market.floor_micros(k.minute)",
            &[&series, &starts],
        )?;
        let replaced = UNCOUNTED;
        self.tx.execute(
            &format!(
                "INSERT INTO serving_v2.series_minute
                     (series_id, feed_id, minute, batch_id, quotes, reports, last_available_ns)
                 SELECT k.series, $1::text, market.floor_micros(k.minute), $2, c.quotes, c.reports, c.available
                   FROM unnest($3::bigint[], $4::bigint[]) AS k(series, minute)
                  CROSS JOIN LATERAL (
                      SELECT count(*) FILTER (WHERE e.quote) AS quotes,
                             count(*) FILTER (WHERE NOT e.quote) AS reports,
                             max(f.available_ns) AS available
                        FROM (SELECT true AS quote, t.file_version_id FROM market.quote_events t
                               WHERE t.series_id = k.series AND t.batch_id <= $2
                                 AND t.chunk_time >= market.floor_micros(k.minute)
                                 AND t.chunk_time < market.floor_micros(k.minute + {MINUTE_NS})
                              UNION ALL
                              SELECT true, t.file_version_id FROM market.late_events t
                               WHERE t.stream = 'quote' AND t.series_id = k.series AND t.batch_id <= $2
                                 AND t.distributed_ns >= k.minute AND t.distributed_ns < k.minute + {MINUTE_NS}
                              UNION ALL
                              SELECT false, l.file_version_id FROM market.trade_lifecycle l
                               WHERE l.series_id = k.series AND l.status NOT IN ('replaced', 'held')
                                 AND l.at_ns >= k.minute AND l.at_ns < k.minute + {MINUTE_NS}) e
                        JOIN ingestion.file_versions f ON f.file_version_id = e.file_version_id
                       WHERE e.file_version_id NOT IN ({replaced})) c
                  WHERE c.quotes + c.reports > 0"
            ),
            &[&feed, &batch, &series, &starts],
        )?;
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
        let days: BTreeSet<UtcNanos> = keys.iter().map(|&(_, minute)| day_of(minute)).collect();
        for day in days {
            let end = plus(day, DAY_NS)?;
            let day_sql = "(market.floor_micros($3) AT TIME ZONE 'UTC')::date";
            self.tx.execute(
                "DELETE FROM serving_v2.feed_day
                  WHERE feed_id = $1::text AND day = (market.floor_micros($2) AT TIME ZONE 'UTC')::date",
                &[&feed, &day.nanos()],
            )?;
            self.tx.execute(
                &format!(
                    "INSERT INTO serving_v2.feed_day
                         (feed_id, batch_id, last_available_ns, pending, quotes, reports, series_count, day)
                     SELECT $1::text, $2, max(s.last_available_ns), false, sum(s.quotes), sum(s.reports),
                            count(DISTINCT s.series_id), {day_sql}
                       FROM serving_v2.series_minute s
                      WHERE s.feed_id = $1::text
                        AND s.minute >= market.floor_micros($3) AND s.minute < market.floor_micros($4)
                     HAVING count(*) > 0"
                ),
                &[&feed, &batch, &day.nanos(), &end],
            )?;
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
            received: Vec<i64>,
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
            c.received.push(trade.received);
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
                    market.floor_micros(CASE WHEN r.late THEN r.received ELSE r.at END), r.at, r.seq::numeric,
                    r.bar, r.tid, r.status::market.trade_status,
                    CASE WHEN r.tid IS NOT NULL THEN $3::text END,
                    CASE WHEN r.tid IS NOT NULL THEN $4::integer END, $1
               FROM unnest($5::bigint[], $6::bigint[], $7::bigint[], $8::boolean[], $9::bigint[], $10::bigint[],
                           $11::text[], $12::bigint[], $13::text[], $14::text[])
                    AS r(fv, line, series, late, received, at, seq, bar, tid, status)",
            &[
                &self.batch.get(),
                &self.feed,
                &lifecycle::RULE_NAME,
                &version,
                &c.fv,
                &c.line,
                &c.series,
                &c.late,
                &c.received,
                &c.at,
                &c.sequence,
                &c.bar,
                &c.transaction,
                &c.status,
            ],
        )?;
        Ok(())
    }

    /// Recomputes each minute's trade bars from its effective reports.
    fn trade_minutes(&mut self, minutes: &BTreeSet<MinuteKey>) -> Result<(), ProjectError> {
        for &(series, minute) in minutes {
            let end = plus(minute, MINUTE_NS)?;
            let effective = self.projected_trades(
                "l.series_id = $1 AND l.status = 'effective' AND l.bar_ns >= $2 AND l.bar_ns < $3",
                &[&series.get(), &minute.nanos(), &end],
            )?;
            let inputs: Vec<Effective<'_>> = effective
                .iter()
                .map(|trade| Effective {
                    report: &trade.event,
                    available: trade.available,
                })
                .collect();
            let bars = bars::trade_bars(minute, &inputs)?;
            self.tx.execute(
                "DELETE FROM serving_v2.trade_minute WHERE series_id = $1 AND minute = market.floor_micros($2)",
                &[&series.get(), &minute.nanos()],
            )?;
            for (key, bar) in &bars {
                self.insert_trade_bar(series, minute, key, bar)?;
            }
        }
        Ok(())
    }

    fn insert_trade_bar(
        &mut self,
        series: SeriesId,
        minute: UtcNanos,
        key: &TradeBarKey,
        bar: &TradeBar,
    ) -> Result<(), ProjectError> {
        let prices = bar.prices;
        let price = |pick: fn(&bars::Range) -> Decimal| prices.as_ref().map(|range| Numeric(pick(range)));
        self.tx.execute(
            "INSERT INTO serving_v2.trade_minute (minute, series_id, unit, notation, batch_id, first_ns, last_ns,
                 open, high, low, close, execution_mic, reports, priced_first_ns, priced_last_ns,
                 quantity, priced_quantity, price_quantity, cash_turnover, last_available_ns)
             VALUES (market.floor_micros($1), $2, $3::text, $4::text::market.notation, $5, $6, $7,
                 $8::numeric, $9::numeric, $10::numeric, $11::numeric, $12::text, $13, $14, $15,
                 $16::numeric, $17::numeric, $18::numeric, $19::numeric, $20)",
            &[
                &minute.nanos(),
                &series.get(),
                &ledger::unit(&key.unit),
                &key.notation.map(Notation::code),
                &self.batch.get(),
                &bar.first.nanos(),
                &bar.last.nanos(),
                &price(|range| range.open),
                &price(|range| range.high),
                &price(|range| range.low),
                &price(|range| range.close),
                &key.venue.as_ref().map(|mic| mic.as_str()),
                &count(bar.reports)?,
                &prices.map(|range| range.first.nanos()),
                &prices.map(|range| range.last.nanos()),
                &numeric(bar.quantity),
                &numeric(bar.priced_quantity),
                &numeric(bar.price_quantity),
                &numeric(bar.cash_turnover),
                &bar.last_available.nanos(),
            ],
        )?;
        Ok(())
    }

    /// The latest effective report of each series, by publication order.
    fn latest_trades(&mut self, series: BTreeSet<SeriesId>) -> Result<(), ProjectError> {
        for series in series {
            let latest = self.projected_trades(
                "(l.file_version_id, l.line) = (
                     SELECT file_version_id, line FROM market.trade_lifecycle
                      WHERE series_id = $1 AND status = 'effective'
                      ORDER BY at_ns DESC, source_sequence DESC NULLS LAST, file_version_id DESC, line DESC
                      LIMIT 1)",
                &[&series.get()],
            )?;
            let Some(trade) = latest.first() else {
                self.tx.execute(
                    "DELETE FROM serving_v2.latest_trade WHERE series_id = $1",
                    &[&series.get()],
                )?;
                continue;
            };
            let fields = trade.event.fields();
            let columns = trade_columns(fields);
            self.tx.execute(
                "INSERT INTO serving_v2.latest_trade (series_id, batch_id, file_version_id, line, status,
                     published_ns, executed_ns, execution_mic, lifecycle, transaction_id, flags, price, price_unit,
                     notation, missing_price, quantity, notional, notional_currency)
                 VALUES ($1, $2, $3, $4::bigint, $5, $6, $7, $8::text, $9::text::market.lifecycle, $10::text, $11::text[],
                     $12::numeric, $13::text, $14::text::market.notation, $15::text::market.missing_price,
                     $16::numeric, $17::numeric, $18::text)
                 ON CONFLICT (series_id) DO UPDATE SET
                     (batch_id, file_version_id, line, status, published_ns, executed_ns, execution_mic,
                      lifecycle, transaction_id, flags, price, price_unit, notation, missing_price, quantity,
                      notional, notional_currency) =
                     (EXCLUDED.batch_id, EXCLUDED.file_version_id, EXCLUDED.line, EXCLUDED.status,
                      EXCLUDED.published_ns, EXCLUDED.executed_ns, EXCLUDED.execution_mic, EXCLUDED.lifecycle,
                      EXCLUDED.transaction_id, EXCLUDED.flags, EXCLUDED.price, EXCLUDED.price_unit,
                      EXCLUDED.notation, EXCLUDED.missing_price, EXCLUDED.quantity, EXCLUDED.notional,
                      EXCLUDED.notional_currency)
                 WHERE (latest_trade.file_version_id, latest_trade.line)
                       IS DISTINCT FROM (EXCLUDED.file_version_id, EXCLUDED.line)",
                &[
                    &series.get(),
                    &self.batch.get(),
                    &fields.source.file_version.get(),
                    &i64::from(fields.source.line.get()),
                    &TradeStatus::Effective.code(),
                    &columns.published,
                    &columns.executed,
                    &columns.mic,
                    &columns.lifecycle,
                    &columns.transaction,
                    &columns.flags,
                    &columns.price,
                    &columns.unit,
                    &columns.notation,
                    &columns.missing,
                    &columns.quantity,
                    &columns.notional,
                    &columns.notional_currency,
                ],
            )?;
        }
        Ok(())
    }

    /// A day's venue and currency breakdowns, summed again from its trade minutes.
    fn breakdowns(&mut self, day: UtcNanos) -> Result<(), ProjectError> {
        let end = plus(day, DAY_NS)?;
        let feed = self.feed.clone();
        let rows = self.tx.query(
            &format!(
                "SELECT {TRADE_BAR} FROM serving_v2.trade_minute m
                   JOIN ref.event_series e ON e.series_id = m.series_id
                  WHERE e.feed_id = $1::text
                    AND m.minute >= market.floor_micros($2) AND m.minute < market.floor_micros($3)
                  ORDER BY m.series_id, m.minute, m.unit, m.notation, m.execution_mic"
            ),
            &[&feed, &day.nanos(), &end],
        )?;
        let stored = rows.iter().map(rows::trade_bar).collect::<Result<Vec<_>, _>>()?;
        let day_bars: Vec<SeriesBar<'_>> = stored
            .iter()
            .map(|(series, key, bar)| (*series, key, bar))
            .collect();
        let venues = bars::venue_day(&day_bars)?;
        let currencies = bars::currency_day(&day_bars)?;
        let day_sql = "(market.floor_micros($2) AT TIME ZONE 'UTC')::date";
        for table in ["venue_day", "currency_day"] {
            self.tx.execute(
                &format!("DELETE FROM serving_v2.{table} WHERE feed_id = $1::text AND day = {day_sql}"),
                &[&feed, &day.nanos()],
            )?;
        }
        for ((mic, unit, notation), sums) in &venues {
            self.insert_breakdown(
                "venue_day",
                "mic",
                mic.as_str(),
                day,
                ledger::unit(unit),
                *notation,
                sums,
            )?;
        }
        for ((currency, notation), sums) in &currencies {
            self.insert_breakdown(
                "currency_day",
                "currency",
                currency.as_str(),
                day,
                currency.as_str(),
                *notation,
                sums,
            )?;
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one row of a breakdown table, column by column"
    )]
    fn insert_breakdown(
        &mut self,
        table: &str,
        column: &str,
        value: &str,
        day: UtcNanos,
        unit: &str,
        notation: Option<Notation>,
        sums: &Breakdown,
    ) -> Result<(), ProjectError> {
        self.tx.execute(
            &format!(
                "INSERT INTO serving_v2.{table} (feed_id, batch_id, last_available_ns, pending, quotes, reports,
                     series_count, day, unit, notation, quantity, priced_quantity, price_quantity, cash_turnover,
                     {column})
                 VALUES ($1::text, $2, $3, false, 0, $4, $5, (market.floor_micros($6) AT TIME ZONE 'UTC')::date,
                     $7::text, $8::text::market.notation, $9::numeric, $10::numeric, $11::numeric, $12::numeric,
                     $13::text)"
            ),
            &[
                &self.feed,
                &self.batch.get(),
                &sums.last_available.nanos(),
                &count(sums.reports)?,
                &count(sums.series)?,
                &day.nanos(),
                &unit,
                &notation.map(Notation::code),
                &numeric(sums.quantity),
                &numeric(sums.priced_quantity),
                &numeric(sums.price_quantity),
                &numeric(sums.cash_turnover),
                &value,
            ],
        )?;
        Ok(())
    }

    /// The latest quote of each series, and every minute the batch's quotes fall in.
    fn quotes(
        &mut self,
        quotes: &[(SeriesId, QuoteEvent)],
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
        for (series, minute) in minutes {
            let end = plus(minute, MINUTE_NS)?;
            let replaced = UNCOUNTED;
            let sql = format!(
                "SELECT {QUOTE} FROM market.quote_events t
                  WHERE t.series_id = $1 AND t.batch_id <= $2
                    AND t.chunk_time >= market.floor_micros($3) AND t.chunk_time < market.floor_micros($4)
                    AND t.file_version_id NOT IN ({replaced})
                 UNION ALL
                 SELECT {QUOTE} FROM market.late_events t
                  WHERE t.stream = 'quote' AND t.series_id = $1 AND t.batch_id <= $2
                    AND t.distributed_ns >= $3 AND t.distributed_ns < $4
                    AND t.file_version_id NOT IN ({replaced})"
            );
            let rows = self
                .tx
                .query(&sql, &[&series.get(), &self.batch.get(), &minute.nanos(), &end])?;
            let held = self.decode_quotes(&rows)?;
            let refs: Vec<&QuoteEvent> = held.iter().map(|(_, quote)| quote).collect();
            let bars = bars::quote_bars(minute, &refs)?;
            self.tx.execute(
                "DELETE FROM serving_v2.quote_minute WHERE series_id = $1 AND minute = market.floor_micros($2)",
                &[&series.get(), &minute.nanos()],
            )?;
            for (key, bar) in &bars {
                let mids = bar.mids;
                let mid = |pick: fn(&bars::Range) -> Decimal| mids.as_ref().map(|range| Numeric(pick(range)));
                let (bid, offer) = (side(bar.bid.as_ref()), side(bar.offer.as_ref()));
                self.tx.execute(
                    "INSERT INTO serving_v2.quote_minute (minute, series_id, unit, notation, batch_id, first_ns,
                         last_ns, open, high, low, close, bid, bid_unit, bid_notation, bid_size, offer, offer_unit,
                         offer_notation, offer_size, updates, spread_time_sum, valid_ns)
                     VALUES (market.floor_micros($1), $2, $3::text, $4::text::market.notation, $5, $6, $7,
                         $8::numeric, $9::numeric, $10::numeric, $11::numeric,
                         $12::numeric, $13::text, $14::text::market.notation, $15::numeric,
                         $16::numeric, $17::text, $18::text::market.notation, $19::numeric,
                         $20, $21::numeric, $22)",
                    &[
                        &minute.nanos(),
                        &series.get(),
                        &key.unit.as_ref().map(ledger::unit),
                        &key.notation.map(Notation::code),
                        &self.batch.get(),
                        &bar.first.nanos(),
                        &bar.last.nanos(),
                        &mid(|range| range.open),
                        &mid(|range| range.high),
                        &mid(|range| range.low),
                        &mid(|range| range.close),
                        &bid.0,
                        &bid.1,
                        &bid.2,
                        &bid.3,
                        &offer.0,
                        &offer.1,
                        &offer.2,
                        &offer.3,
                        &count(bar.updates)?,
                        &numeric(bar.spread_time),
                        &bar.valid_ns,
                    ],
                )?;
            }
        }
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
        for (series, quote) in latest {
            if held
                .get(&series.get())
                .is_some_and(|stored| *stored >= quote.ordering_key())
            {
                continue;
            }
            self.write_latest_quote(*series, quote)?;
        }
        Ok(())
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
        match found.first() {
            Some((_, quote)) => self.write_latest_quote(series, quote),
            None => {
                self.tx.execute(
                    "DELETE FROM serving_v2.latest_quote WHERE series_id = $1",
                    &[&series.get()],
                )?;
                Ok(())
            }
        }
    }

    fn write_latest_quote(&mut self, series: SeriesId, quote: &QuoteEvent) -> Result<(), ProjectError> {
        let key = quote.ordering_key();
        let fields = quote.fields();
        let (bid, offer) = (side(fields.bid.as_ref()), side(fields.offer.as_ref()));
        self.tx.execute(
            "INSERT INTO serving_v2.latest_quote (series_id, batch_id, file_version_id, line, distributed_ns,
                 status, source_sequence, bid, bid_unit, bid_notation, bid_size, offer, offer_unit,
                 offer_notation, offer_size)
             VALUES ($1, $2, $3, $4::bigint, $5, $6, $7::numeric, $8::numeric, $9::text, $10::text::market.notation,
                 $11::numeric, $12::numeric, $13::text, $14::text::market.notation, $15::numeric)
             ON CONFLICT (series_id) DO UPDATE SET
                 (batch_id, file_version_id, line, distributed_ns, status, source_sequence, bid, bid_unit,
                  bid_notation, bid_size, offer, offer_unit, offer_notation, offer_size) =
                 (EXCLUDED.batch_id, EXCLUDED.file_version_id, EXCLUDED.line, EXCLUDED.distributed_ns,
                  EXCLUDED.status, EXCLUDED.source_sequence, EXCLUDED.bid, EXCLUDED.bid_unit,
                  EXCLUDED.bid_notation, EXCLUDED.bid_size, EXCLUDED.offer, EXCLUDED.offer_unit,
                  EXCLUDED.offer_notation, EXCLUDED.offer_size)",
            &[
                &series.get(),
                &self.batch.get(),
                &key.source.file_version.get(),
                &i64::from(key.source.line.get()),
                &key.at.nanos(),
                &QuoteStatus::of(quote)?.code(),
                &sequence(&key)?,
                &bid.0,
                &bid.1,
                &bid.2,
                &bid.3,
                &offer.0,
                &offer.1,
                &offer.2,
                &offer.3,
            ],
        )?;
        Ok(())
    }
}
