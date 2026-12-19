//! Reads the archive's verified releases for `market-query` (`docs/DESIGN.md`, sections 8 and 9).
//!
//! `markets-archive` publishes each release as Parquet files, one per event table and UTC day,
//! and records them in the store (`ingestion.releases`, `ingestion.release_files`) in the
//! transaction that moves the release head B. [`Lake`] reads that manifest, never the DuckLake
//! catalog, and implements [`market_query::Archive`]:
//!
//! - **Trade reports** are located through `market.trade_lifecycle`, which the store keeps when
//!   event chunks are evicted: by series and time for a request, by feed and transaction id for
//!   their chains. Only the files that hold them are fetched (the release that holds the
//!   report's batch, its table, its UTC day), and every located report must be found.
//! - **Quotes** are found by distribution time: the quote files of the days in the range, and the
//!   late-event files whose quotes' distribution times, recorded in the manifest, meet it.
//! - Every object is fetched in the version `markets-archive` recorded as retained (once it
//!   has), so a newer version or a delete marker under its key changes nothing; it is checked
//!   against the manifest's length and SHA-256 before it is read, and its rows are rebuilt into
//!   events by the store's own rules (`market_store::release`).
//!
//! A release reads with the archive's own connection to the store (`markets_read`); what it
//! reads there (the manifest, where reports are, file versions and series keys) does not change
//! once B has passed it.

mod file;
pub mod objects;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use market_core::{BatchId, FeedId, FileVersionId, QuoteEvent, SeriesId, TradeEvent, TransactionId};
use market_engine::knowledge::Recorded;
use market_query::{Archive, Basis, Batches, Rows, SeriesSet, TimeRange};
use market_store::recent::{ReadError, ReportClock};
use market_store::release::{
    self, Archived, EventTable, Located, Manifest, QUOTE_COLUMNS, ReleaseFile, TRADE_COLUMNS, Value,
};
use postgres::Client;

use crate::file::Unread;
pub use crate::objects::{Objects, S3, S3Error};

const DAY_NS: i64 = 86_400_000_000_000;

/// Why the archive could not be read.
#[derive(Debug)]
pub enum LakeError {
    /// No release ending at this batch is recorded.
    NoRelease(BatchId),
    /// The store could not be read, or what it records is not whole.
    Store(ReadError),
    /// An object could not be fetched.
    Object {
        /// Its key.
        key: String,
        /// Why.
        error: Box<dyn std::error::Error + Send + Sync>,
    },
    /// An object is not the one the manifest records: its length or digest differs.
    Changed {
        /// Its key.
        key: String,
    },
    /// An object is not Parquet as the publisher writes it.
    Format {
        /// Its key.
        key: String,
        /// What was wrong.
        what: String,
    },
    /// The store locates a trade report in a batch of the release, but the release lists no file
    /// for it, or the file does not hold it.
    Missing {
        /// The report's file version.
        file_version: FileVersionId,
        /// Its line.
        line: i64,
    },
}

impl From<ReadError> for LakeError {
    fn from(error: ReadError) -> Self {
        Self::Store(error)
    }
}

impl fmt::Display for LakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRelease(last) => write!(f, "no release ending at batch {} is recorded", last.get()),
            Self::Store(error) => error.fmt(f),
            Self::Object { key, error } => write!(f, "archive object {key}: {error}"),
            Self::Changed { key } => write!(f, "archive object {key} is not the one its release records"),
            Self::Format { key, what } => write!(f, "archive object {key}: {what}"),
            Self::Missing { file_version, line } => write!(
                f,
                "the release does not hold line {line} of file version {}, which the store places in it",
                file_version.get()
            ),
        }
    }
}

impl std::error::Error for LakeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Object { error, .. } => Some(error.as_ref()),
            Self::NoRelease(_) | Self::Changed { .. } | Self::Format { .. } | Self::Missing { .. } => None,
        }
    }
}

/// The archive: its manifest and locations read through `client` (read access, `markets_read`),
/// its files fetched from `objects`.
pub struct Lake<O> {
    client: Client,
    objects: O,
}

impl<O: Objects> Lake<O> {
    /// Reads the store through `client` and the files from `objects`.
    pub const fn new(client: Client, objects: O) -> Self {
        Self { client, objects }
    }
}

impl<O: Objects> Archive for Lake<O> {
    type Error = LakeError;
    type Release<'a>
        = Release<'a, O>
    where
        O: 'a;

    fn release(&mut self, last: BatchId) -> Result<Release<'_, O>, LakeError> {
        let manifest = release::manifest(&mut self.client, last)?.ok_or(LakeError::NoRelease(last))?;
        Ok(Release {
            lake: self,
            manifest,
            last,
        })
    }
}

/// One release: the rows of every batch up to `last`.
pub struct Release<'a, O> {
    lake: &'a mut Lake<O>,
    manifest: Manifest,
    last: BatchId,
}

/// The batches of `batches` this release holds, as bounds for the store.
fn held(batches: Batches, last: BatchId) -> Option<(Option<BatchId>, BatchId)> {
    let upto = batches.last().min(last);
    (batches.after() < Some(upto)).then_some((batches.after(), upto))
}

/// Whether the release `(first, last)` holds a batch of `(after, upto]`.
fn meets((first, last): (BatchId, BatchId), (after, upto): (Option<BatchId>, BatchId)) -> bool {
    Some(last) > after && first <= upto
}

/// The UTC day of `at`, in days since 1970-01-01.
const fn day_of(at: i64) -> i64 {
    at.div_euclid(DAY_NS)
}

