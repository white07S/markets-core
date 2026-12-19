//! The one-off backfill of line digests for trade reports stored without one.
//!
//! A cancellation is matched against its original on the whole line: each trade report keeps
//! the digest the parser takes of it (`line_digest`, migration 4). A report committed before
//! migration 4 has none, and the projector and the readers take it from the report's raw line and
//! its file's header whenever they need it. Once raw lines are no longer kept, that is not
//! possible: [`backfill`] takes each such digest once and records it in `market.line_digests`
//! (migration 11), where every reader of trade rows finds it. The event rows stay as committed,
//! so an archive release that holds them is still their copy.
//!
//! Run it before raw lines are dropped, under the `markets_ingest` role, as often as wanted: it
//! writes what is missing and nothing else, one file version per transaction, and can run while
//! the engine projects (a backfilled digest is the one the projector would take of the raw line).

use std::fmt;

use market_ingest::trade_line_digest;
use postgres::Client;

/// What a backfill did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backfilled {
    /// File versions with reports that had no digest.
    pub versions: u64,
    /// Digests written.
    pub written: u64,
    /// Reports left without a digest: their file's header is not a layout the parser reads, so
    /// they repeat no line (and never did), or their raw line is no longer kept.
    pub left: u64,
}

/// Why the backfill stopped. What it wrote before stays written.
#[derive(Debug)]
pub enum BackfillError {
    /// PostgreSQL refused an operation or the connection failed; running it again is safe.
    Database(postgres::Error),
    /// A count does not fit.
    Count,
}

impl From<postgres::Error> for BackfillError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for BackfillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "backfilling line digests: {error}"),
            Self::Count => f.write_str("backfilling line digests: a count overflowed"),
        }
    }
}

impl std::error::Error for BackfillError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Count => None,
        }
    }
}

/// The trade reports of file version `$1` (batch `$2`, received at `$3`) with neither a stored
/// nor a backfilled digest: line, raw line. The partition clock bounds come from the batch's
/// affected ranges and the file's receipt (late rows), as the projector reads a batch.
const MISSING: &str = "
    SELECT t.line::bigint, t.raw_line FROM market.trade_reports t
      JOIN (SELECT min(first_ns) AS first, max(last_ns) AS last FROM ingestion.affected_ranges
             WHERE batch_id = $2 AND stream = 'trade') r ON true
     WHERE t.file_version_id = $1 AND t.batch_id = $2 AND t.line_digest IS NULL
       AND t.chunk_time BETWEEN market.floor_micros(r.first) AND market.floor_micros(r.last)
       AND NOT EXISTS (SELECT 1 FROM market.line_digests d
                        WHERE d.file_version_id = t.file_version_id AND d.line = t.line)
    UNION ALL
    SELECT t.line::bigint, t.raw_line FROM market.late_events t
     WHERE t.stream = 'trade' AND t.file_version_id = $1 AND t.batch_id = $2 AND t.line_digest IS NULL
       AND t.chunk_time = market.floor_micros($3)
       AND NOT EXISTS (SELECT 1 FROM market.line_digests d
                        WHERE d.file_version_id = t.file_version_id AND d.line = t.line)";

/// Records the line digest of every trade report stored without one, from its raw line and its
/// file's header, one file version per transaction. Finding the versions reads every trade
/// report once.
///
/// # Errors
/// [`BackfillError`]; the versions done before it stay done, and running it again goes on.
pub fn backfill(client: &mut Client) -> Result<Backfilled, BackfillError> {
    let versions = client.query(
        "SELECT v.file_version_id, v.batch_id, f.received_ns, f.header FROM (
             SELECT t.file_version_id, t.batch_id FROM market.trade_reports t
              WHERE t.line_digest IS NULL
                AND NOT EXISTS (SELECT 1 FROM market.line_digests d
                                 WHERE d.file_version_id = t.file_version_id AND d.line = t.line)
             UNION
             SELECT t.file_version_id, t.batch_id FROM market.late_events t
              WHERE t.stream = 'trade' AND t.line_digest IS NULL
                AND NOT EXISTS (SELECT 1 FROM market.line_digests d
                                 WHERE d.file_version_id = t.file_version_id AND d.line = t.line)) v
           JOIN ingestion.file_versions f ON f.file_version_id = v.file_version_id
          ORDER BY v.batch_id",
        &[],
    )?;
    let mut done = Backfilled::default();
    for version in versions {
        let (id, batch, received, header): (i64, i64, i64, Option<Vec<String>>) = (
            version.try_get(0)?,
            version.try_get(1)?,
            version.try_get(2)?,
            version.try_get(3)?,
        );
        let header = header.unwrap_or_default();
        let mut tx = client.transaction()?;
        let rows = tx.query(MISSING, &[&id, &batch, &received])?;
        let (mut lines, mut digests) = (Vec::new(), Vec::new());
        for row in &rows {
            let digest = row
                .try_get::<_, Option<String>>(1)?
                .and_then(|raw| trade_line_digest(&header, &raw));
            match digest {
                Some(digest) => {
                    lines.push(row.try_get::<_, i64>(0)?);
                    digests.push(digest.as_bytes().to_vec());
                }
                None => done.left = done.left.checked_add(1).ok_or(BackfillError::Count)?,
            }
        }
        let written = tx.execute(
            "INSERT INTO market.line_digests (file_version_id, line, line_digest)
             SELECT $1, d.line, d.digest FROM unnest($2::bigint[], $3::bytea[]) AS d(line, digest)
             ON CONFLICT DO NOTHING",
            &[&id, &lines, &digests],
        )?;
        tx.commit()?;
        done.versions = done.versions.checked_add(1).ok_or(BackfillError::Count)?;
        done.written = done.written.checked_add(written).ok_or(BackfillError::Count)?;
    }
    Ok(done)
}
