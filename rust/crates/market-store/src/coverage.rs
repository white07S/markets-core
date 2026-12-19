//! Read-only coverage and progress from the v2 ledger.

use std::fmt;

use market_core::{BatchId, FeedId, IdError};
use market_engine::{
    coverage::coverage_of,
    metrics::{FeedMetrics, HeadReader},
};
use market_ingest::{FeedUsage, FileDate, MinuteFile};
use postgres::GenericClient;

/// Ledger reads for a scrape. Supply a read-only REPEATABLE READ transaction
/// to keep every feed and both heads on the same committed snapshot.
pub struct Reader<'a, C>(pub &'a mut C);

/// Why a ledger snapshot could not be read.
#[derive(Debug)]
pub enum ReadError {
    /// PostgreSQL rejected an operation.
    Database(postgres::Error),
    /// A stored batch id was invalid.
    Id(IdError),
    /// The rejection count does not fit in a u64.
    Rejections,
}

impl From<postgres::Error> for ReadError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "reading coverage: {error}"),
            Self::Id(error) => error.fmt(f),
            Self::Rejections => f.write_str("rejection count out of range"),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Rejections => None,
        }
    }
}

impl<C: GenericClient> HeadReader for Reader<'_, C> {
    type Error = ReadError;

    fn heads(&mut self) -> Result<(Option<BatchId>, Option<BatchId>), ReadError> {
        let row = self
            .0
            .query_one("SELECT ingested, projected FROM ingestion.heads", &[])?;
        let head = |column: &str| -> Result<Option<BatchId>, ReadError> {
            row.try_get::<_, Option<i64>>(column)?
                .map(BatchId::new)
                .transpose()
                .map_err(ReadError::Id)
        };
        Ok((head("ingested")?, head("projected")?))
    }
}

impl<C: GenericClient> Reader<'_, C> {
    /// Combine one DMD feed's committed file minutes and rejected rows for
    /// `day`, and its originals waiting for their upload, with its live
    /// scheduler sample. Receipt and event times can be
    /// on different days from the file. Only a parsed file has a header.
    ///
    /// # Errors
    /// A query failure or an unrepresentable count fails the whole sample.
    pub fn feed_day(
        &mut self,
        feed: &FeedId,
        day: FileDate,
        usage: FeedUsage,
    ) -> Result<FeedMetrics, ReadError> {
        // Narrow by the date in the logical name, then use the adapter's
        // parser to recognise actual minute files (excluding daily archives).
        let rows = self.0.query(
            "SELECT f.logical_name::text, b.accepted, b.rejected
               FROM ingestion.file_versions f
               JOIN ingestion.batches b USING (file_version_id)
              WHERE f.feed_id = $1::text AND strpos(f.logical_name, $2) > 0
                AND cardinality(f.header) > 0",
            &[&feed.as_str(), &format!("-{day}T")],
        )?;
        let mut files = Vec::with_capacity(rows.len());
        let mut rejections = 0_u64;
        for row in &rows {
            let Some(file) = MinuteFile::parse(row.try_get("logical_name")?) else {
                continue;
            };
            let accepted: i64 = row.try_get("accepted")?;
            let rejected =
                u64::try_from(row.try_get::<_, i64>("rejected")?).map_err(|_| ReadError::Rejections)?;
            files.push((file.start, accepted > 0 || rejected > 0));
            rejections = rejections.checked_add(rejected).ok_or(ReadError::Rejections)?;
        }
        let originals = crate::originals::backlog(self.0, feed)?;
        Ok(FeedMetrics {
            coverage: coverage_of(files),
            rejections,
            discovered_at: usage.discovered_at,
            queue_bytes: usage.queue_bytes,
            pending_originals: originals.pending,
            oldest_pending_original: originals.oldest_received,
        })
    }
}
