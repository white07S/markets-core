//! What the store knows of the archive's releases, for a reader of them.
//!
//! - The **manifest**: every release up to B and its files, as `markets-archive` records them in
//!   the transaction that moves B (migration 7).
//! - **Where a trade report is**: `market.trade_lifecycle`, which the projector writes for every
//!   report and which eviction does not drop (it is not an event table). It gives a report's
//!   file version, line, batch, whether it is late, and the UTC day of its partition clock, so a
//!   reader fetches only the files that hold the reports a request finds, and every report of
//!   their chains.
//! - **Archived rows rebuilt into events** by the rules the store reads its own rows with,
//!   together with what the archive does not hold (the file's availability and header, the
//!   series key).
//!
//! It reads no object and no Parquet: that is the archive reader's (`market-archive`).

use std::collections::{BTreeMap, BTreeSet};

use market_core::{
    BatchId, FeedId, FileVersionId, QuoteEvent, SeriesId, TradeEvent, TransactionId, UtcNanos,
};
use market_engine::knowledge::Recorded;
use postgres::GenericClient;

use crate::projector::ProjectError;
use crate::projector::rows::{self, Columns, SeriesKeys};
use crate::recent::{ReadError, ReportClock};

/// An event table of the store, as the archive publishes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventTable {
    /// `market.quote_events`, partitioned by distribution time.
    QuoteEvents,
    /// `market.trade_reports`, partitioned by publication time (execution time without one).
    TradeReports,
    /// `market.late_events`, partitioned by receipt.
    LateEvents,
}

impl EventTable {
    /// The table's name in the store and in the archive.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::QuoteEvents => "quote_events",
            Self::TradeReports => "trade_reports",
            Self::LateEvents => "late_events",
        }
    }

    fn parse(name: &str) -> Result<Self, ReadError> {
        match name {
            "quote_events" => Ok(Self::QuoteEvents),
            "trade_reports" => Ok(Self::TradeReports),
            "late_events" => Ok(Self::LateEvents),
            _ => Err(ReadError::Stored("release file table".to_owned())),
        }
    }
}

/// One file of a release: one event table's rows of one UTC day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFile {
    /// The first and last batch of its release.
    pub release: (BatchId, BatchId),
    /// Its table.
    pub table: EventTable,
    /// The UTC day of its rows' partition clock, in days since 1970-01-01.
    pub day: i64,
    /// Its object's key in the bucket.
    pub key: String,
    /// Its object's length.
    pub bytes: u64,
    /// Its object's SHA-256.
    pub sha256: [u8; 32],
    /// The version of its object `markets-archive` verified and put under Object Lock retention,
    /// once it has: the version to read, whatever has been put or deleted under the key since.
    pub version: Option<String>,
    /// The first and last distribution time of its quotes, for a late_events file that has any.
    pub quotes: Option<(UtcNanos, UtcNanos)>,
}

/// The releases up to one, in order, and their files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Each release's first and last batch, from batch 1 without a gap.
    pub releases: Vec<(BatchId, BatchId)>,
    /// Their files.
    pub files: Vec<ReleaseFile>,
}

