//! Reads of the recent store for queries, all in one consistent snapshot: the heads, the
//! file versions and reviews that decide what counts, trade reports and the reports of their
//! chains, quotes, and the served trade minutes. Rows are read for a range of batches, so that a
//! caller can read the batches up to the release head B elsewhere.
//!
//! Eviction (`markets-evict`) drops the event rows of batches up to the release head B, day by
//! day. A snapshot reads how far it has gone (`ingestion.evictions`) and refuses to read rows of
//! a batch up to there: the archive holds them. It takes its lock on `ingestion.heads` before
//! anything else, so that it never starts in a state an eviction is about to drop (an eviction
//! holds that row exclusively, migration 9).
//!
//! These reads decide nothing: which versions count at a knowledge cutoff, how chains resolve
//! and how bars are built belong to `market-engine`; routing and the request model to
//! `market-query`. Every function filters only by what the schema keys on (series, time, batch).

use std::collections::BTreeMap;
use std::fmt;

use market_core::{
    Availability, AvailableAt, BatchId, EstimateRule, FeedId, FileVersionId, IdError, QuoteEvent, SeriesId,
    TradeEvent, TransactionId, UtcNanos,
};
use market_engine::bars::{TradeBar, TradeBarKey};
use market_engine::knowledge::{Recorded, Review, Revision, VersionRecord};
use postgres::{Client, IsolationLevel, Row, Transaction};

use crate::projector::ProjectError;
use crate::projector::rows::{self, QUOTE, SeriesKeys, TRADE, TRADE_BAR};

/// Why the recent store could not be read.
#[derive(Debug)]
pub enum ReadError {
    /// PostgreSQL refused an operation or the connection failed.
    Database(postgres::Error),
    /// A stored row does not rebuild into a valid domain value: what was wrong.
    Stored(String),
    /// An id read from the store is outside its domain.
    Id(IdError),
    /// The event rows of batches up to this one may have been evicted: read them from the
    /// archive's release.
    Evicted(BatchId),
}

impl From<postgres::Error> for ReadError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl From<IdError> for ReadError {
    fn from(error: IdError) -> Self {
        Self::Id(error)
    }
}

impl From<ProjectError> for ReadError {
    fn from(error: ProjectError) -> Self {
        match error {
            ProjectError::Database(error) => Self::Database(error),
            ProjectError::Id(error) => Self::Id(error),
            ProjectError::Stored(what) => Self::Stored(what),
            other @ (ProjectError::Bar(_) | ProjectError::HeadMoved | ProjectError::Evicted(_)) => {
                Self::Stored(other.to_string())
            }
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "reading the recent store: {error}"),
            Self::Stored(what) => write!(f, "reading the recent store: a stored {what} is invalid"),
            Self::Id(error) => write!(f, "reading the recent store: {error}"),
            Self::Evicted(batch) => write!(
                f,
                "reading the recent store: the event rows of batches up to {} have been evicted; read them from the archive",
                batch.get()
            ),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Stored(_) | Self::Evicted(_) => None,
        }
    }
}

fn stored(what: &str) -> ReadError {
    ReadError::Stored(what.to_owned())
}

/// The progress heads: I, the last committed batch, Q, the last projected (visible) one, B, the
/// last batch of the verified archive release, the number of reviews recorded, and the number
/// the projector has applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heads {
    /// I; absent before the first batch.
    pub ingested: Option<BatchId>,
    /// Q; absent before the first batch is projected.
    pub projected: Option<BatchId>,
    /// B; absent before the first release is verified. Never after Q.
    pub released: Option<BatchId>,
    /// How many reviews of replaced files have been recorded.
    pub reviewed: u64,
    /// How many of them the projector has applied: always the first ones recorded.
    pub applied: u64,
}

impl Heads {
    /// The revision the serving tables are at: Q and the reviews applied. The tables hold the
    /// answer as of exactly this revision, and change only when it moves (a review applied moves
    /// it without moving Q), so a reader that keeps what it read from them keys it on this.
    /// Absent before the first batch is projected.
    #[must_use]
    pub fn serving(&self) -> Option<Revision> {
        self.projected.map(|batch| Revision {
            batch,
            reviews: self.applied,
        })
    }
}

/// Which time of a trade report a range selects on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportClock {
    /// The effective view's: execution time, else publication time.
    Bar,
    /// As published: publication time, else execution time (the ordering time).
    Published,
}

/// The availability of the versions committed for some feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedAvailability {
    /// The latest availability of any of them; absent when there is none.
    pub latest: Option<UtcNanos>,
    /// Whether any of them has an estimated availability.
    pub any_estimated: bool,
}

