//! The upload of each file version's original to object storage, as the store records it
//! (`ingestion.original_uploads`, migration 13). `market-originals` does the uploading; this
//! module owns the table.
//!
//! The ledger writes one row per file version in the commit that claims it ([`crate::ledger`]),
//! with the landing area's day folder of the original. From there:
//!
//! ```text
//! pending ─▶ landing day found (versions committed before migration 13) ─▶ first PUT claimed
//!         ─▶ remote checksum verified: uploaded, with the object's key
//! ```
//!
//! Each step is recorded once and never changes afterwards (the table's trigger refuses it): a
//! verified upload stays verified, so a landing area's copy, once its upload is verified, never
//! becomes the only one again.

use std::fmt;

use market_core::{FeedId, FileName, FileVersionId, Sha256, UtcNanos};
use market_ingest::FileDate;
use postgres::GenericClient;

/// A file version whose original is not uploaded yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// The version.
    pub id: FileVersionId,
    /// Its feed.
    pub feed: FeedId,
    /// Its logical name.
    pub name: FileName,
    /// The SHA-256 of its bytes.
    pub sha256: Sha256,
    /// The landing area's day folder of its original; `None` until found for a version
    /// committed before the store recorded it.
    pub landed_on: Option<FileDate>,
    /// When its first PUT was claimed, if it was.
    pub put: Option<UtcNanos>,
}

/// How many originals of a feed wait for their upload, and the received time of the oldest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backlog {
    /// File versions whose original is not verified in object storage.
    pub pending: u64,
    /// When this system first held the bytes of the oldest of them.
    pub oldest_received: Option<UtcNanos>,
}

/// Why the upload records could not be read or written.
#[derive(Debug)]
pub enum UploadsError {
    /// PostgreSQL refused an operation or the connection failed.
    Database(postgres::Error),
    /// A stored value is outside its type.
    Stored(&'static str),
}

impl From<postgres::Error> for UploadsError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for UploadsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "original uploads: {error}"),
            Self::Stored(what) => write!(f, "original uploads: a stored {what} is not valid"),
        }
    }
}

impl std::error::Error for UploadsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Stored(_) => None,
        }
    }
}

/// Up to `limit` versions not uploaded yet, after `after`, in id order: one page, so a caller
/// can go through every pending version without holding a transaction across its uploads.
///
/// # Errors
/// The store cannot be read, or holds a value outside its type.
pub fn pending(
    client: &mut impl GenericClient,
    after: Option<FileVersionId>,
    limit: u16,
) -> Result<Vec<Pending>, UploadsError> {
    let rows = client.query(
        "SELECT u.file_version_id, f.feed_id::text, f.logical_name::text, f.sha256,
                to_char(u.landed_on, 'YYYY-MM-DD'), u.put_ns
           FROM ingestion.original_uploads u
           JOIN ingestion.file_versions f USING (file_version_id)
          WHERE u.uploaded_ns IS NULL AND u.file_version_id > $1
          ORDER BY u.file_version_id
          LIMIT $2",
        &[&after.map_or(0, FileVersionId::get), &i64::from(limit)],
    )?;
    rows.iter()
        .map(|row| {
            let sha256: Vec<u8> = row.try_get(3)?;
            let landed_on: Option<String> = row.try_get(4)?;
            Ok(Pending {
                id: FileVersionId::new(row.try_get(0)?)
                    .map_err(|_| UploadsError::Stored("file version id"))?,
                feed: FeedId::parse(row.try_get(1)?).map_err(|_| UploadsError::Stored("feed"))?,
                name: FileName::parse(row.try_get(2)?).map_err(|_| UploadsError::Stored("file name"))?,
                sha256: Sha256::from_bytes(sha256.try_into().map_err(|_| UploadsError::Stored("SHA-256"))?),
                landed_on: landed_on
                    .map(|day| FileDate::parse(&day))
                    .transpose()
                    .map_err(|_| UploadsError::Stored("landing day"))?,
                put: row.try_get::<_, Option<i64>>(5)?.map(UtcNanos::from_nanos),
            })
        })
        .collect()
}

/// Records the landing day of `id`'s original, found in the landing area, where none is
/// recorded yet; one already recorded stays.
///
/// # Errors
/// The store cannot be written.
pub fn record_landing(
    client: &mut impl GenericClient,
    id: FileVersionId,
    day: FileDate,
) -> Result<(), UploadsError> {
    client.execute(
        "UPDATE ingestion.original_uploads SET landed_on = $2::text::date
          WHERE file_version_id = $1 AND landed_on IS NULL",
        &[&id.get(), &day.to_string()],
    )?;
    Ok(())
}

/// Claims the first PUT of `id`'s original at `now`, committed before any PUT is sent, so that
/// every object a PUT of ours writes is newer than the claim. `None` when it is claimed already
/// or uploaded: another uploader got there first, and only a later round, which reads its
/// claim, may go on.
///
/// # Errors
/// The store cannot be written.
pub fn claim_put(
    client: &mut impl GenericClient,
    id: FileVersionId,
    now: UtcNanos,
) -> Result<Option<UtcNanos>, UploadsError> {
    let row = client.query_opt(
        "UPDATE ingestion.original_uploads SET put_ns = $2
          WHERE file_version_id = $1 AND put_ns IS NULL AND uploaded_ns IS NULL
          RETURNING put_ns",
        &[&id.get(), &now.nanos()],
    )?;
    Ok(row
        .map(|row| row.try_get::<_, i64>(0))
        .transpose()?
        .map(UtcNanos::from_nanos))
}

/// Records `id`'s original as uploaded to `key` and verified there, at `now`. False when it was
/// recorded already (by another uploader), which changes nothing.
///
/// # Errors
/// The store cannot be written, or refuses: the landing day and the first PUT must be recorded.
pub fn record_uploaded(
    client: &mut impl GenericClient,
    id: FileVersionId,
    key: &str,
    now: UtcNanos,
) -> Result<bool, UploadsError> {
    let updated = client.execute(
        "UPDATE ingestion.original_uploads SET uploaded_ns = $2, object_key = $3
          WHERE file_version_id = $1 AND uploaded_ns IS NULL",
        &[&id.get(), &now.nanos(), &key],
    )?;
    Ok(updated > 0)
}

/// How many of `feed`'s originals wait for their upload, and the oldest's received time.
///
/// # Errors
/// The store cannot be read.
pub fn backlog(client: &mut impl GenericClient, feed: &FeedId) -> Result<Backlog, postgres::Error> {
    let row = client.query_one(
        "SELECT count(*), min(f.received_ns)
           FROM ingestion.original_uploads u
           JOIN ingestion.file_versions f USING (file_version_id)
          WHERE u.uploaded_ns IS NULL AND f.feed_id = $1::text",
        &[&feed.as_str()],
    )?;
    Ok(Backlog {
        pending: row.try_get::<_, i64>(0)?.unsigned_abs(),
        oldest_received: row.try_get::<_, Option<i64>>(1)?.map(UtcNanos::from_nanos),
    })
}
