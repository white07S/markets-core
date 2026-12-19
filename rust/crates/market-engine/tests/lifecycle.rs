//! The `echo-tid-chain` v1 rule: every (state, report) pair, and a result that depends only on
//! the set of reports, never on the order they arrived in.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "tests compute expected values on small inputs"
)]

use market_core::{
    Currency, EventTime, FeedId, FileVersionId, FlagCode, IdScheme, KeyFields, Lifecycle, LineNumber, Mic,
    Price, PriceUnit, PublishedAt, Quantity, SeriesKeyRule, Sha256, SourceRow, TradeEvent, TradeFields,
    TradeFlags, TradePrice, TransactionId, UtcNanos,
};
use market_engine::lifecycle::{TradeStatus, resolve, same_line};
use proptest::prelude::*;

use TradeStatus::{Cancellation, Cancelled, Effective, Orphan, Superseded, Unresolved};

/// A report of transaction `T1`, published at `published` (also its line), executed at 0.
fn report(lifecycle: Lifecycle, published: u32, price: &str, flags: &[&str]) -> TradeEvent {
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
    let quantity = (!flags.contains(&"VOLO")).then_some("10");
    let mut flags: Vec<&str> = flags.to_vec();
    match lifecycle {
        Lifecycle::Cancel => flags.push("CANC"),
        Lifecycle::Amend => flags.push("AMND"),
        Lifecycle::New | Lifecycle::Supplement => {}
    }
    TradeEvent::new(TradeFields {
        source: SourceRow {
            file_version: FileVersionId::new(1).unwrap(),
            line: LineNumber::new(published).unwrap(),
        },
        series: SeriesKeyRule::InstrumentMicCurrency.key(&feed, &key).unwrap(),
        instrument: None,
        lifecycle,
        executed: Some(EventTime::new(UtcNanos::from_nanos(0))),
        published: Some(PublishedAt::new(UtcNanos::from_nanos(i64::from(published)))),
        distributed: None,
        sequence: None,
        price: TradePrice::Reported(Price {
            value: price.parse().unwrap(),
            notation: None,
            unit: PriceUnit::Currency(Currency::parse("EUR").unwrap()),
        }),
        quantity: quantity.map(|q| Quantity::new(q.parse().unwrap()).unwrap()),
        notional: None,
        execution_venue: Some(Mic::parse("ZXAA").unwrap()),
        transaction_id: Some(TransactionId::parse("T1").unwrap()),
        flags: TradeFlags::new(flags.iter().map(|flag| FlagCode::parse(flag).unwrap())),
        line_digest: Some(digest(price, quantity, &flags)),
    })
    .unwrap()
}

/// What a parser's line digest covers here: the price, the quantity and the flags other than the
/// lifecycle marks.
fn digest(price: &str, quantity: Option<&str>, flags: &[&str]) -> Sha256 {
    let mut bytes = [0_u8; 32];
    let marks = flags.iter().filter(|flag| !matches!(**flag, "CANC" | "AMND"));
    let text = format!(
        "{price}|{quantity:?}|{}",
        marks.copied().collect::<Vec<_>>().join(",")
    );
    for (index, byte) in text.bytes().enumerate() {
        bytes[index % 32] = bytes[index % 32].wrapping_mul(31).wrapping_add(byte);
    }
    Sha256::from_bytes(bytes)
}

fn new(at: u32) -> TradeEvent {
    report(Lifecycle::New, at, "1.5", &[])
}

fn cancel(at: u32) -> TradeEvent {
    report(Lifecycle::Cancel, at, "1.5", &[])
}

fn amend(at: u32, price: &str) -> TradeEvent {
    report(Lifecycle::Amend, at, price, &[])
}

fn statuses(chain: &[TradeEvent]) -> Vec<TradeStatus> {
    resolve(&chain.iter().collect::<Vec<_>>())
}

/// The line digest decides what the fields cannot see; without one, nothing repeats the line.
#[test]
fn a_cancellation_needs_an_equal_line_digest() {
    let other = report(Lifecycle::Cancel, 2, "1.5", &[]).into_fields();
    let mut differing = other.clone();
    differing.line_digest = Some(Sha256::from_bytes([7; 32]));
    assert!(!same_line(new(1).fields(), &differing));
    let mut unread = other;
    unread.line_digest = None;
    assert!(!same_line(new(1).fields(), &unread));
}

#[test]
fn a_cancellation_repeats_the_line_apart_from_time_and_mark() {
    assert!(same_line(new(1).fields(), cancel(2).fields()));
    assert!(!same_line(
        new(1).fields(),
        report(Lifecycle::Cancel, 2, "1.6", &[]).fields()
    ));
    assert!(!same_line(
        new(1).fields(),
        report(Lifecycle::Cancel, 2, "1.5", &["SDIV"]).fields()
    ));
    // An amended version is cancelled by a line that repeats it with CANC in place of AMND.
    assert!(same_line(
        amend(3, "1.6").fields(),
        report(Lifecycle::Cancel, 4, "1.6", &[]).fields()
    ));
}