/// One read-only REPEATABLE READ transaction: every read sees the same committed state, the
/// heads included, so an answer is consistent with the head it names.
pub struct Snapshot<'c> {
    tx: Transaction<'c>,
    keys: SeriesKeys,
    /// The last batch whose event rows the store may no longer hold, if any was evicted.
    evicted: Option<BatchId>,
}

impl<'c> Snapshot<'c> {
    /// Starts the snapshot on `client`, which must have read access (`markets_read`).
    ///
    /// # Errors
    /// [`ReadError::Database`] when the transaction cannot start.
    pub fn open(client: &'c mut Client) -> Result<Self, ReadError> {
        let mut tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()?;
        // The lock comes before the snapshot: LOCK takes none, the first query after it does.
        // An eviction holding the heads exclusively has then either committed (and the snapshot
        // sees what it recorded) or not begun to drop anything.
        tx.batch_execute("LOCK TABLE ingestion.heads IN ACCESS SHARE MODE")?;
        let evicted = tx
            .query_one(
                "SELECT max(through_batch) FROM ingestion.evictions WHERE restored_ns IS NULL",
                &[],
            )?
            .try_get::<_, Option<i64>>(0)?
            .map(BatchId::new)
            .transpose()?;
        Ok(Self {
            tx,
            keys: SeriesKeys::default(),
            evicted,
        })
    }

    /// The last batch whose event rows may have been evicted: rows of batches up to it are read
    /// from the archive, never from here. Absent before the first eviction.
    #[must_use]
    pub const fn evicted(&self) -> Option<BatchId> {
        self.evicted
    }

    /// Refuses a read of batches after `after` when some of them may have been evicted.
    fn holds(&self, after: Option<BatchId>) -> Result<(), ReadError> {
        match self.evicted {
            Some(evicted) if after < Some(evicted) => Err(ReadError::Evicted(evicted)),
            Some(_) | None => Ok(()),
        }
    }

    /// Ends the snapshot.
    ///
    /// # Errors
    /// [`ReadError::Database`] when the transaction cannot end cleanly.
    pub fn close(self) -> Result<(), ReadError> {
        Ok(self.tx.commit()?)
    }

    /// The heads I, Q and B, and the reviews recorded and applied.
    ///
    /// # Errors
    /// A query failure, or a stored head outside its domain.
    pub fn heads(&mut self) -> Result<Heads, ReadError> {
        let row = self.tx.query_one(
            "SELECT ingested, projected, verified, reviewed, applied FROM ingestion.heads",
            &[],
        )?;
        let head = |index: usize| -> Result<Option<BatchId>, ReadError> {
            Ok(row
                .try_get::<_, Option<i64>>(index)?
                .map(BatchId::new)
                .transpose()?)
        };
        Ok(Heads {
            ingested: head(0)?,
            projected: head(1)?,
            released: head(2)?,
            reviewed: u64::try_from(row.try_get::<_, i64>(3)?).map_err(|_| stored("review count"))?,
            applied: u64::try_from(row.try_get::<_, i64>(4)?).map_err(|_| stored("review count"))?,
        })
    }

    /// The feed of each of `series` that exists.
    ///
    /// # Errors
    /// A query failure, or a stored id outside its domain.
    pub fn feeds(&mut self, series: &[SeriesId]) -> Result<BTreeMap<SeriesId, FeedId>, ReadError> {
        let ids: Vec<i64> = series.iter().map(|series| series.get()).collect();
        let rows = self.tx.query(
            "SELECT series_id, feed_id::text FROM ref.event_series WHERE series_id = ANY($1::bigint[])",
            &[&ids],
        )?;
        rows.iter()
            .map(|row| {
                let feed = FeedId::parse(&row.try_get::<_, String>(1)?).map_err(|_| stored("feed"))?;
                Ok((SeriesId::new(row.try_get(0)?)?, feed))
            })
            .collect()
    }

    /// How many reviews count at `revision`: recorded among its first `reviews` and counting
    /// from a batch up to its own. They are the first ones recorded, so two revisions with the
    /// same batch and the same count have the same reviews.
    ///
    /// # Errors
    /// A query failure, or a count outside its domain.
    pub fn reviews_counting(&mut self, revision: Revision) -> Result<u64, ReadError> {
        let reviews = i64::try_from(revision.reviews).unwrap_or(i64::MAX);
        let count: i64 = self
            .tx
            .query_one(
                "SELECT count(*) FROM ingestion.replacements WHERE effective_batch <= $1 AND sequence <= $2",
                &[&revision.batch.get(), &reviews],
            )?
            .try_get(0)?;
        u64::try_from(count).map_err(|_| stored("review count"))
    }