/// The manifest of the release ending at `last` and of every release before it; `None` when no
/// release ending at `last` is recorded.
///
/// # Errors
/// A query failure, or a recorded manifest that is not whole (a gap between releases, a file of
/// no release).
pub fn manifest(client: &mut impl GenericClient, last: BatchId) -> Result<Option<Manifest>, ReadError> {
    let rows = client.query(
        "SELECT first_batch, last_batch FROM ingestion.releases WHERE last_batch <= $1 ORDER BY last_batch",
        &[&last.get()],
    )?;
    let releases = rows
        .iter()
        .map(|row| Ok((BatchId::new(row.try_get(0)?)?, BatchId::new(row.try_get(1)?)?)))
        .collect::<Result<Vec<_>, ReadError>>()?;
    if releases.last().map(|&(_, end)| end) != Some(last) {
        return Ok(None);
    }
    let mut next = 1_i64;
    for &(first, end) in &releases {
        if first.get() != next {
            return Err(stored("release manifest: releases do not follow one another"));
        }
        next = end.get().checked_add(1).ok_or_else(|| stored("release batch"))?;
    }
    let by_last: BTreeMap<BatchId, (BatchId, BatchId)> =
        releases.iter().map(|&release| (release.1, release)).collect();
    let rows = client.query(
        "SELECT last_batch, table_name, day::bigint, object_key, bytes, sha256, quotes_first_ns, quotes_last_ns,
                version_id
           FROM ingestion.release_files WHERE last_batch <= $1 ORDER BY last_batch, table_name, day",
        &[&last.get()],
    )?;
    let files = rows
        .iter()
        .map(|row| {
            let release = *by_last
                .get(&BatchId::new(row.try_get(0)?)?)
                .ok_or_else(|| stored("release file of no release"))?;
            let sha256: String = row.try_get(5)?;
            let quotes = match (
                row.try_get::<_, Option<i64>>(6)?,
                row.try_get::<_, Option<i64>>(7)?,
            ) {
                (Some(first), Some(last)) => Some((UtcNanos::from_nanos(first), UtcNanos::from_nanos(last))),
                (None, None) => None,
                _ => return Err(stored("release file quote bounds")),
            };
            Ok(ReleaseFile {
                release,
                table: EventTable::parse(&row.try_get::<_, String>(1)?)?,
                day: row.try_get(2)?,
                key: row.try_get(3)?,
                bytes: u64::try_from(row.try_get::<_, i64>(4)?).map_err(|_| stored("release file length"))?,
                sha256: hex32(&sha256).ok_or_else(|| stored("release file digest"))?,
                version: row.try_get(8)?,
                quotes,
            })
        })
        .collect::<Result<Vec<_>, ReadError>>()?;
    Ok(Some(Manifest { releases, files }))
}

fn hex32(text: &str) -> Option<[u8; 32]> {
    let mut out = [0_u8; 32];
    if text.len() != 64 {
        return None;
    }
    for (slot, pair) in out.iter_mut().zip(text.as_bytes().chunks(2)) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

/// Where one trade report is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Located {
    /// Its batch.
    pub batch: BatchId,
    /// Whether it is kept among the late events.
    pub late: bool,
    /// The UTC day of its partition clock, in days since 1970-01-01.
    pub day: i64,
    /// Its file version.
    pub file_version: FileVersionId,
    /// Its line.
    pub line: i64,
}

const LOCATED: &str = "l.batch_id, l.late, floor(extract(epoch FROM l.chunk_time) / 86400)::bigint,
    l.file_version_id, l.line::bigint";

fn located(rows: &[postgres::Row]) -> Result<Vec<Located>, ReadError> {
    rows.iter()
        .map(|row| {
            Ok(Located {
                batch: BatchId::new(row.try_get(0)?)?,
                late: row.try_get(1)?,
                day: row.try_get(2)?,
                file_version: FileVersionId::new(row.try_get(3)?)?,
                line: row.try_get(4)?,
            })
        })
        .collect()
}

/// Where the trade reports of `series` committed in `batches` (after the first, up to the
/// second) whose time on `clock` is in `[start, end)` are.
///
/// # Errors
/// A query failure.
pub fn report_locations(
    client: &mut impl GenericClient,
    series: &[SeriesId],
    (start, end): (UtcNanos, UtcNanos),
    clock: ReportClock,
    (after, upto): (Option<BatchId>, BatchId),
) -> Result<Vec<Located>, ReadError> {
    let column = match clock {
        ReportClock::Bar => "bar_ns",
        ReportClock::Published => "at_ns",
    };
    let ids: Vec<i64> = series.iter().map(|series| series.get()).collect();
    let rows = client.query(
        &format!(
            "SELECT {LOCATED} FROM market.trade_lifecycle l
              WHERE l.series_id = ANY($1::bigint[]) AND l.{column} >= $2 AND l.{column} < $3
                AND l.batch_id > $4 AND l.batch_id <= $5"
        ),
        &[
            &ids,
            &start.nanos(),
            &end.nanos(),
            &after.map_or(0, BatchId::get),
            &upto.get(),
        ],
    )?;
    located(&rows)
}

