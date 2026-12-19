//! A second copy of every original: each file version's bytes, uploaded from the landing area
//! to S3-compatible object storage and verified there (`docs/DESIGN.md`, section 4, step 2).
//!
//! ```text
//! pending (market_store::originals) ─▶ read from the landing area, checked against the SHA-256
//!   ─▶ claim the first PUT ─▶ PUT if absent ─▶ HEAD ─▶ verify ─▶ record as uploaded
//! ```
//!
//! An original goes to `originals/<feed>/<day>/<file>`, its path under the landing area's root,
//! the key `python/src/markets_core/uploads.py` gives the Python collector's originals: both
//! collectors may share one landing area and one bucket, and a version both kept is one object.
//! An object is never replaced (each PUT is conditional), and it counts as a copy only once
//! [`verify`] accepts what the store says of it: the rule the Python uploader applies too.
//!
//! Nothing here deletes or changes a file of the landing area. A copy there may be removed only
//! once its upload is recorded, and a recorded upload never changes (store migration 13).

mod s3;
pub mod verify;

use std::fmt;

use market_core::UtcNanos;
use market_ingest::{Found, Landing, LandingError};
use market_store::originals::{self, Pending, UploadsError};
use md5::Digest;
use postgres::GenericClient;

pub use crate::s3::{Bucket, BucketError, Put, S3};
pub use crate::verify::{Head, Md5, Refusal, Written, verify};

/// How many pending versions are read from the store at a time.
const PAGE: u16 = 100;

/// After this many failed requests to the bucket in a row, a round ends: the bucket is away, and
/// trying every pending original against it would only wait out each request's deadline.
pub const FAILED_REQUESTS_ENDING_A_ROUND: u32 = 3;

/// The key of an original kept in the landing area at `<feed>/<day>/<file>`.
#[must_use]
pub fn object_key(found: &Found, feed: &market_core::FeedId) -> Option<String> {
    let file = found.path.file_name()?.to_str()?;
    Some(format!("originals/{feed}/{}/{file}", found.date))
}

/// Why one original was not uploaded in a round; it stays pending and is tried again.
#[derive(Debug)]
pub enum Failure {
    /// The original is not in the landing area (under the recorded day, or under any day for a
    /// version whose day was not recorded).
    NotKept,
    /// The landing area could not be read, or the kept bytes do not match the version's SHA-256.
    Landing(LandingError),
    /// The bucket refused a request or did not answer.
    Bucket(BucketError),
    /// The object under the key is not a verified copy of the original.
    Refused {
        /// The object's key.
        key: String,
        /// Why.
        refusal: Refusal,
    },
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotKept => f.write_str("the original is not in the landing area"),
            Self::Landing(error) => error.fmt(f),
            Self::Bucket(error) => error.fmt(f),
            Self::Refused { key, refusal } => write!(f, "{key}: {refusal}"),
        }
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Landing(error) => Some(error),
            Self::Bucket(error) => Some(error),
            Self::Refused { refusal, .. } => Some(refusal),
            Self::NotKept => None,
        }
    }
}

/// What a round did.
#[derive(Debug, Default)]
pub struct Round {
    /// Originals uploaded and verified, and recorded so.
    pub uploaded: u64,
    /// Originals whose first PUT another uploader has claimed and not finished: left to a later
    /// round, which reads that claim.
    pub claimed_elsewhere: u64,
    /// The originals that failed, each with why.
    pub failures: Vec<(Pending, Failure)>,
    /// Whether the round ended before going through every pending original: asked to stop, or
    /// [`FAILED_REQUESTS_ENDING_A_ROUND`] requests to the bucket failed in a row.
    pub cut_short: bool,
}