impl<O: Objects> Release<'_, O> {
    /// The rows `keep` keeps of `file`, with the values of `columns`.
    fn read(
        &mut self,
        file: &ReleaseFile,
        columns: &[&str],
        keep: impl Fn(&[Value], BatchId, Option<&str>) -> bool,
    ) -> Result<Vec<file::FileRow>, LakeError> {
        let key = file.key.clone();
        let bytes = self
            .lake
            .objects
            .get(&file.key, file.version.as_deref(), file.bytes)
            .map_err(|error| LakeError::Object {
                key: key.clone(),
                error: Box::new(error),
            })?;
        let unread = |unread: Unread| match unread {
            Unread::Length(_) | Unread::Digest => LakeError::Changed { key: key.clone() },
            Unread::Format(what) => LakeError::Format {
                key: key.clone(),
                what,
            },
        };
        file::check(&bytes, file.bytes, &file.sha256).map_err(unread)?;
        file::rows(bytes, columns, keep).map_err(unread)
    }

    /// The located trade reports, each read from the file that holds it.
    fn trades(&mut self, located: Vec<Located>) -> Result<Vec<Recorded<TradeEvent>>, LakeError> {
        let mut by_file: BTreeMap<(BatchId, EventTable, i64), BTreeSet<(i64, i64)>> = BTreeMap::new();
        for at in &located {
            let release = self
                .manifest
                .releases
                .iter()
                .find(|(first, last)| *first <= at.batch && at.batch <= *last)
                .ok_or(LakeError::Missing {
                    file_version: at.file_version,
                    line: at.line,
                })?;
            let table = if at.late {
                EventTable::LateEvents
            } else {
                EventTable::TradeReports
            };
            by_file
                .entry((release.1, table, at.day))
                .or_default()
                .insert((at.file_version.get(), at.line));
        }
        let mut rows: Vec<(Archived, bool)> = Vec::new();
        for ((release, table, day), wanted) in by_file {
            let Some(file) = self
                .manifest
                .files
                .iter()
                .find(|file| file.release.1 == release && file.table == table && file.day == day)
                .cloned()
            else {
                let (version, line) = wanted.first().copied().unwrap_or_default();
                return Err(LakeError::Missing {
                    file_version: FileVersionId::new(version).map_err(ReadError::from)?,
                    line,
                });
            };
            let found = self.read(&file, &TRADE_COLUMNS, |values, _, stream| {
                let key = match (values.first(), values.get(1)) {
                    (Some(Value::Int(version)), Some(Value::Int(line))) => (*version, *line),
                    _ => return false,
                };
                stream.is_none_or(|stream| stream == "trade") && wanted.contains(&key)
            })?;
            if found.len() != wanted.len() {
                let seen: BTreeSet<(i64, i64)> = found
                    .iter()
                    .filter_map(
                        |row| match (row.archived.values.first(), row.archived.values.get(1)) {
                            (Some(Value::Int(version)), Some(Value::Int(line))) => Some((*version, *line)),
                            _ => None,
                        },
                    )
                    .collect();
                let (version, line) = wanted.difference(&seen).next().copied().unwrap_or_default();
                return Err(LakeError::Missing {
                    file_version: FileVersionId::new(version).map_err(ReadError::from)?,
                    line,
                });
            }
            let late = table == EventTable::LateEvents;
            rows.extend(found.into_iter().map(|row| (row.archived, late)));
        }
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        Ok(release::trades(&mut self.lake.client, &rows)?)
    }
}

impl<O: Objects> Rows for Release<'_, O> {
    type Error = LakeError;

    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, LakeError> {
        let Some(bounds) = held(batches, self.last) else {
            return Ok(Vec::new());
        };
        let clock = match basis {
            Basis::Effective => ReportClock::Bar,
            Basis::AsPublished => ReportClock::Published,
        };
        let located = release::report_locations(
            &mut self.lake.client,
            &series.to_vec(),
            (range.start(), range.end()),
            clock,
            bounds,
        )?;
        self.trades(located)
    }

    fn chains(
        &mut self,
        chains: &[(FeedId, TransactionId)],
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, LakeError> {
        let Some(bounds) = held(batches, self.last) else {
            return Ok(Vec::new());
        };
        let located = release::chain_locations(&mut self.lake.client, chains, bounds)?;
        self.trades(located)
    }

    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        batches: Batches,
    ) -> Result<Vec<Recorded<QuoteEvent>>, LakeError> {
        let Some(bounds) = held(batches, self.last) else {
            return Ok(Vec::new());
        };
        let (start, end) = (range.start().nanos(), range.end().nanos());
        let days = day_of(start)..=day_of(end.saturating_sub(1));
        let files: Vec<ReleaseFile> = self
            .manifest
            .files
            .iter()
            .filter(|file| meets(file.release, bounds))
            .filter(|file| match file.table {
                EventTable::QuoteEvents => days.contains(&file.day),
                EventTable::LateEvents => file
                    .quotes
                    .is_some_and(|(first, last)| first.nanos() < end && last.nanos() >= start),
                EventTable::TradeReports => false,
            })
            .cloned()
            .collect();
        let (after, upto) = bounds;
        let mut rows = Vec::new();
        for file in files {
            let found = self.read(&file, &QUOTE_COLUMNS, |values, batch, stream| {
                let in_range = matches!(values.get(6), Some(Value::Int(at)) if *at >= start && *at < end);
                let named = matches!(values.get(2), Some(Value::Int(id))
                    if SeriesId::new(*id).is_ok_and(|id| series.contains(id)));
                stream.is_none_or(|stream| stream == "quote")
                    && in_range
                    && named
                    && Some(batch) > after
                    && batch <= upto
            })?;
            rows.extend(found.into_iter().map(|row| row.archived));
        }
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        Ok(release::quotes(&mut self.lake.client, &rows)?)
    }
}
