//! Fuzzing the parser with proptest, bounded so it runs in `cargo test` (`PROPTEST_CASES` raises
//! the number of cases for a longer local run). A failure prints the case and proptest keeps it in
//! `fuzz.proptest-regressions`, which is replayed first on every run.
//!
//! Laws: the parser never panics; on arbitrary bytes it either refuses the file or accounts for
//! lines in order, each once; on files in the feeds' layouts with fields drawn from valid,
//! malformed and hostile values, every non-empty data line is exactly one event or one
//! rejection, every event comes from the given file version, and parsing is deterministic.
#![allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    reason = "test helpers outside #[test] functions; a failed unwrap or index is a failed test, and counts are small"
)]

use market_core::FileVersionId;
use market_ingest::{Event, FEEDS, Feed, parse};
use proptest::prelude::*;

const PRE: &str = "distributionTime;instrumentId;sourceVenue;bidLimitPrice;bidLimitSize;offerLimitPrice;offerLimitSize;instrumentIdentificationCode";
const UK: &str = "distributionTime;sourceVenue;instrumentId;transactionIdentificationCode;mifidPrice;mifidQuantity;tradingDateAndTime;instrumentIdentificationCodeType;instrumentIdentificationCode;priceNotation;priceCurrency;notionalAmount;notionalCurrency;venueOfExecution;publicationDateAndTime;mifidFlags";
const EU: &str = "Trading date and time;Instrument identification code;Price;Missing Price;Price currency;Price notation;Quantity;Venue of execution;Publication date and time;Transaction identification code;Flags";

const LINE_BOUNDARIES: [char; 10] = [
    '\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}',
];

fn version() -> FileVersionId {
    FileVersionId::new(9).unwrap()
}

/// A field: valid values of every column, and values that are wrong in each way that matters.
fn field() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just("2026-01-05T10:00:01.000000100Z".to_owned()),
        Just("2026-01-05T10:00:01.123456Z".to_owned()),
        Just("9999-12-31T23:59:59Z".to_owned()),
        Just("2026-01-05T10:00:01".to_owned()),
        Just("ZZ0000000016".to_owned()),
        Just("ZZ0000000017".to_owned()),
        Just("QZ1234567890".to_owned()),
        Just("ISIN".to_owned()),
        Just("UPI".to_owned()),
        Just("GBP".to_owned()),
        Just("XLON".to_owned()),
        Just("PERC".to_owned()),
        Just("PNDG".to_owned()),
        Just("CANC".to_owned()),
        Just("RFPT,,ALGO,,AMND".to_owned()),
        Just("0".to_owned()),
        Just("-0.00".to_owned()),
        Just("99999999999999999999999999999".to_owned()),
        Just("0.00000000000000000000000000001".to_owned()),
        Just("\"a;b\"\"c\"".to_owned()),
        Just("\"unterminated".to_owned()),
        "-?[0-9]{1,20}(\\.[0-9]{1,12})?",
        "[ -~]{0,12}",
        // Any text without a line boundary (those `str.splitlines` knows), which would start
        // another line.
        any::<String>().prop_map(|s| s.replace(LINE_BOUNDARIES, "")),
    ]
}

/// A valid row of each heading, for [`line`] to mutate.
fn valid_row(header: &str) -> &'static str {
    match header {
        PRE => "2026-01-05T10:00:01Z;101;5;10;100;11;100;ZZ0000000016",
        UK => {
            "2026-01-05T10:01:00Z;1;7;T-1;10;100;2026-01-05T10:01:00Z;;ZZ0000000016;;GBP;;;XLON;2026-01-05T10:01:00Z;,,"
        }
        _ => "2026-01-05T10:00:00Z;ZZ0000000016;19.5;;EUR;MONE;7;XOFF;2026-01-05T10:02:00Z;T-1;,,",
    }
}

/// A data line under `header`: empty; random fields, short and long rows included; or a valid
/// row with some of its fields replaced.
fn line(header: &'static str) -> impl Strategy<Value = String> {
    let template: Vec<String> = valid_row(header).split(';').map(str::to_owned).collect();
    let width = template.len();
    let mutated =
        prop::collection::vec(prop::option::weighted(0.15, field()), width).prop_map(move |changes| {
            template
                .iter()
                .zip(changes)
                .map(|(valid, change)| change.unwrap_or_else(|| valid.clone()))
                .collect::<Vec<_>>()
                .join(";")
        });
    prop_oneof![
        1 => Just(String::new()),
        3 => prop::collection::vec(field(), 0..width + 2).prop_map(|fields| fields.join(";")),
        6 => mutated,
    ]
}