    /// The availability of every version committed by `upto` in the feeds of `series`, and of
    /// every version a review counting by `upto` names the replacement, with a batch or not (a
    /// refused file can replace another and withdraw it).
    ///
    /// # Errors
    /// A query failure.
    pub fn feed_availability(
        &mut self,
        series: &[SeriesId],
        upto: BatchId,
    ) -> Result<FeedAvailability, ReadError> {
        let ids: Vec<i64> = series.iter().map(|series| series.get()).collect();
        let row = self.tx.query_one(
            "SELECT max(f.available_ns), coalesce(bool_or(f.availability = 'estimated'), false)
               FROM ingestion.file_versions f
              WHERE f.feed_id IN (SELECT feed_id FROM ref.event_series WHERE series_id = ANY($1::bigint[]))
                AND (EXISTS (SELECT 1 FROM ingestion.batches b
                              WHERE b.file_version_id = f.file_version_id AND b.batch_id <= $2)
                     OR EXISTS (SELECT 1 FROM ingestion.replacements r
                                 WHERE r.replacement_id = f.file_version_id AND r.effective_batch <= $2))",
            &[&ids, &upto.get()],
        )?;
        Ok(FeedAvailability {
            latest: row.try_get::<_, Option<i64>>(0)?.map(UtcNanos::from_nanos),
            any_estimated: row.try_get(1)?,
        })
    }

    /// The trade reports committed in `batches` (after the first, up to the second) of `series`
    /// whose time on `clock` is in `[start, end)`. Held and replaced versions included: which
    /// count is the caller's decision. The other reports of their chains are
    /// [`Snapshot::chain_reports`].
    ///
    /// Reads the reports the projector has recorded (`market.trade_lifecycle`), so the batches
    /// must not go past Q.
    ///
    /// # Errors
    /// A query failure, or a stored row that does not rebuild; [`ReadError::Evicted`] when the
    /// batches include one whose rows may have been evicted.
    pub fn reports(
        &mut self,
        series: &[SeriesId],
        (start, end): (UtcNanos, UtcNanos),
        clock: ReportClock,
        batches: (Option<BatchId>, BatchId),
    ) -> Result<Vec<Recorded<TradeEvent>>, ReadError> {
        let column = match clock {
            ReportClock::Bar => "bar_ns",
            ReportClock::Published => "at_ns",
        };
        let ids: Vec<i64> = series.iter().map(|series| series.get()).collect();
        let picked = format!(
            "SELECT file_version_id, line FROM market.trade_lifecycle
              WHERE series_id = ANY($3::bigint[]) AND {column} >= $4 AND {column} < $5
                AND batch_id > $1 AND batch_id <= $2"
        );
        self.picked_reports(&picked, batches, &[&ids, &start.nanos(), &end.nanos()])
    }

    /// Every trade report committed in `batches` of the chains (feed and transaction id)
    /// `chains`, whatever its series and time. Held and replaced versions included.
    ///
    /// # Errors
    /// A query failure, or a stored row that does not rebuild; [`ReadError::Evicted`] when the
    /// batches include one whose rows may have been evicted.
    pub fn chain_reports(
        &mut self,
        chains: &[(FeedId, TransactionId)],
        batches: (Option<BatchId>, BatchId),
    ) -> Result<Vec<Recorded<TradeEvent>>, ReadError> {
        let feeds: Vec<&str> = chains.iter().map(|(feed, _)| feed.as_str()).collect();
        let ids: Vec<&str> = chains.iter().map(|(_, id)| id.as_str()).collect();
        let picked = "SELECT l.file_version_id, l.line FROM market.trade_lifecycle l
                        JOIN unnest($3::text[], $4::text[]) AS c(feed_id, transaction_id)
                          ON l.feed_id = c.feed_id AND l.transaction_id = c.transaction_id
                       WHERE l.batch_id > $1 AND l.batch_id <= $2";
        self.picked_reports(picked, batches, &[&feeds, &ids])
    }

