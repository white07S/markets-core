//! When an object in the bucket counts as a verified copy of an original: the rule of
//! `python/src/markets_core/s3.py` (`Bucket.verify`), which the Python collector applies to its
//! own uploads, so both accept and refuse the same objects.
//!
//! Not every S3-compatible store keeps the SHA-256 a PUT sends (`x-amz-checksum-sha256`), so an
//! object is checked by the strongest evidence its store gives:
//!
//! 1. its length is the original's;
//! 2. no `x-amz-meta-sha256` it carries names another digest;
//! 3. the store's own SHA-256, when it returns one, is the original's;
//! 4. without that, its ETag is the MD5 of the original's bytes, which a store gives for an
//!    object written by one single-part PUT (the PUT sent `Content-MD5`, which every store
//!    checks), and then it must carry `x-amz-meta-sha256` naming the original's digest, unless
//!    it was written before the first PUT of ours was claimed, by more than [`CLOCK_MARGIN`]:
//!    only an object older than our writes may predate that metadata.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use market_core::{Sha256, UtcNanos};

/// How much older than the claim of the first PUT an object without `x-amz-meta-sha256` must be
/// to count as written before it. The store stamps Last-Modified and the uploader stamps the
/// claim, each by its own clock; the margin keeps clock skew from passing our own PUT off as an
/// older object.
pub const CLOCK_MARGIN: Duration = Duration::from_secs(3600);

/// The MD5 of an original's bytes.
pub type Md5 = [u8; 16];

/// What a HEAD of the object answered, as far as the rule reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Head {
    /// `Content-Length`.
    pub length: Option<u64>,
    /// `ETag`, as sent (quoted or not).
    pub etag: Option<String>,
    /// `x-amz-checksum-sha256`, base64, when the store keeps the SHA-256 a PUT sent.
    pub checksum_sha256: Option<String>,
    /// Every value of `x-amz-meta-sha256` (header names are case-insensitive, so a store may
    /// answer more than one).
    pub stated_sha256: Vec<String>,
    /// `Last-Modified`, if it was there and an HTTP date.
    pub last_modified: Option<UtcNanos>,
}

/// How the object came to be under its key, as far as the uploader knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    /// A PUT of ours, sent only if no object was there, created it.
    ByOurPut,
    /// An object was there already (the PUT was refused with 412): maybe one of ours whose
    /// answer was lost, maybe one written before the first PUT of ours was claimed at `claimed`.
    Before {
        /// When the first PUT was claimed, before any was sent.
        claimed: UtcNanos,
    },
}

/// Why the object is not a verified copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Its length is missing or not the original's.
    Size,
    /// Its `x-amz-meta-sha256` names another digest.
    MetadataDiffers,
    /// The store's SHA-256 is not base64 of 32 bytes (a multipart object's composite checksum,
    /// say).
    InvalidChecksum,
    /// The store's SHA-256 is not the original's.
    ChecksumDiffers,
    /// No SHA-256 from the store, and the ETag is not the MD5 of the original.
    EtagNotMd5,
    /// No SHA-256 from the store and no `x-amz-meta-sha256`, on an object that is not older
    /// than our writes.
    NoMetadataAfterPut,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Size => "the object's size is missing or different",
            Self::MetadataDiffers => "the object's x-amz-meta-sha256 differs",
            Self::InvalidChecksum => "the store's SHA-256 is not valid",
            Self::ChecksumDiffers => "the store's SHA-256 differs",
            Self::EtagNotMd5 => "no SHA-256 from the store and the ETag is not the MD5",
            Self::NoMetadataAfterPut => "no SHA-256 from the store and no x-amz-meta-sha256 after a PUT",
        })
    }
}

impl std::error::Error for Refusal {}