/// Every pair of chain state (no origin, live, withdrawn) and report kind.
#[test]
fn every_state_and_report() {
    // No origin.
    assert_eq!(statuses(&[new(1)]), [Effective]);
    assert_eq!(statuses(&[cancel(1)]), [Orphan]);
    assert_eq!(statuses(&[amend(1, "1.6")]), [Orphan]);
    assert_eq!(
        statuses(&[report(Lifecycle::Supplement, 1, "1.5", &[])]),
        [Orphan]
    );
    // Live.
    assert_eq!(statuses(&[new(1), cancel(2)]), [Cancelled, Cancellation]);
    assert_eq!(
        statuses(&[new(1), report(Lifecycle::Cancel, 2, "9", &[])]),
        [Effective, Unresolved]
    );
    assert_eq!(statuses(&[new(1), amend(2, "1.6")]), [Effective, Unresolved]);
    assert_eq!(statuses(&[new(1), new(2)]), [Effective, Unresolved]);
    let omitted = report(Lifecycle::New, 1, "1.5", &["VOLO"]);
    assert_eq!(statuses(&[omitted.clone(), new(2)]), [Superseded, Effective]);
    assert_eq!(
        statuses(&[omitted.clone(), report(Lifecycle::Supplement, 2, "1.5", &[])]),
        [Superseded, Effective]
    );
    // The full details must agree on the price, and must state the volume.
    assert_eq!(
        statuses(&[omitted.clone(), report(Lifecycle::New, 2, "1.6", &[])]),
        [Effective, Unresolved]
    );
    assert_eq!(
        statuses(&[omitted, report(Lifecycle::New, 2, "1.5", &["VOLO"])]),
        [Effective, Unresolved]
    );
    // Withdrawn.
    assert_eq!(
        statuses(&[new(1), cancel(2), amend(3, "1.6")]),
        [Cancelled, Cancellation, Effective]
    );
    assert_eq!(
        statuses(&[new(1), cancel(2), cancel(3)]),
        [Cancelled, Cancellation, Unresolved]
    );
    assert_eq!(
        statuses(&[new(1), cancel(2), new(3)]),
        [Cancelled, Cancellation, Unresolved]
    );
    assert_eq!(
        statuses(&[new(1), cancel(2), report(Lifecycle::Supplement, 3, "1.5", &[])]),
        [Cancelled, Cancellation, Unresolved]
    );
}

/// A `VOLO` report that states its volume did not omit it: a later plain report is not its full
/// details, and replacing it would change the effective volume without a correction.
#[test]
fn a_volo_report_with_a_quantity_is_not_supplemented() {
    let stated = report(Lifecycle::New, 1, "1.5", &["VOLO"]);
    let stated = with_quantity(stated, Some("10"));
    let larger = with_quantity(new(2), Some("20"));
    assert_eq!(statuses(&[stated, larger]), [Effective, Unresolved]);
}

fn with_quantity(event: TradeEvent, quantity: Option<&str>) -> TradeEvent {
    let mut fields = event.into_fields();
    fields.quantity = quantity.map(|q| Quantity::new(q.parse().unwrap()).unwrap());
    fields.line_digest = Some(digest("1.5", quantity, &[]));
    TradeEvent::new(fields).unwrap()
}

#[test]
fn cancel_and_replace_repeats() {
    let chain = [
        new(1),
        cancel(2),
        amend(3, "1.6"),
        report(Lifecycle::Cancel, 4, "1.6", &[]),
        amend(5, "1.7"),
    ];
    assert_eq!(
        statuses(&chain),
        [Cancelled, Cancellation, Cancelled, Cancellation, Effective]
    );
}

/// A correction is an orphan until its original arrives; then the chain resolves as if the
/// original had come first, because order is publication order.
#[test]
fn an_orphan_is_resolved_when_the_original_arrives() {
    assert_eq!(statuses(&[cancel(2), amend(3, "1.6")]), [Orphan, Orphan]);
    assert_eq!(
        statuses(&[cancel(2), amend(3, "1.6"), new(1)]),
        [Cancellation, Effective, Cancelled]
    );
}

fn kind() -> impl Strategy<Value = (Lifecycle, &'static str)> {
    prop_oneof![
        Just((Lifecycle::New, "1.5")),
        Just((Lifecycle::Cancel, "1.5")),
        Just((Lifecycle::Cancel, "1.6")),
        Just((Lifecycle::Amend, "1.6")),
        Just((Lifecycle::Amend, "1.5")),
    ]
}

proptest! {
    /// Any arrival order of one chain gives each report the same status, and at most one
    /// version is effective.
    #[test]
    fn arrival_order_does_not_matter(
        kinds in proptest::collection::vec(kind(), 1..8),
        shuffle in any::<proptest::sample::Index>(),
    ) {
        let chain: Vec<TradeEvent> = kinds
            .iter()
            .enumerate()
            .map(|(index, (lifecycle, price))| {
                report(*lifecycle, u32::try_from(index).unwrap() + 1, price, &[])
            })
            .collect();
        let expected = statuses(&chain);
        let mut arrived: Vec<usize> = (0..chain.len()).collect();
        arrived.rotate_left(shuffle.index(chain.len()));
        arrived.reverse();
        let reordered: Vec<&TradeEvent> = arrived.iter().map(|&i| &chain[i]).collect();
        let got = resolve(&reordered);
        for (position, &index) in arrived.iter().enumerate() {
            prop_assert_eq!(got[position], expected[index]);
        }
        prop_assert!(expected.iter().filter(|&&s| s == Effective).count() <= 1);
    }
}

#[test]
fn status_codes_round_trip() {
    for status in TradeStatus::ALL {
        assert_eq!(TradeStatus::from_code(status.code()), Some(status));
    }
    assert_eq!(TradeStatus::from_code("live"), None);
}
