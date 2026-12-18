//! Quote and trade events: their checks and their deterministic order.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    reason = "tests compute expected values on small inputs"
)]

use market_core::{
    BookLevel, Currency, Decimal, DistributedAt, EventError, EventTime, FeedId, FileVersionId, FlagCode,
    IdScheme, KeyFields, Lifecycle, LineNumber, MissingPriceReason, Notation, Price, PriceError, PriceUnit,
    PublishedAt, Quantity, QuoteEvent, SeriesKeyRule, SourceRow, SourceSequence, TradeEvent, TradeFields,
    TradeFlags, TradePrice, TransactionId, UtcNanos,
};
use proptest::prelude::*;

fn source(file_version: i64, line: u32) -> SourceRow {
    SourceRow {
        file_version: FileVersionId::new(file_version).unwrap(),
        line: LineNumber::new(line).unwrap(),
    }
}

fn trade(lifecycle: Lifecycle) -> TradeFields {
    let fields = KeyFields {
        source_venue: "",
        book: "",
        scheme: IdScheme::Isin,
        instrument: "US0378331005",
        mic: "XOFF",
        currency: "EUR",
    };
    TradeFields {
        source: source(1, 1),
        series: SeriesKeyRule::InstrumentMicCurrency
            .key(&FeedId::parse("example-post").unwrap(), &fields)
            .unwrap(),
        instrument: None,
        lifecycle,
        executed: Some(EventTime::new(UtcNanos::from_nanos(1_000))),
        published: Some(PublishedAt::new(UtcNanos::from_nanos(5_000))),
        distributed: None,
        sequence: None,
        price: TradePrice::Reported(Price {
            value: "99.5".parse().unwrap(),
            notation: Some(Notation::Percentage),
            unit: PriceUnit::Currency(Currency::parse("EUR").unwrap()),
        }),
        quantity: Some(Quantity::new("1000000".parse().unwrap()).unwrap()),
        notional: None,
        execution_venue: None,
        transaction_id: None,
        flags: TradeFlags::default(),
    }
}

#[test]
fn a_trade_needs_a_time_to_be_ordered_by() {
    let fields = TradeFields {
        executed: None,
        published: None,
        ..trade(Lifecycle::New)
    };
    assert_eq!(TradeEvent::new(fields), Err(EventError::NoTime));
    let only_executed = TradeEvent::new(TradeFields {
        published: None,
        ..trade(Lifecycle::New)
    })
    .unwrap();
    assert_eq!(only_executed.ordering_key().at.nanos(), 1_000);
    let both = TradeEvent::new(trade(Lifecycle::New)).unwrap();
    assert_eq!(both.ordering_key().at.nanos(), 5_000, "publication time first");
}

#[test]
fn a_correction_names_its_transaction() {
    for lifecycle in [Lifecycle::Cancel, Lifecycle::Amend, Lifecycle::Supplement] {
        assert_eq!(
            TradeEvent::new(trade(lifecycle)),
            Err(EventError::NoTransactionId(lifecycle))
        );
        let named = TradeFields {
            transaction_id: Some(TransactionId::parse("T1").unwrap()),
            ..trade(lifecycle)
        };
        assert_eq!(TradeEvent::new(named).unwrap().fields().lifecycle, lifecycle);
    }
}

#[test]
fn a_missing_price_keeps_its_reason() {
    let pending = TradeFields {
        price: TradePrice::Missing(MissingPriceReason::from_code("PNDG").unwrap()),
        ..trade(Lifecycle::New)
    };
    let event = TradeEvent::new(pending).unwrap();
    assert_eq!(
        event.fields().price,
        TradePrice::Missing(MissingPriceReason::Pending)
    );
    assert!(MissingPriceReason::from_code("").is_err());
    assert_eq!(
        Notation::from_code(""),
        Err(PriceError::UnknownNotation(String::new()))
    );
    assert_eq!(Notation::from_code("BAPO").unwrap().code(), "BAPO");
}

#[test]
fn flags_are_a_set_as_reported() {
    let flags = TradeFlags::new(["CANC", "LRGS", "CANC"].map(|code| FlagCode::parse(code).unwrap()));
    assert!(flags.contains("LRGS"));
    assert!(!flags.contains("AMND"));
    assert_eq!(flags.iter().count(), 2);
}

#[test]
fn a_quantity_is_never_negative() {
    let minus: Decimal = "-1".parse().unwrap();
    assert_eq!(Quantity::new(minus), Err(PriceError::NegativeQuantity(minus)));
    assert!(Quantity::new(Decimal::ZERO).is_ok());
}

fn quote(at: i64, sequence: Option<u64>, file_version: i64, line: u32) -> QuoteEvent {
    let fields = KeyFields {
        source_venue: "7",
        book: "1",
        scheme: IdScheme::Isin,
        instrument: "",
        mic: "",
        currency: "",
    };
    let level = BookLevel {
        price: Price {
            value: "10".parse().unwrap(),
            notation: None,
            unit: PriceUnit::BookUnit,
        },
        size: Quantity::new("5".parse().unwrap()).unwrap(),
    };
    QuoteEvent {
        source: source(file_version, line),
        series: SeriesKeyRule::VenueBook
            .key(&FeedId::parse("example-pre").unwrap(), &fields)
            .unwrap(),
        instrument: None,
        distributed: DistributedAt::new(UtcNanos::from_nanos(at)),
        sequence: sequence.map(SourceSequence::new),
        bid: Some(level),
        offer: None,
    }
}

#[test]
fn quotes_order_by_time_then_sequence_then_source() {
    let first = quote(10, None, 9, 9).ordering_key();
    let sequenced = quote(10, Some(0), 1, 1).ordering_key();
    let later_file = quote(10, Some(0), 2, 1).ordering_key();
    let later_line = quote(10, Some(0), 2, 2).ordering_key();
    let later_time = quote(11, None, 1, 1).ordering_key();
    let mut keys = vec![later_time, later_line, first, later_file, sequenced];
    keys.sort();
    assert_eq!(keys, vec![first, sequenced, later_file, later_line, later_time]);
}

proptest! {
    #[test]
    fn sorting_quotes_by_key_ignores_arrival_order(
        rows in proptest::collection::vec((0_i64..5, proptest::option::of(0_u64..3), 1_i64..3), 1..40),
        seed in any::<u64>(),
    ) {
        // Lines are unique within a file version, as a parser numbers them.
        let quotes: Vec<QuoteEvent> = rows
            .iter()
            .enumerate()
            .map(|(line, &(at, sequence, file_version))| {
                quote(at, sequence, file_version, u32::try_from(line + 1).unwrap())
            })
            .collect();
        let mut forward: Vec<_> = quotes.iter().map(QuoteEvent::ordering_key).collect();
        let mut shuffled = forward.clone();
        // A deterministic permutation from the seed.
        let len = shuffled.len();
        shuffled.rotate_left(usize::try_from(seed % u64::try_from(len).unwrap()).unwrap());
        shuffled.reverse();
        forward.sort();
        shuffled.sort();
        prop_assert_eq!(&forward, &shuffled);
        // No two rows tie: the source row breaks every tie.
        prop_assert!(forward.windows(2).all(|pair| pair[0] < pair[1]));
        prop_assert!(forward.windows(2).all(|pair| pair[0].at <= pair[1].at));
    }
}