/// Where every trade report committed in `batches` of `chains` (feed and transaction id) is.
///
/// # Errors
/// A query failure.
pub fn chain_locations(
    client: &mut impl GenericClient,
    chains: &[(FeedId, TransactionId)],
    (after, upto): (Option<BatchId>, BatchId),
) -> Result<Vec<Located>, ReadError> {
    let feeds: Vec<&str> = chains.iter().map(|(feed, _)| feed.as_str()).collect();
    let ids: Vec<&str> = chains.iter().map(|(_, id)| id.as_str()).collect();
    let rows = client.query(
        &format!(
            "SELECT {LOCATED} FROM market.trade_lifecycle l
               JOIN unnest($1::text[], $2::text[]) AS c(feed_id, transaction_id)
                 ON l.feed_id = c.feed_id AND l.transaction_id = c.transaction_id
              WHERE l.batch_id > $3 AND l.batch_id <= $4"
        ),
        &[&feeds, &ids, &after.map_or(0, BatchId::get), &upto.get()],
    )?;
    located(&rows)
}

/// The columns of an archived trade report, in the order [`Archived::values`] holds them.
pub const TRADE_COLUMNS: [&str; 23] = [
    "file_version_id",
    "line",
    "series_id",
    "received_ns",
    "source_sequence",
    "scheme",
    "instrument",
    "distributed_ns",
    "published_ns",
    "executed_ns",
    "execution_mic",
    "lifecycle",
    "transaction_id",
    "flags",
    "price",
    "price_unit",
    "notation",
    "missing_price",
    "quantity",
    "notional",
    "notional_currency",
    "line_digest",
    "raw_line",
];

/// The columns of an archived quote, in the order [`Archived::values`] holds them.
pub const QUOTE_COLUMNS: [&str; 15] = [
    "file_version_id",
    "line",
    "series_id",
    "source_sequence",
    "scheme",
    "instrument",
    "distributed_ns",
    "bid",
    "bid_unit",
    "bid_notation",
    "bid_size",
    "offer",
    "offer_unit",
    "offer_notation",
    "offer_size",
];

/// A value of an archived column, as the archive holds it (amounts, enums and sequence numbers
/// as the store's text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// NULL.
    Null,
    /// An integer.
    Int(i64),
    /// Text.
    Text(String),
    /// A list of text.
    Texts(Vec<String>),
    /// Bytes.
    Bytes(Vec<u8>),
}

/// One archived row: its values in [`TRADE_COLUMNS`] or [`QUOTE_COLUMNS`] order, and its batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archived {
    /// The values.
    pub values: Vec<Value>,
    /// The batch that committed it.
    pub batch: BatchId,
}

/// An archived trade row laid out as [`rows::trade`] reads it: [`TRADE_COLUMNS`], then whether
/// it is late, the file's availability, no stored status, and the file's header.
struct Laid<'a> {
    values: &'a [Value],
    late: bool,
    available: i64,
    header: &'a [String],
}

fn mismatch() -> ProjectError {
    ProjectError::Stored("archived column type".to_owned())
}

impl Laid<'_> {
    fn value(&self, index: usize) -> Value {
        match index {
            23 => Value::Int(i64::from(self.late)),
            24 => Value::Int(self.available),
            25 => Value::Null,
            26 => Value::Texts(self.header.to_vec()),
            _ => self.values.get(index).cloned().unwrap_or(Value::Null),
        }
    }
}

