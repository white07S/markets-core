//! The projector: applies committed batches, one at a time and in batch order, to the serving
//! tables, and advances the projection head **Q**.
//!
//! ```text
//! project_next ─ one transaction, one projector at a time (advisory lock)
//!   ├─ Q + 1 ≤ I, else up to date
//!   ├─ the batch's events, rebuilt into domain values
//!   ├─ reports and quotes per series and minute (as published) → feed_minute, feed_day
//!   ├─ trade chains (echo-tid-chain v1) of the batch's transaction ids → trade_lifecycle
//!   ├─ every minute whose effective trades changed → trade_minute, latest_trade,
//!   │    then its day → venue_day, currency_day
//!   ├─ every minute with new quotes → quote_minute; latest_quote
//!   └─ Q = Q + 1, conditional on the Q read
//! ```
//!
//! **Determinism.** Each changed bar, latest row and breakdown is recomputed whole from the events
//! of batches up to the one projected (never `batch_id > Q + 1`, even when the writer has
//! committed more); counts as published are added once per batch; and chains are resolved in
//! publication order over every report held. The serving tables at head Q are
//! therefore a function of batches 1..=Q, and replaying from empty gives the same rows.
//!
//! **Recovery.** Nothing is kept in memory between batches: the state is the tables, committed
//! with Q in one transaction. A crash leaves Q at the last batch fully applied, and the next call
//! projects the batch after it. A failed batch is an error and Q stays put; the next call tries
//! the same batch again.
//!
//! **Pending.** The summaries' `pending` flag marks results waiting on an archive rebuild; the
//! projector writes none, so it is false. Unresolved and orphan corrections are kept in
//! `market.trade_lifecycle` and excluded from every effective figure.

mod rows;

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
/// durably before it returns.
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
    if ingested.is_none_or(|ingested| next > ingested) {
        return Ok(Step::UpToDate(projected.map(BatchId::new).transpose()?));
    }
    let batch = BatchId::new(next)?;
    Projection::open(&mut tx, batch)?.run()?;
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
    received: i64,
    available: i64,
    keys: SeriesKeys,
}