    /// The reports of the lifecycle rows `picked` selects (file version and line), whose
    /// batch bounds are `$1` (exclusive) and `$2`, and whose own parameters start at `$3`.
    fn picked_reports(
        &mut self,
        picked: &str,
        (after, upto): (Option<BatchId>, BatchId),
        params: &[&(dyn postgres::types::ToSql + Sync)],
    ) -> Result<Vec<Recorded<TradeEvent>>, ReadError> {
        self.holds(after)?;
        let join = "t.feed_id = l.feed_id AND t.chunk_time = l.chunk_time
                    AND t.file_version_id = l.file_version_id AND t.line = l.line";
        let sql = format!(
            "WITH picked AS ({picked})
             SELECT {TRADE}, l.late, f.available_ns, NULL::text, f.header, l.batch_id
               FROM picked p
               JOIN market.trade_lifecycle l ON l.file_version_id = p.file_version_id AND l.line = p.line
               JOIN market.trade_reports t ON NOT l.late AND {join}
               JOIN ingestion.file_versions f ON f.file_version_id = l.file_version_id
             UNION ALL
             SELECT {TRADE}, l.late, f.available_ns, NULL::text, f.header, l.batch_id
               FROM picked p
               JOIN market.trade_lifecycle l ON l.file_version_id = p.file_version_id AND l.line = p.line
               JOIN market.late_events t ON l.late AND t.stream = 'trade' AND {join}
               JOIN ingestion.file_versions f ON f.file_version_id = l.file_version_id"
        );
        let after = after.map_or(0, BatchId::get);
        let upto = upto.get();
        let mut all: Vec<&(dyn postgres::types::ToSql + Sync)> = vec![&after, &upto];
        all.extend_from_slice(params);
        let rows = self.tx.query(&sql, &all)?;
        self.load_keys(&rows)?;
        rows.iter()
            .map(|row| {
                let trade = rows::trade(row, &self.keys)?;
                Ok(Recorded {
                    event: trade.event,
                    series: trade.series,
                    batch: BatchId::new(row.try_get(27)?)?,
                })
            })
            .collect()
    }

    /// The quotes committed in `batches` (after the first, up to the second) of `series`
    /// distributed in `[start, end)`, kept on time or late. Held and replaced versions included.
    ///
    /// # Errors
    /// A query failure, or a stored row that does not rebuild; [`ReadError::Evicted`] when the
    /// batches include one whose rows may have been evicted.
    pub fn quotes(
        &mut self,
        series: &[SeriesId],
        (start, end): (UtcNanos, UtcNanos),
        (after, upto): (Option<BatchId>, BatchId),
    ) -> Result<Vec<Recorded<QuoteEvent>>, ReadError> {
        self.holds(after)?;
        // The chunk clock is the distribution time floored to microseconds: it narrows the
        // chunks, the nanoseconds decide.
        let sql = format!(
            "SELECT {QUOTE}, t.batch_id FROM market.quote_events t
              WHERE t.series_id = ANY($1::bigint[]) AND t.batch_id > $5 AND t.batch_id <= $4
                AND t.chunk_time >= market.floor_micros($2) AND t.chunk_time <= market.floor_micros($3)
                AND t.distributed_ns >= $2 AND t.distributed_ns < $3
             UNION ALL
             SELECT {QUOTE}, t.batch_id FROM market.late_events t
              WHERE t.stream = 'quote' AND t.series_id = ANY($1::bigint[])
                AND t.batch_id > $5 AND t.batch_id <= $4 AND t.distributed_ns >= $2 AND t.distributed_ns < $3"
        );
        let ids: Vec<i64> = series.iter().map(|series| series.get()).collect();
        let rows = self.tx.query(
            &sql,
            &[
                &ids,
                &start.nanos(),
                &end.nanos(),
                &upto.get(),
                &after.map_or(0, BatchId::get),
            ],
        )?;
        self.load_keys(&rows)?;
        rows.iter()
            .map(|row| {
                let (series, quote) = rows::quote(row, &self.keys)?;
                Ok(Recorded {
                    event: quote,
                    series,
                    batch: BatchId::new(row.try_get(15)?)?,
                })
            })
            .collect()
    }

    /// What decides whether each of `ids` counts, and every version linked to one of them by
    /// reviews, either way and however far: its availability, whether it has a batch and is the
    /// first version of its logical file with one, and the reviews naming it.
    ///
    /// # Errors
    /// A query failure, or a stored availability or id outside its domain.
    pub fn versions(&mut self, ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, ReadError> {
        let ids: Vec<i64> = ids.iter().map(|id| id.get()).collect();
        let rows = self.tx.query(
            "WITH RECURSIVE chain(id) AS (
                 SELECT unnest($1::bigint[])
                 UNION
                 SELECT CASE WHEN r.previous_id = c.id THEN r.replacement_id ELSE r.previous_id END
                   FROM chain c JOIN ingestion.replacements r
                     ON r.previous_id = c.id OR r.replacement_id = c.id)
             SELECT f.file_version_id, f.available_ns, f.availability, f.rule_name, f.rule_version,
                    b.batch_id IS NOT NULL AND NOT EXISTS (
                        SELECT 1 FROM ingestion.file_versions o
                          JOIN ingestion.batches ob ON ob.file_version_id = o.file_version_id
                         WHERE o.feed_id = f.feed_id AND o.logical_name = f.logical_name
                           AND ob.batch_id < b.batch_id),
                    rp.previous_id, rp.effective_batch, rp.sequence,
                    rb.replacement_id, rb.effective_batch, rb.sequence
               FROM ingestion.file_versions f
               LEFT JOIN ingestion.batches b ON b.file_version_id = f.file_version_id
               LEFT JOIN ingestion.replacements rp ON rp.replacement_id = f.file_version_id
               LEFT JOIN ingestion.replacements rb ON rb.previous_id = f.file_version_id
              WHERE f.file_version_id IN (SELECT id FROM chain)",
            &[&ids],
        )?;
        rows.iter().map(version).collect()
    }

