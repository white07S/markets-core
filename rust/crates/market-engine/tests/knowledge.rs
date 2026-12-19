//! Point-in-time knowledge: a cutoff admits a row by its file's availability and method, one
//! version of a file counts as of a batch and a cutoff, and chains resolve over what counts.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "fixtures link a few versions by index"
)]

use market_core::{
    Availability, AvailableAt, BatchId, Currency, EstimateRule, EventTime, FeedId, FileVersionId, FlagCode,
    IdScheme, KeyFields, Lifecycle, LineNumber, Mic, Price, PriceUnit, PublishedAt, Quantity, SeriesKeyRule,
    Sha256, SourceRow, TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId, UtcNanos,
};
use market_engine::knowledge::{
    Cutoff, Estimates, Knowledge, MissingVersion, Review, Revision, VersionRecord, counted, statuses,
};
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

fn version(value: i64, available: AvailableAt, first_of_file: bool) -> VersionRecord {
    VersionRecord {
        id: id(value),
        available,
        first_of_file,
        replaces: None,
        replaced_by: None,
    }
}

/// Links `chain` in order with reviews counting from `effective`, numbered from `sequence`.
fn link(chain: &mut [VersionRecord], effective: Option<BatchId>, sequence: u64) {
    for index in 1..chain.len() {
        let review = Review {
            previous: chain[index - 1].id,
            replacement: chain[index].id,
            effective,
            sequence: sequence + index as u64 - 1,
        };
        chain[index - 1].replaced_by = Some(review);
        chain[index].replaces = Some(review);
    }
}

fn revision(batch_id: i64, reviews: u64) -> Revision {
    Revision {
        batch: batch(batch_id),
        reviews,
    }
}

fn ids(versions: &[VersionRecord], at: Revision, knowledge: Knowledge) -> Vec<i64> {
    counted(versions, at, &knowledge)
        .unwrap()
        .keys()
        .map(|id| id.get())
        .collect()
}

/// Version 1 of a file (available at 100), replaced by version 2 (available at 200) by the
/// first review, which counts from batch 5.
fn replaced_pair() -> Vec<VersionRecord> {
    let mut pair = vec![version(1, observed(100), true), version(2, observed(200), false)];
    link(&mut pair, Some(batch(5)), 1);
    pair
}

#[test]
fn one_version_of_a_file_counts_at_a_time() {
    let pair = replaced_pair();
    let latest = Knowledge::Latest;
    // Before the review counts, the second version is held.
    assert_eq!(ids(&pair, revision(4, 1), latest), [1]);
    // From its batch, the replacement counts in place of the first.
    assert_eq!(ids(&pair, revision(5, 1), latest), [2]);
    // Before the replacement was available, the first version is what could be used.
    assert_eq!(ids(&pair, revision(5, 1), cutoff(150, Estimates::Admit)), [1]);
    // Before the first was available, neither.
    assert!(ids(&pair, revision(5, 1), cutoff(50, Estimates::Admit)).is_empty());
}

/// A review recorded after a revision was answered does not change it, even when it counts
/// from that revision's batch.
#[test]
fn a_revision_does_not_see_a_later_review() {
    let pair = replaced_pair();
    assert_eq!(ids(&pair, revision(5, 0), Knowledge::Latest), [1]);
    assert_eq!(ids(&pair, revision(9, 0), Knowledge::Latest), [1]);
    assert_eq!(ids(&pair, revision(5, 1), Knowledge::Latest), [2]);
}

/// A → B → C with B's availability estimated: excluding estimates, C still replaces A; A and C
/// never both count.
#[test]
fn a_chain_counts_one_version_when_a_middle_one_is_left_out() {
    let mut chain = vec![
        version(1, observed(100), true),
        version(2, estimated(200), false),
        version(3, observed(300), false),
    ];
    link(&mut chain, None, 1);
    let at = revision(9, 2);
    assert_eq!(ids(&chain, at, cutoff(400, Estimates::Exclude)), [3]);
    assert_eq!(ids(&chain, at, cutoff(250, Estimates::Exclude)), [1]);
    assert_eq!(ids(&chain, at, cutoff(250, Estimates::Admit)), [2]);
    assert_eq!(ids(&chain, at, Knowledge::Latest), [3]);
    // With only the first review recorded, B is the end of the chain and C is held.
    assert_eq!(ids(&chain, revision(9, 1), cutoff(400, Estimates::Exclude)), [1]);
}

/// A replacement without a batch (a refused file) withdraws the version it replaces once it was
/// available, and counts no rows of its own.
#[test]
fn a_refused_replacement_withdraws_from_its_availability() {
    let mut pair = vec![version(1, observed(100), true), version(2, observed(300), false)];
    link(&mut pair, Some(batch(1)), 1);
    assert_eq!(ids(&pair, revision(1, 1), cutoff(150, Estimates::Admit)), [1]);
    assert_eq!(ids(&pair, revision(1, 1), Knowledge::Latest), [2]);
}

/// A → B → C with B → C recorded before A → B: while only B → C counts, B is held, so C is held
/// with it and A alone counts; once A → B counts too, C alone.
#[test]
fn reviews_recorded_out_of_order_never_count_two_versions() {
    let mut chain = vec![
        version(1, observed(100), true),
        version(2, observed(200), false),
        version(3, observed(300), false),
    ];
    link(&mut chain, None, 1);
    // Renumber: B → C first, A → B second.
    let renumber = |review: &mut Option<Review>, sequence| {
        if let Some(review) = review.as_mut() {
            review.sequence = sequence;
        }
    };
    renumber(&mut chain[0].replaced_by, 2);
    renumber(&mut chain[1].replaces, 2);
    renumber(&mut chain[1].replaced_by, 1);
    renumber(&mut chain[2].replaces, 1);
    assert_eq!(ids(&chain, revision(9, 1), Knowledge::Latest), [1]);
    assert_eq!(ids(&chain, revision(9, 2), Knowledge::Latest), [3]);
}

#[test]
fn a_held_version_without_a_review_never_counts() {
    let held = [version(3, observed(10), false)];
    assert!(ids(&held, revision(9, 9), Knowledge::Latest).is_empty());
}

#[test]
fn a_chain_needs_every_version() {
    let pair = replaced_pair();
    assert_eq!(
        counted(&pair[..1], revision(5, 1), &Knowledge::Latest),
        Err(MissingVersion(id(2)))
    );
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
        notation: None,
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