impl<'a, 'c> Projection<'a, 'c> {
    fn open(tx: &'a mut Transaction<'c>, batch: BatchId) -> Result<Self, ProjectError> {
        let row = tx.query_one(
            "SELECT f.feed_id::text, f.received_ns, f.available_ns
               FROM ingestion.batches b JOIN ingestion.file_versions f ON f.file_version_id = b.file_version_id
              WHERE b.batch_id = $1",
            &[&batch.get()],
        )?;
        Ok(Self {
            tx,
            batch,
            feed: row.try_get(0)?,
            received: row.try_get(1)?,
            available: row.try_get(2)?,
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
        self.published(&trades, &quotes)?;
        let minutes = self.lifecycles(trades)?;
        self.trade_minutes(&minutes)?;
        self.latest_trades(minutes.iter().map(|&(series, _)| series).collect())?;
        let days: BTreeSet<UtcNanos> = minutes.iter().map(|&(_, minute)| day_of(minute)).collect();
        for day in days {
            self.breakdowns(day)?;
        }
        self.quotes(&quotes)?;
        Ok(())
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
            "SELECT {TRADE}, false, f.available_ns, NULL::text FROM market.trade_reports t
               JOIN ingestion.file_versions f ON f.file_version_id = t.file_version_id
              WHERE t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time BETWEEN market.floor_micros($3) AND market.floor_micros($4)
             UNION ALL
             SELECT {TRADE}, true, f.available_ns, NULL::text FROM market.late_events t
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
            "SELECT {TRADE}, l.late, f.available_ns, l.status::text FROM market.trade_lifecycle l
               JOIN market.trade_reports t ON NOT l.late AND {join}
               JOIN ingestion.file_versions f ON f.file_version_id = l.file_version_id
              WHERE {filter}
             UNION ALL
             SELECT {TRADE}, l.late, f.available_ns, l.status::text FROM market.trade_lifecycle l
               JOIN market.late_events t ON l.late AND t.stream = 'trade' AND {join}
               JOIN ingestion.file_versions f ON f.file_version_id = l.file_version_id
              WHERE {filter}"
        );
        let rows = self.tx.query(&sql, params)?;
        self.decode_trades(&rows)
    }

    /// The batch's quotes, kept on time or late.
    fn batch_quotes(&mut self, first: i64, last: i64) -> Result<Vec<(SeriesId, QuoteEvent)>, ProjectError> {
        let sql = format!(
            "SELECT {QUOTE} FROM market.quote_events t
              WHERE t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time BETWEEN market.floor_micros($3) AND market.floor_micros($4)
             UNION ALL
             SELECT {QUOTE} FROM market.late_events t
              WHERE t.stream = 'quote' AND t.feed_id = $1::text AND t.batch_id = $2
                AND t.chunk_time = market.floor_micros($5)"
        );
        let rows = self.tx.query(
            &sql,
            &[&self.feed, &self.batch.get(), &first, &last, &self.received],
        )?;
        self.decode_quotes(&rows)
    }

    /// Counts as published per series and minute, then the feed's minutes and days they fall in.
    fn published(
        &mut self,
        trades: &[StoredTrade],
        quotes: &[(SeriesId, QuoteEvent)],
    ) -> Result<(), ProjectError> {
        let mut counts: BTreeMap<MinuteKey, (u64, u64)> = BTreeMap::new();
        for (series, quote) in quotes {
            let entry = counts
                .entry((*series, minute_of(quote.ordering_key().at)))
                .or_default();
            entry.0 = entry.0.checked_add(1).ok_or(BarError::Count)?;
        }
        for trade in trades {
            let entry = counts
                .entry((trade.series, minute_of(trade.event.ordering_key().at)))
                .or_default();
            entry.1 = entry.1.checked_add(1).ok_or(BarError::Count)?;
        }
        if counts.is_empty() {
            return Ok(());
        }
        let mut columns: (Vec<i64>, Vec<i64>, Vec<i64>, Vec<i64>) = Default::default();
        for (&(series, minute), &(quotes, reports)) in &counts {
            columns.0.push(series.get());
            columns.1.push(minute.nanos());
            columns.2.push(count(quotes)?);
            columns.3.push(count(reports)?);
        }
        let (feed, batch, available) = (self.feed.clone(), self.batch.get(), self.available);
        self.tx.execute(
            "INSERT INTO serving_v2.series_minute
                 (series_id, feed_id, minute, batch_id, quotes, reports, last_available_ns)
             SELECT r.series, $1::text, market.floor_micros(r.minute), $2, r.quotes, r.reports, $3
               FROM unnest($4::bigint[], $5::bigint[], $6::bigint[], $7::bigint[])
                    AS r(series, minute, quotes, reports)
             ON CONFLICT (series_id, minute) DO UPDATE SET
                 batch_id = EXCLUDED.batch_id,
                 quotes = series_minute.quotes + EXCLUDED.quotes,
                 reports = series_minute.reports + EXCLUDED.reports,
                 last_available_ns = greatest(series_minute.last_available_ns, EXCLUDED.last_available_ns)",
            &[
                &feed, &batch, &available, &columns.0, &columns.1, &columns.2, &columns.3,
            ],
        )?;
        let minutes: Vec<i64> = counts
            .keys()
            .map(|(_, minute)| minute.nanos())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.tx.execute(
            "INSERT INTO serving_v2.feed_minute
                 (feed_id, batch_id, last_available_ns, pending, quotes, reports, series_count, minute)
             SELECT $1::text, $2, max(s.last_available_ns), false, sum(s.quotes), sum(s.reports), count(*), s.minute
               FROM serving_v2.series_minute s
              WHERE s.feed_id = $1::text
                AND s.minute IN (SELECT market.floor_micros(m) FROM unnest($3::bigint[]) AS m)
              GROUP BY s.minute
             ON CONFLICT (feed_id, minute) DO UPDATE SET
                 batch_id = EXCLUDED.batch_id, last_available_ns = EXCLUDED.last_available_ns,
                 quotes = EXCLUDED.quotes, reports = EXCLUDED.reports, series_count = EXCLUDED.series_count",
            &[&feed, &batch, &minutes],
        )?;
        let days: BTreeSet<UtcNanos> = counts.keys().map(|&(_, minute)| day_of(minute)).collect();
        for day in days {
            let end = plus(day, DAY_NS)?;
            self.tx.execute(
                "INSERT INTO serving_v2.feed_day
                     (feed_id, batch_id, last_available_ns, pending, quotes, reports, series_count, day)
                 SELECT $1::text, $2, max(s.last_available_ns), false, sum(s.quotes), sum(s.reports),
                        count(DISTINCT s.series_id), (market.floor_micros($3) AT TIME ZONE 'UTC')::date
                   FROM serving_v2.series_minute s
                  WHERE s.feed_id = $1::text
                    AND s.minute >= market.floor_micros($3) AND s.minute < market.floor_micros($4)
                 ON CONFLICT (feed_id, day) DO UPDATE SET
                     batch_id = EXCLUDED.batch_id, last_available_ns = EXCLUDED.last_available_ns,
                     quotes = EXCLUDED.quotes, reports = EXCLUDED.reports, series_count = EXCLUDED.series_count",
                &[&feed, &batch, &day.nanos(), &end],
            )?;
        }
        Ok(())
    }

    /// Records the batch's reports in their chains, resolves every chain they touch again, and
    /// returns the minutes whose effective trades changed.
    fn lifecycles(&mut self, trades: Vec<StoredTrade>) -> Result<BTreeSet<MinuteKey>, ProjectError> {
        let ids: Vec<String> = trades
            .iter()
            .filter_map(|trade| trade.event.fields().transaction_id.as_ref())
            .map(|id| id.as_str().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let held = if ids.is_empty() {
            Vec::new()
        } else {
            let feed = self.feed.clone();
            self.projected_trades(
                "l.feed_id = $1::text AND l.transaction_id = ANY($2::text[])",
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
        self.record(&trades, &decided, &mut minutes)?;
        Ok(minutes)
    }

    /// Inserts the batch's reports into `market.trade_lifecycle` with their statuses.
    fn record(
        &mut self,
        trades: &[StoredTrade],
        decided: &BTreeMap<SourceRow, TradeStatus>,
        minutes: &mut BTreeSet<MinuteKey>,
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
            let status = match &fields.transaction_id {
                None => TradeStatus::Effective,
                Some(_) => decided.get(&fields.source).copied().ok_or_else(unchained)?,
            };
            let at = bar_time(&trade.event);
            if status == TradeStatus::Effective {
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
            c.status.push(status.code());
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
    fn quotes(&mut self, quotes: &[(SeriesId, QuoteEvent)]) -> Result<(), ProjectError> {
        let mut latest: BTreeMap<SeriesId, &QuoteEvent> = BTreeMap::new();
        let mut minutes: BTreeSet<MinuteKey> = BTreeSet::new();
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
            let sql = format!(
                "SELECT {QUOTE} FROM market.quote_events t
                  WHERE t.series_id = $1 AND t.batch_id <= $2
                    AND t.chunk_time >= market.floor_micros($3) AND t.chunk_time < market.floor_micros($4)
                 UNION ALL
                 SELECT {QUOTE} FROM market.late_events t
                  WHERE t.stream = 'quote' AND t.series_id = $1 AND t.batch_id <= $2
                    AND t.distributed_ns >= $3 AND t.distributed_ns < $4"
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
            let key = quote.ordering_key();
            if held.get(&series.get()).is_some_and(|stored| *stored >= key) {
                continue;
            }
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
        }
        Ok(())
    }
}