    /// The served trade minutes of `series` from `start` to `end`, both minute starts.
    ///
    /// # Errors
    /// A query failure, or a stored bar that does not rebuild.
    pub fn served_trade_minutes(
        &mut self,
        series: &[SeriesId],
        (start, end): (UtcNanos, UtcNanos),
    ) -> Result<Vec<(SeriesId, TradeBarKey, TradeBar)>, ReadError> {
        let ids: Vec<i64> = series.iter().map(|series| series.get()).collect();
        let rows = self.tx.query(
            &format!(
                "SELECT {TRADE_BAR} FROM serving_v2.trade_minute m
                  WHERE m.series_id = ANY($1::bigint[])
                    AND m.minute >= market.floor_micros($2) AND m.minute < market.floor_micros($3)"
            ),
            &[&ids, &start.nanos(), &end.nanos()],
        )?;
        Ok(rows.iter().map(rows::trade_bar).collect::<Result<_, _>>()?)
    }

    fn load_keys(&mut self, rows: &[Row]) -> Result<(), ReadError> {
        let series = rows
            .iter()
            .map(|row| row.try_get(2))
            .collect::<Result<Vec<i64>, _>>()?;
        Ok(self.keys.load(&mut self.tx, series)?)
    }
}

/// An availability as stored: the instant, the method and, for an estimate, its rule.
fn availability(row: &Row, first: usize) -> Result<AvailableAt, ReadError> {
    let at = UtcNanos::from_nanos(row.try_get(first)?);
    let method: String = row.try_get(first.saturating_add(1))?;
    let rule: Option<String> = row.try_get(first.saturating_add(2))?;
    let version: Option<i32> = row.try_get(first.saturating_add(3))?;
    let method = match (method.as_str(), rule.as_deref(), version) {
        ("observed", None, None) => Availability::Observed,
        ("estimated", Some(name), Some(version))
            if name == EstimateRule::DmdMinutePlusDelayV1.name()
                && i32::from(EstimateRule::DmdMinutePlusDelayV1.version()) == version =>
        {
            Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1)
        }
        _ => return Err(stored("availability")),
    };
    Ok(AvailableAt { at, method })
}

/// A review's effective batch as stored: 0 counts from the start.
fn effective(batch: i64) -> Result<Option<BatchId>, ReadError> {
    Ok(if batch == 0 {
        None
    } else {
        Some(BatchId::new(batch)?)
    })
}

/// A review as stored, from the columns of its other version, effective batch and sequence.
fn review(
    row: &Row,
    first: usize,
    link: impl FnOnce(FileVersionId) -> (FileVersionId, FileVersionId),
) -> Result<Option<Review>, ReadError> {
    let other: Option<i64> = row.try_get(first)?;
    let batch: Option<i64> = row.try_get(first.saturating_add(1))?;
    let sequence: Option<i64> = row.try_get(first.saturating_add(2))?;
    match (other, batch, sequence) {
        (Some(other), Some(batch), Some(sequence)) => {
            let (previous, replacement) = link(FileVersionId::new(other)?);
            Ok(Some(Review {
                previous,
                replacement,
                effective: effective(batch)?,
                sequence: u64::try_from(sequence).map_err(|_| stored("review sequence"))?,
            }))
        }
        (None, None, None) => Ok(None),
        _ => Err(stored("review")),
    }
}

/// A row of [`Snapshot::versions`].
fn version(row: &Row) -> Result<VersionRecord, ReadError> {
    let id = FileVersionId::new(row.try_get(0)?)?;
    Ok(VersionRecord {
        id,
        available: availability(row, 1)?,
        first_of_file: row.try_get(5)?,
        replaces: review(row, 6, |previous| (previous, id))?,
        replaced_by: review(row, 9, |replacement| (id, replacement))?,
    })
}
