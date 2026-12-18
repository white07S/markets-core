//! Codes and ids: each accepted only in its exact allocated form.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    reason = "tests compute expected values on small inputs"
)]

use market_core::{
    BatchId, CodeError, Currency, FeedId, FileVersionId, FlagCode, IdError, IdScheme, InstrumentCode, Isin,
    LineNumber, Mic, SeriesId, Sha256, SourceError, TransactionId, Upi, VenueBookId,
};
use proptest::prelude::*;

#[test]
fn isin_check_digit_is_verified() {
    // Published examples of the ISIN check digit.
    for valid in ["US0378331005", "AU0000XVGZA3", "GB0002634946"] {
        assert!(Isin::parse(valid).is_ok(), "{valid}");
    }
    assert_eq!(Isin::parse("US0378331006"), Err(CodeError::CheckDigit));
    assert_eq!(
        Isin::parse("us0378331005"),
        Err(CodeError::Character {
            position: 0,
            found: 'u'
        })
    );
    assert_eq!(
        Isin::parse("US037833100"),
        Err(CodeError::Length {
            expected: 12,
            actual: 11
        })
    );
    assert_eq!(
        Isin::parse(" US037833100"),
        Err(CodeError::Character {
            position: 0,
            found: ' '
        })
    );
    assert_eq!(Isin::parse("   "), Err(CodeError::Blank));
}

#[test]
fn codes_keep_their_exact_form() {
    assert_eq!(Mic::parse("XOFF").unwrap().as_str(), "XOFF");
    assert!(Mic::parse("xoff").is_err());
    assert_eq!(Currency::parse("GBX").unwrap().to_string(), "GBX");
    assert!(Currency::parse("GB1").is_err());
    assert!(FlagCode::parse("CANC").is_ok());
    assert!(Upi::parse("QZ0000000001").is_ok());
    assert!(Upi::parse("QZ00000000-1").is_err());
    let code = InstrumentCode::parse(IdScheme::Upi, "QZ0000000001").unwrap();
    assert_eq!((code.scheme(), code.as_str()), (IdScheme::Upi, "QZ0000000001"));
    assert!(InstrumentCode::parse(IdScheme::Isin, "QZ0000000001").is_err());
}

#[test]
fn text_ids_are_printable_ascii_without_edge_spaces() {
    assert_eq!(TransactionId::parse("T-0001 A").unwrap().as_str(), "T-0001 A");
    assert_eq!(TransactionId::parse(" T1"), Err(CodeError::EdgeSpace));
    assert_eq!(
        VenueBookId::parse("1\t2"),
        Err(CodeError::Character {
            position: 1,
            found: '\t'
        })
    );
    assert_eq!(
        VenueBookId::parse("é"),
        Err(CodeError::Character {
            position: 0,
            found: 'é'
        })
    );
    assert_eq!(
        VenueBookId::parse(&"9".repeat(129)),
        Err(CodeError::TooLong {
            max: 128,
            actual: 129
        })
    );
}

#[test]
fn numeric_ids_are_positive_and_distinct_types() {
    assert_eq!(SeriesId::new(1).unwrap().get(), 1);
    assert_eq!(SeriesId::new(0), Err(IdError::NotPositive(0)));
    assert_eq!(BatchId::new(-5), Err(IdError::NotPositive(-5)));
    assert!(FileVersionId::new(i64::MAX).is_ok());
    assert_eq!(LineNumber::new(0), Err(SourceError::LineZero));
}

#[test]
fn feed_ids_are_lower_case_names() {
    assert_eq!(FeedId::parse("venue-uk-pre").unwrap().as_str(), "venue-uk-pre");
    for bad in ["", "Venue", "-pre", "pre-", "1pre", "pre_x", "pré"] {
        assert!(FeedId::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn sha256_reads_lower_case_hex_only() {
    let text = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let digest = Sha256::parse_hex(text).unwrap();
    assert_eq!(digest.as_bytes()[0], 0xe3);
    assert_eq!(digest.to_string(), text);
    assert_eq!(
        Sha256::parse_hex(&text.to_uppercase()),
        Err(SourceError::Sha256Text)
    );
    assert_eq!(Sha256::parse_hex(&text[1..]), Err(SourceError::Sha256Text));
}

proptest! {
    #[test]
    fn sha256_round_trips(bytes in any::<[u8; 32]>()) {
        let digest = Sha256::from_bytes(bytes);
        prop_assert_eq!(Sha256::parse_hex(&digest.to_string()), Ok(digest));
    }

    #[test]
    fn no_blank_text_is_an_id(text in "[ \t\u{a0}\u{3000}]{0,8}") {
        prop_assert!(TransactionId::parse(&text).is_err());
        prop_assert!(VenueBookId::parse(&text).is_err());
        prop_assert!(Currency::parse(&text).is_err());
    }
}

/// Review finding: a file version's identity is its feed, name and digest, not the times this
/// system recorded for it.
#[test]
fn file_version_identity_ignores_receipt_and_availability() {
    use market_core::{AvailableAt, FileName, FileVersion, FileVersionKey, ReceivedAt, UtcNanos};
    use std::collections::HashSet;
    let key = FileVersionKey {
        feed: FeedId::parse("example-post").unwrap(),
        name: FileName::parse("EXAM-post-2026-01-02T10_00.csv").unwrap(),
        sha256: Sha256::from_bytes([7; 32]),
    };
    let seen = |at: i64| FileVersion {
        id: FileVersionId::new(1).unwrap(),
        key: key.clone(),
        received: ReceivedAt::new(UtcNanos::from_nanos(at)),
        available: AvailableAt::observed(UtcNanos::from_nanos(at)),
    };
    let (first, second) = (seen(1_000), seen(2_000));
    let keys: HashSet<&FileVersionKey> = [first.key(), second.key()].into_iter().collect();
    assert_eq!(keys.len(), 1);
}
