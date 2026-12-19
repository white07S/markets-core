//! Cancellations read by the DMD parser from a full TRADEcho UK post-trade layout: a cancellation
//! is accepted only when it repeats the whole line, including the columns the event type does not
//! hold (here `transactionToBeCleared`), apart from its times and its lifecycle mark.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]

use market_core::{Event, FeedId, FileVersionId, SeriesKeyRule, TradeEvent};
use market_engine::lifecycle::{TradeStatus, resolve};
use market_ingest::{Feed, Kind, parse};

const HEADER: &str = "distributionTime;sourceVenue;instrumentId;transactionIdentificationCode;mifidPrice;mifidQuantity;tradingDateAndTime;instrumentIdentificationCodeType;instrumentIdentificationCode;priceNotation;priceCurrency;notionalAmount;notionalCurrency;venueOfExecution;publicationDateAndTime;transactionToBeCleared;measurementUnit;quantityInMeasurementUnit;type;mifidFlags";

/// A report of `id`, published at second `second` past 10:03, cleared or not, with `flags`.
fn line(id: &str, second: u32, cleared: &str, flags: &str) -> String {
    let at = format!("2026-01-05T10:03:{second:02}.000000100Z");
    format!(
        "{at};;;{id};7.5;10;2026-01-05T09:59:00.000000000Z;ISIN;ZZ0000000065;MONE;GBP;;;XOFF;{at};{cleared};;;;{flags}"
    )
}

fn reports(lines: &[String]) -> Vec<TradeEvent> {
    let feed = Feed {
        id: FeedId::parse("example-post").unwrap(),
        kind: Kind::PostTrade,
        key: SeriesKeyRule::InstrumentMicCurrency,
    };
    let text = std::iter::once(HEADER.to_owned())
        .chain(lines.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = parse(&feed, FileVersionId::new(1).unwrap(), text.as_bytes()).unwrap();
    assert!(parsed.rejections.is_empty(), "{:?}", parsed.rejections);
    parsed
        .events
        .into_iter()
        .map(|event| match event {
            Event::Trade(trade) => trade,
            Event::Quote(quote) => panic!("a quote in a post-trade file: {quote:?}"),
        })
        .collect()
}

fn statuses(chain: &[TradeEvent]) -> Vec<TradeStatus> {
    resolve(&chain.iter().collect::<Vec<_>>())
}

#[test]
fn a_cancellation_repeating_the_whole_line_is_accepted() {
    let chain = reports(&[line("E-1", 0, "0", ",,,,,,"), line("E-1", 30, "0", "CANC,,,,,,")]);
    assert_eq!(
        statuses(&chain),
        [TradeStatus::Cancelled, TradeStatus::Cancellation]
    );
}

#[test]
fn a_cancellation_differing_in_a_column_the_event_does_not_hold_is_unresolved() {
    let chain = reports(&[line("E-2", 0, "0", ",,,,,,"), line("E-2", 30, "1", "CANC,,,,,,")]);
    assert_eq!(
        statuses(&chain),
        [TradeStatus::Effective, TradeStatus::Unresolved]
    );
}
