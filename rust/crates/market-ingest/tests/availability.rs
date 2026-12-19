//! The availability of a DMD file, the UTC day of an instant, and a file's lines as the parser
//! numbers them.

#![allow(clippy::unwrap_used, reason = "tests")]

use market_core::{Availability, EstimateRule, FileName, ReceivedAt, UtcNanos};
use market_ingest::{FileDate, FileError, dmd_availability, lines};

/// 2026-01-05T10:00:00Z.
const MINUTE: i64 = 1_767_607_200_000_000_000;
const SECOND: i64 = 1_000_000_000;

fn name(text: &str) -> FileName {
    FileName::parse(text).unwrap()
}

#[test]
fn a_seen_listing_is_observed_otherwise_the_minute_rule_estimates() {
    let received = ReceivedAt::new(UtcNanos::from_nanos(MINUTE + 2000 * SECOND));
    let file = name("XLON-post-2026-01-05T10_00.csv");

    let listed = UtcNanos::from_nanos(MINUTE + 950 * SECOND);
    let seen = dmd_availability(&file, Some(listed), received);
    assert_eq!((seen.at, seen.method), (listed, Availability::Observed));

    // The end of the minute plus 15 minutes.
    let estimated = dmd_availability(&file, None, received);
    assert_eq!(estimated.at, UtcNanos::from_nanos(MINUTE + 960 * SECOND));
    assert_eq!(
        estimated.method,
        Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1)
    );

    // Not a minute file and not seen listed: held when received, so listed by then.
    let other = dmd_availability(&name("XLON-post-2026-01-05.zip"), None, received);
    assert_eq!((other.at, other.method), (received.utc(), Availability::Observed));
}

#[test]
fn the_utc_day_of_an_instant() {
    let day = |nanos| FileDate::utc(UtcNanos::from_nanos(nanos)).to_string();
    assert_eq!(day(MINUTE), "2026-01-05");
    assert_eq!(day(MINUTE - 10 * 3600 * SECOND - 1), "2026-01-04");
    assert_eq!(day(0), "1970-01-01");
}

#[test]
fn lines_are_numbered_from_the_header_as_the_parser_numbers_them() {
    let bytes = "\u{feff}a;b\r\n1;2\n\n3;4\r5;6".as_bytes();
    assert_eq!(lines(bytes).unwrap(), ["a;b", "1;2", "", "3;4", "5;6"]);
    assert_eq!(lines(b"a;b\xff\n"), Err(FileError::NotUtf8));
}
