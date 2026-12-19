//! Point-in-time knowledge: a cutoff admits a row by its file's availability and method, one
//! version of a file counts as of a batch and a cutoff, and chains resolve over what counts.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]

use market_core::{
    Availability, AvailableAt, BatchId, Currency, EstimateRule, EventTime, FeedId, FileVersionId, FlagCode,
    IdScheme, KeyFields, Lifecycle, LineNumber, Mic, Price, PriceUnit, PublishedAt, Quantity, SeriesKeyRule,
    Sha256, SourceRow, TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId, UtcNanos,
};
use market_engine::knowledge::{Cutoff, Estimates, Knowledge, Review, VersionRecord, statuses};
use market_engine::lifecycle::TradeStatus::{Cancellation, Cancelled, Effective, Orphan};

fn at(nanos: i64) -> UtcNanos {
    UtcNanos::from_nanos(nanos)
}

fn observed(nanos: i64) -> AvailableAt {
    AvailableAt::observed(at(nanos))
}

fn estimated(nanos: i64) -> AvailableAt {
    AvailableAt {
        at: at(nanos),
        method: Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1),
    }
}

fn cutoff(nanos: i64, estimates: Estimates) -> Knowledge {
    Knowledge::Cutoff(Cutoff {
        at: at(nanos),
        estimates,
    })
}

fn batch(id: i64) -> BatchId {
    BatchId::new(id).unwrap()
}

fn id(value: i64) -> FileVersionId {
    FileVersionId::new(value).unwrap()
}

#[test]
fn a_cutoff_admits_what_was_available_by_it() {
    let admit = cutoff(100, Estimates::Admit);
    assert!(admit.admits(observed(100)), "the cutoff is inclusive");
    assert!(!admit.admits(observed(101)));
    assert!(admit.admits(estimated(100)));
    let exclude = cutoff(100, Estimates::Exclude);
    assert!(exclude.admits(observed(99)));
    assert!(!exclude.admits(estimated(1)), "an estimate may be early");
    assert!(Knowledge::Latest.admits(estimated(i64::MAX)));

    assert!(admit.admits_all(Some(at(100)), true));
    assert!(!admit.admits_all(Some(at(101)), false));
    assert!(!exclude.admits_all(Some(at(1)), true));
    assert!(exclude.admits_all(None, true), "an empty set");
    assert!(Knowledge::Latest.admits_all(Some(at(i64::MAX)), true));
}

/// Version 1 of a file, replaced by version 2 by a review that counts from batch 5. Version 2
/// became available at 200.
fn replaced_pair(effective: Option<BatchId>) -> (VersionRecord, VersionRecord) {
    let review = Review {
        previous: id(1),
        replacement: id(2),
        effective,
        replacement_available: observed(200),
    };
    let first = VersionRecord {
        id: id(1),
        available: observed(100),
        first_of_file: true,
        replaces: None,
        replaced_by: Some(review),
    };
    let second = VersionRecord {
        id: id(2),
        available: observed(200),
        first_of_file: false,
        replaces: Some(review),
        replaced_by: None,
    };
    (first, second)
}

#[test]
fn one_version_of_a_file_counts_at_a_time() {
    let (first, second) = replaced_pair(Some(batch(5)));
    let latest = Knowledge::Latest;
    // Before the review counts, the second version is held.
    assert!(first.counts(batch(4), &latest));
    assert!(!second.counts(batch(4), &latest));
    // From its batch, the replacement counts in place of the first.
    assert!(!first.counts(batch(5), &latest));
    assert!(second.counts(batch(5), &latest));
    // Before the replacement was available, the first version is what could be used.
    let before = cutoff(150, Estimates::Admit);
    assert!(first.counts(batch(5), &before));
    assert!(!second.counts(batch(5), &before));
    // Before the first was available, neither.
    let earliest = cutoff(50, Estimates::Admit);
    assert!(!first.counts(batch(5), &earliest));
    assert!(!second.counts(batch(5), &earliest));
    // A review stored without a batch counts from the start.
    let (first, second) = replaced_pair(None);
    assert!(!first.counts(batch(1), &latest));
    assert!(second.counts(batch(1), &latest));
}

#[test]
fn a_held_version_without_a_review_never_counts() {
    let held = VersionRecord {
        id: id(3),
        available: observed(10),
        first_of_file: false,
        replaces: None,
        replaced_by: None,
    };
    assert!(!held.counts(batch(9), &Knowledge::Latest));
}

/// A report of transaction `T1` executed at 0 and published at `published`.
fn report(lifecycle: Lifecycle, published: u32) -> TradeEvent {
    let feed = FeedId::parse("example").unwrap();
    let key = KeyFields {
        source_venue: "",
        book: "",
        scheme: IdScheme::Isin,
        instrument: "QZ4417020139",
        mic: "ZXAA",
        currency: "EUR",
    };
    let flags = match lifecycle {
        Lifecycle::Cancel => vec![FlagCode::parse("CANC").unwrap()],
        Lifecycle::Amend => vec![FlagCode::parse("AMND").unwrap()],
        Lifecycle::New | Lifecycle::Supplement => Vec::new(),
    };
    TradeEvent::new(TradeFields {
        source: SourceRow {
            file_version: id(1),
            line: LineNumber::new(published).unwrap(),
        },
        series: SeriesKeyRule::InstrumentMicCurrency.key(&feed, &key).unwrap(),
        instrument: None,
        lifecycle,
        executed: Some(EventTime::new(at(0))),
        published: Some(PublishedAt::new(at(i64::from(published)))),
        distributed: None,
        sequence: None,
        price: TradePrice::Reported(Price {
            value: "1.5".parse().unwrap(),
            notation: None,
            unit: PriceUnit::Currency(Currency::parse("EUR").unwrap()),
        }),
        quantity: Some(Quantity::new("10".parse().unwrap()).unwrap()),
        notional: None,
        execution_venue: Some(Mic::parse("ZXAA").unwrap()),
        transaction_id: Some(TransactionId::parse("T1").unwrap()),
        flags: TradeFlags::new(flags),
        line_digest: Some(Sha256::from_bytes([1; 32])),
    })
    .unwrap()
}

#[test]
fn chains_resolve_over_the_reports_given() {
    let new = report(Lifecycle::New, 1);
    let cancel = report(Lifecycle::Cancel, 2);
    // Known together, the cancellation withdraws the trade.
    assert_eq!(statuses(&[&cancel, &new]), [Cancellation, Cancelled]);
    // Before the cancellation is known, the trade is effective; without its original the
    // cancellation is an orphan.
    assert_eq!(statuses(&[&new]), [Effective]);
    assert_eq!(statuses(&[&cancel]), [Orphan]);
}