/// Goes once through every original not uploaded yet, a page at a time, without holding a
/// transaction across a request to the bucket. One that fails is passed over, so it cannot hold
/// up the rest, and is tried again in the next round; `stop` is asked before each.
///
/// For each: its bytes are read from the landing area and checked against the version's SHA-256
/// (a version committed before its day was recorded is looked for under every day of its feed,
/// and the day found is recorded); the first PUT is claimed in the store at `now()` before one
/// is sent, so every object a PUT of ours wrote is newer than the claim; the PUT is sent only if
/// no object is under the key; the object is verified ([`verify`]); and only then is the upload
/// recorded.
///
/// # Errors
/// The store could not be read or written; what was recorded stays.
pub fn upload_pending(
    client: &mut impl GenericClient,
    landing: &Landing,
    bucket: &mut impl Bucket,
    now: impl Fn() -> UtcNanos,
    stop: impl Fn() -> bool,
) -> Result<Round, UploadsError> {
    let mut round = Round::default();
    let mut failed_requests = 0_u32;
    let mut after = None;
    loop {
        let page = originals::pending(client, after, PAGE)?;
        let Some(last) = page.last() else {
            return Ok(round);
        };
        after = Some(last.id);
        for pending in page {
            if stop() || failed_requests >= FAILED_REQUESTS_ENDING_A_ROUND {
                round.cut_short = true;
                return Ok(round);
            }
            match upload_one(client, landing, bucket, &now, &pending)? {
                Ok(Uploaded::Recorded) => {
                    failed_requests = 0;
                    round.uploaded = round.uploaded.saturating_add(1);
                }
                Ok(Uploaded::ClaimedElsewhere) => {
                    round.claimed_elsewhere = round.claimed_elsewhere.saturating_add(1);
                }
                Err(failure) => {
                    if matches!(failure, Failure::Bucket(_)) {
                        failed_requests = failed_requests.saturating_add(1);
                    } else if matches!(failure, Failure::Refused { .. }) {
                        // The bucket answered.
                        failed_requests = 0;
                    }
                    round.failures.push((pending, failure));
                }
            }
        }
    }
}

enum Uploaded {
    Recorded,
    ClaimedElsewhere,
}

/// One original. The outer error is the store's, which ends the round; the inner one is this
/// original's.
fn upload_one(
    client: &mut impl GenericClient,
    landing: &Landing,
    bucket: &mut impl Bucket,
    now: &impl Fn() -> UtcNanos,
    pending: &Pending,
) -> Result<Result<Uploaded, Failure>, UploadsError> {
    let (found, bytes) = match kept(landing, pending) {
        Ok(Some(kept)) => kept,
        Ok(None) => return Ok(Err(Failure::NotKept)),
        Err(error) => return Ok(Err(Failure::Landing(error))),
    };
    if pending.landed_on.is_none() {
        originals::record_landing(client, pending.id, found.date)?;
    }
    let Some(key) = object_key(&found, &pending.feed) else {
        return Ok(Err(Failure::NotKept));
    };
    let claimed = match pending.put {
        Some(claimed) => claimed,
        None => match originals::claim_put(client, pending.id, now())? {
            Some(claimed) => claimed,
            None => return Ok(Ok(Uploaded::ClaimedElsewhere)),
        },
    };
    let md5: Md5 = md5::Md5::digest(&bytes).into();
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let written = match bucket.put_new(&key, &bytes, pending.sha256, md5) {
        Ok(Put::Created) => Written::ByOurPut,
        // The object may be ours, from a PUT whose answer or record was lost, or older.
        Ok(Put::Exists) => Written::Before { claimed },
        Err(error) => return Ok(Err(Failure::Bucket(error))),
    };
    let head = match bucket.head(&key) {
        Ok(head) => head,
        Err(error) => return Ok(Err(Failure::Bucket(error))),
    };
    if let Err(refusal) = verify(&head, pending.sha256, md5, size, written) {
        return Ok(Err(Failure::Refused { key, refusal }));
    }
    originals::record_uploaded(client, pending.id, &key, now())?;
    Ok(Ok(Uploaded::Recorded))
}

/// The original of `pending` in the landing area, and its bytes, checked against its SHA-256:
/// under its recorded day, or, without one, under the first day of its feed that holds it.
fn kept(landing: &Landing, pending: &Pending) -> Result<Option<(Found, Vec<u8>)>, LandingError> {
    let days = match pending.landed_on {
        Some(day) => vec![day],
        None => landing.days_with(&pending.feed, &pending.name)?,
    };
    let mut mismatch = None;
    for day in days {
        let Some(found) = landing.version(&pending.feed, day, &pending.name, pending.sha256)? else {
            continue;
        };
        match Landing::read(&found) {
            Ok((bytes, _)) => return Ok(Some((found, bytes))),
            // Under a day not recorded, another file of the same name may be there.
            Err(error @ LandingError::Mismatch(_)) if pending.landed_on.is_none() => mismatch = Some(error),
            Err(error) => return Err(error),
        }
    }
    mismatch.map_or(Ok(None), Err)
}