/// Whether the object `head` describes is a verified copy of the original of `size` bytes with
/// these digests, written as `written` says. `md5` must come from the same bytes as `sha256`.
///
/// # Errors
/// The first [`Refusal`] that applies, in the order of the module's rule.
pub fn verify(head: &Head, sha256: Sha256, md5: Md5, size: u64, written: Written) -> Result<(), Refusal> {
    if head.length != Some(size) {
        return Err(Refusal::Size);
    }
    let hex = sha256.to_string();
    if head.stated_sha256.iter().any(|stated| *stated != hex) {
        return Err(Refusal::MetadataDiffers);
    }
    if let Some(checksum) = &head.checksum_sha256 {
        let remote = STANDARD.decode(checksum).map_err(|_| Refusal::InvalidChecksum)?;
        if remote.len() != 32 {
            return Err(Refusal::InvalidChecksum);
        }
        return if remote == sha256.as_bytes() {
            Ok(())
        } else {
            Err(Refusal::ChecksumDiffers)
        };
    }
    let etag = head
        .etag
        .as_deref()
        .unwrap_or("")
        .trim_matches('"')
        .to_ascii_lowercase();
    if etag != hex_of(&md5) {
        return Err(Refusal::EtagNotMd5);
    }
    if head.stated_sha256.is_empty() && !older(head.last_modified, written) {
        return Err(Refusal::NoMetadataAfterPut);
    }
    Ok(())
}

/// Whether an object last modified at `modified` was written more than [`CLOCK_MARGIN`] before
/// the first PUT was claimed. Never for an object our PUT created, nor without a time.
fn older(modified: Option<UtcNanos>, written: Written) -> bool {
    let Written::Before { claimed } = written else {
        return false;
    };
    let margin = i64::try_from(CLOCK_MARGIN.as_nanos()).unwrap_or(i64::MAX);
    modified.is_some_and(|modified| modified.nanos() < claimed.nanos().saturating_sub(margin))
}