impl Columns for Laid<'_> {
    fn int(&self, index: usize) -> Result<Option<i64>, ProjectError> {
        match self.value(index) {
            Value::Null => Ok(None),
            Value::Int(value) => Ok(Some(value)),
            Value::Text(_) | Value::Texts(_) | Value::Bytes(_) => Err(mismatch()),
        }
    }

    fn text(&self, index: usize) -> Result<Option<String>, ProjectError> {
        match self.value(index) {
            Value::Null => Ok(None),
            Value::Text(value) => Ok(Some(value)),
            Value::Int(_) | Value::Texts(_) | Value::Bytes(_) => Err(mismatch()),
        }
    }

    fn texts(&self, index: usize) -> Result<Option<Vec<String>>, ProjectError> {
        match self.value(index) {
            Value::Null => Ok(None),
            Value::Texts(value) => Ok(Some(value)),
            Value::Int(_) | Value::Text(_) | Value::Bytes(_) => Err(mismatch()),
        }
    }

    fn bytes(&self, index: usize) -> Result<Option<Vec<u8>>, ProjectError> {
        match self.value(index) {
            Value::Null => Ok(None),
            Value::Bytes(value) => Ok(Some(value)),
            Value::Int(_) | Value::Text(_) | Value::Texts(_) => Err(mismatch()),
        }
    }

    fn boolean(&self, index: usize) -> Result<Option<bool>, ProjectError> {
        Ok(self.int(index)?.map(|value| value != 0))
    }
}

fn stored(what: &str) -> ReadError {
    ReadError::Stored(what.to_owned())
}

fn int_at(values: &[Value], index: usize, what: &str) -> Result<i64, ReadError> {
    match values.get(index) {
        Some(Value::Int(value)) => Ok(*value),
        _ => Err(stored(what)),
    }
}

/// The series keys of `rows` (series id at index 2 in both layouts).
fn keys(client: &mut impl GenericClient, rows: &[Archived]) -> Result<SeriesKeys, ReadError> {
    let series = rows
        .iter()
        .map(|row| int_at(&row.values, 2, "archived series"))
        .collect::<Result<BTreeSet<i64>, _>>()?;
    let mut keys = SeriesKeys::default();
    keys.load(client, series)?;
    Ok(keys)
}

/// Archived trade reports rebuilt into events, `late` saying which of them come from the late
/// events. Reads each file version's availability and header, and each series key, from the
/// store.
///
/// # Errors
/// A query failure, or a row that does not rebuild.
pub fn trades(
    client: &mut impl GenericClient,
    rows: &[(Archived, bool)],
) -> Result<Vec<Recorded<TradeEvent>>, ReadError> {
    let archived: Vec<Archived> = rows.iter().map(|(row, _)| row.clone()).collect();
    let keys = keys(client, &archived)?;
    let versions = rows
        .iter()
        .map(|(row, _)| int_at(&row.values, 0, "archived file version"))
        .collect::<Result<BTreeSet<i64>, _>>()?
        .into_iter()
        .collect::<Vec<_>>();
    let files: BTreeMap<i64, (i64, Vec<String>)> = client
        .query(
            "SELECT file_version_id, available_ns, header FROM ingestion.file_versions
              WHERE file_version_id = ANY($1::bigint[])",
            &[&versions],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, (row.try_get(1)?, row.try_get(2)?))))
        .collect::<Result<_, ReadError>>()?;
    rows.iter()
        .map(|(row, late)| {
            let version = int_at(&row.values, 0, "archived file version")?;
            let (available, header) = files
                .get(&version)
                .ok_or_else(|| stored("archived file version"))?;
            let laid = Laid {
                values: &row.values,
                late: *late,
                available: *available,
                header,
            };
            let trade = rows::trade(&laid, &keys)?;
            Ok(Recorded {
                event: trade.event,
                series: trade.series,
                batch: row.batch,
            })
        })
        .collect()
}

/// Archived quotes rebuilt into events. Reads each series key from the store.
///
/// # Errors
/// A query failure, or a row that does not rebuild.
pub fn quotes(
    client: &mut impl GenericClient,
    rows: &[Archived],
) -> Result<Vec<Recorded<QuoteEvent>>, ReadError> {
    let keys = keys(client, rows)?;
    rows.iter()
        .map(|row| {
            let laid = Laid {
                values: &row.values,
                late: false,
                available: 0,
                header: &[],
            };
            let (series, event) = rows::quote(&laid, &keys)?;
            Ok(Recorded {
                event,
                series,
                batch: row.batch,
            })
        })
        .collect()
}