/// A feed, a heading it may use, and up to 24 data lines.
fn files() -> impl Strategy<Value = (Feed, &'static str, Vec<String>)> {
    feeds().prop_flat_map(|(feed, header)| {
        (
            Just(feed),
            Just(header),
            prop::collection::vec(line(header), 0..24),
        )
    })
}

/// A feed and a heading it may use: a book-keyed post-trade feed the UK heading (the EU one has
/// no book id), an instrument-keyed one either.
fn feeds() -> impl Strategy<Value = (Feed, &'static str)> {
    prop::sample::select(FEEDS.to_vec()).prop_flat_map(|feed| {
        let headers: &[&'static str] = match (feed.kind, feed.key) {
            (market_ingest::Kind::PreTrade, _) => &[PRE],
            (market_ingest::Kind::PostTrade, market_core::SeriesKeyRule::VenueBook) => &[UK],
            (market_ingest::Kind::PostTrade, market_core::SeriesKeyRule::InstrumentMicCurrency) => &[UK, EU],
        };
        (Just(feed.feed().unwrap()), prop::sample::select(headers.to_vec()))
    })
}

fn event_lines(events: &[Event]) -> Vec<u32> {
    events.iter().map(|event| event.line().get()).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_bytes_never_panic(feed in feeds(), bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        if let Ok(parsed) = parse(&feed.0, version(), &bytes) {
            let mut lines: Vec<u32> = event_lines(&parsed.events);
            lines.extend(parsed.rejections.iter().map(|r| r.line.get()));
            lines.sort_unstable();
            lines.dedup();
            prop_assert_eq!(lines.len(), parsed.events.len() + parsed.rejections.len());
        }
    }

    #[test]
    fn every_line_of_a_known_layout_is_one_event_or_one_rejection(
        (feed, header, rows) in files(),
        crlf in any::<bool>(),
    ) {
        let text = std::iter::once(header.to_owned()).chain(rows.iter().cloned()).collect::<Vec<_>>();
        let text = text.join(if crlf { "\r\n" } else { "\n" });
        // A file in a layout its feed publishes is never refused as a whole.
        let parsed = parse(&feed, version(), text.as_bytes());
        prop_assert!(parsed.is_ok(), "{:?}", parsed);
        let parsed = parsed.unwrap();
        let expected: Vec<u32> = rows
            .iter()
            .zip(1_u32..)
            .filter(|(row, _)| !row.is_empty())
            .map(|(_, line)| line)
            .collect();
        let mut seen = event_lines(&parsed.events);
        seen.extend(parsed.rejections.iter().map(|r| r.line.get()));
        seen.sort_unstable();
        prop_assert_eq!(seen, expected);
        for event in &parsed.events {
            let source = match event {
                Event::Quote(quote) => quote.fields().source,
                Event::Trade(trade) => trade.fields().source,
            };
            prop_assert_eq!(source.file_version, version());
        }
        prop_assert_eq!(parse(&feed, version(), text.as_bytes()), Ok(parsed));
    }
}

/// The generator reaches the hard cases: events of both kinds, and rejections.
#[test]
fn the_generator_reaches_events_and_rejections() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let (mut quotes, mut trades, mut rejected) = (0, 0, 0);
    for _ in 0..500 {
        let (feed, header, rows) = files().new_tree(&mut runner).unwrap().current();
        let text = std::iter::once(header.to_owned())
            .chain(rows)
            .collect::<Vec<_>>()
            .join("\n");
        if let Ok(parsed) = parse(&feed, version(), text.as_bytes()) {
            for event in &parsed.events {
                match event {
                    Event::Quote(_) => quotes += 1,
                    Event::Trade(_) => trades += 1,
                }
            }
            rejected += parsed.rejections.len();
        }
    }
    assert!(rejected > 0, "no rejections");
    assert!(
        quotes > 100 && trades > 100,
        "too few events: quotes {quotes}, trades {trades}"
    );
}