/// Lower-case hexadecimal.
pub(crate) fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use market_core::{Sha256, UtcNanos};
    use md5::Digest;

    use super::{Head, Md5, Refusal, Written, hex_of, verify};

    const CONTENT: &[u8] = b"original\r\n";
    const HOUR: i64 = 3_600_000_000_000;
    /// When the first PUT was claimed.
    const CLAIMED: i64 = 1_767_700_800_000_000_000;

    fn sha256() -> Sha256 {
        Sha256::from_bytes(sha2::Sha256::digest(CONTENT).into())
    }

    fn md5() -> Md5 {
        md5::Md5::digest(CONTENT).into()
    }

    fn head() -> Head {
        Head {
            length: Some(10),
            ..Head::default()
        }
    }

    fn checked(head: &Head, written: Written) -> Result<(), Refusal> {
        verify(head, sha256(), md5(), 10, written)
    }

    const BEFORE: Written = Written::Before {
        claimed: UtcNanos::from_nanos(CLAIMED),
    };

    /// The cases of `python/tests/test_uploads.py`
    /// (`test_a_successful_put_is_insufficient_without_a_matching_head`), each refused alike.
    #[test]
    fn a_head_that_does_not_match_is_refused() {
        let checksum = STANDARD.encode(sha256().as_bytes());
        let md5 = format!("\"{}\"", hex_of(&md5()));
        let with = |change: &dyn Fn(&mut Head)| {
            let mut head = head();
            change(&mut head);
            head
        };
        for (head, refusal) in [
            (head(), Refusal::EtagNotMd5),
            (
                with(&|h| h.checksum_sha256 = Some("wrong".to_owned())),
                Refusal::InvalidChecksum,
            ),
            (
                with(&|h| h.checksum_sha256 = Some(STANDARD.encode([0_u8; 32]))),
                Refusal::ChecksumDiffers,
            ),
            // A composite checksum of a multipart object is not one SHA-256.
            (
                with(&|h| h.checksum_sha256 = Some(format!("{checksum}-2"))),
                Refusal::InvalidChecksum,
            ),
            (
                with(&|h| h.checksum_sha256 = Some(STANDARD.encode([0_u8; 20]))),
                Refusal::InvalidChecksum,
            ),
            (
                with(&|h| {
                    h.length = Some(0);
                    h.checksum_sha256 = Some(checksum.clone());
                }),
                Refusal::Size,
            ),
            (
                with(&|h| {
                    h.length = None;
                    h.checksum_sha256 = Some(checksum.clone());
                }),
                Refusal::Size,
            ),
            (
                with(&|h| {
                    h.length = Some(0);
                    h.etag = Some(md5.clone());
                }),
                Refusal::Size,
            ),
            (
                with(&|h| h.etag = Some("\"0123\"".to_owned())),
                Refusal::EtagNotMd5,
            ),
            (
                with(&|h| h.etag = Some(format!("\"{}-1\"", hex_of(&super::tests::md5())))),
                Refusal::EtagNotMd5,
            ),
            (
                with(&|h| {
                    h.etag = Some(md5.clone());
                    h.stated_sha256 = vec!["0".repeat(64)];
                }),
                Refusal::MetadataDiffers,
            ),
            (
                with(&|h| {
                    h.checksum_sha256 = Some(checksum.clone());
                    h.stated_sha256 = vec!["0".repeat(64)];
                }),
                Refusal::MetadataDiffers,
            ),
            // Our PUT succeeded, so the metadata must be there; only older objects may lack it.
            (with(&|h| h.etag = Some(md5.clone())), Refusal::NoMetadataAfterPut),
            (
                with(&|h| {
                    h.etag = Some(md5.clone());
                    h.stated_sha256 = vec![sha256().to_string(), "0".repeat(64)];
                }),
                Refusal::MetadataDiffers,
            ),
            // Upper-case hex is another text than the digest the uploader writes.
            (
                with(&|h| {
                    h.etag = Some(md5.clone());
                    h.stated_sha256 = vec![sha256().to_string().to_uppercase()];
                }),
                Refusal::MetadataDiffers,
            ),
        ] {
            assert_eq!(checked(&head, Written::ByOurPut), Err(refusal), "{head:?}");
        }
    }

    #[test]
    fn the_stores_sha256_or_the_md5_etag_with_metadata_verifies() {
        let mut by_checksum = head();
        by_checksum.checksum_sha256 = Some(STANDARD.encode(sha256().as_bytes()));
        assert_eq!(checked(&by_checksum, Written::ByOurPut), Ok(()));
        by_checksum.stated_sha256 = vec![sha256().to_string()];
        assert_eq!(checked(&by_checksum, BEFORE), Ok(()));
        // A store that returns the SHA-256 needs no metadata, also for an object found there.
        by_checksum.stated_sha256.clear();
        by_checksum.last_modified = Some(UtcNanos::from_nanos(CLAIMED + HOUR));
        assert_eq!(checked(&by_checksum, BEFORE), Ok(()));

        for etag in [
            hex_of(&md5()),
            format!("\"{}\"", hex_of(&md5())),
            format!("\"{}\"", hex_of(&md5()).to_uppercase()),
        ] {
            let by_etag = Head {
                etag: Some(etag),
                stated_sha256: vec![sha256().to_string()],
                ..head()
            };
            assert_eq!(checked(&by_etag, Written::ByOurPut), Ok(()), "{by_etag:?}");
            assert_eq!(checked(&by_etag, BEFORE), Ok(()), "{by_etag:?}");
        }
    }

    /// An object found under the key without the metadata passes only if it is older than the
    /// claim of the first PUT by more than the margin: then no PUT of ours wrote it.
    #[test]
    fn only_an_older_object_may_lack_the_metadata() {
        let at = |modified: Option<i64>| Head {
            etag: Some(hex_of(&md5())),
            last_modified: modified.map(UtcNanos::from_nanos),
            ..head()
        };
        assert_eq!(checked(&at(Some(CLAIMED - 2 * HOUR)), BEFORE), Ok(()));
        assert_eq!(checked(&at(Some(CLAIMED - HOUR - 1)), BEFORE), Ok(()));
        for modified in [
            Some(CLAIMED - HOUR),
            Some(CLAIMED - 1),
            Some(CLAIMED + HOUR),
            None,
        ] {
            assert_eq!(
                checked(&at(modified), BEFORE),
                Err(Refusal::NoMetadataAfterPut),
                "{modified:?}"
            );
        }
        // Our own PUT created it: however old the store says it is, the metadata must be there.
        assert_eq!(
            checked(&at(Some(CLAIMED - 2 * HOUR)), Written::ByOurPut),
            Err(Refusal::NoMetadataAfterPut)
        );
    }
}
