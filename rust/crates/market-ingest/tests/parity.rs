//! Parity with the Python parser on the synthetic DMD files in `tests/fixtures/dmd/<feed>/`.
//!
//! Each `<file>.csv` has a `<file>.python.json` beside it: the Python parser's rows and problem
//! counts, written by `python/tests/test_ingest_parity.py`, which also checks that the Python
//! parser still gives them. This test checks that the Rust parser keeps the same rows, with the
//! same line numbers and values, and skips the same lines.
//!
//! Compared: line, times, instrument identifier, prices and sizes (by exact value), currency,
//! venue, transaction id, flags and notation. Where the two differ by design (see the crate's
//! README), the comparison maps one onto the other:
//! - a publication time Python estimated from the file's minute is absent in Rust;
//! - a trade price Python has as missing is `Missing` in Rust, with the same notation and
//!   currency;
//! - Python's notional (price × quantity) is not compared: Rust keeps the reported one.
#![allow(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] functions; a failed unwrap or index is a failed test, and counts are small"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use market_core::{Decimal, FileName, FileVersionId, PriceUnit, TradePrice, UtcNanos};
use market_ingest::{Dmd, Event, FeedAdapter, HttpError, HttpGet, RowError, dmd_feed};
use serde_json::Value;

struct NoNetwork;

impl HttpGet for NoNetwork {
    fn get(&self, _url: &str) -> Result<Vec<u8>, HttpError> {
        Err(HttpError("tests use no network".to_owned()))
    }
}

fn fixtures() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dmd");
    let mut csvs = Vec::new();
    for feed in std::fs::read_dir(root).unwrap() {
        for file in std::fs::read_dir(feed.unwrap().path()).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "csv") {
                csvs.push(path);
            }
        }
    }
    csvs.sort();
    csvs
}

/// A time as the Python side computed it, in nanoseconds, independently of the Rust parser.
fn time(value: &Value) -> Option<UtcNanos> {
    value.as_i64().map(UtcNanos::from_nanos)
}

fn number(value: &Value) -> Option<Decimal> {
    value.as_str().map(|text| Decimal::parse(text).unwrap())
}

fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

#[test]
fn every_layout_has_a_fixture() {
    let feeds: BTreeSet<String> = fixtures()
        .iter()
        .map(|path| {
            path.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    for feed in ["lse-pre", "lse-post", "trq-eu-post", "echo-eu-post"] {
        assert!(feeds.contains(feed), "no fixture for {feed}");
    }
}

#[test]
fn the_rust_parser_agrees_with_the_python_parser() {
    for csv in fixtures() {
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(csv.with_extension("python.json")).unwrap())
                .unwrap();
        let feed = dmd_feed(expected["feed"].as_str().unwrap()).unwrap();
        let adapter = Dmd::new("https://dmd.example.com/api/web", &feed, NoNetwork).unwrap();
        let name = FileName::parse(expected["file"].as_str().unwrap()).unwrap();
        let version = FileVersionId::new(7).unwrap();
        let parsed = adapter
            .parse(&name, version, &std::fs::read(&csv).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", csv.display()));
        let at = csv.display();

        let header: Vec<&str> = expected["header"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h.as_str().unwrap())
            .collect();
        assert_eq!(parsed.header, header, "{at}: header");

        // The same lines are kept, and the rest are refused for the same reasons.
        let rows = expected["rows"].as_array().unwrap();
        let lines: Vec<u64> = rows.iter().map(|row| row["line"].as_u64().unwrap()).collect();
        let kept: Vec<u64> = parsed
            .events
            .iter()
            .map(|event| u64::from(event.line().get()))
            .collect();
        assert_eq!(kept, lines, "{at}: kept lines; refused: {:?}", parsed.rejections);
        let mut unpublished = 0;
        for (event, row) in parsed.events.iter().zip(rows) {
            assert_eq!(event_source(event), version, "{at}");
            match event {
                Event::Quote(quote) => {
                    let quote = quote.fields();
                    assert_eq!(
                        Some(quote.distributed.utc()),
                        time(&row["distributed_ns"]),
                        "{at}: {row}"
                    );
                    assert_eq!(
                        quote.instrument.as_ref().map(|i| i.as_str()),
                        text(&row["instrument"])
                    );
                    for (side, price, size) in [
                        (&quote.bid, "bid", "bid_size"),
                        (&quote.offer, "offer", "offer_size"),
                    ] {
                        assert_eq!(
                            side.as_ref().map(|level| level.price.value),
                            number(&row[price]),
                            "{at}: {row}"
                        );
                        assert_eq!(
                            side.as_ref().map(|level| level.size.value()),
                            number(&row[size]),
                            "{at}: {row}"
                        );
                        if let Some(level) = side {
                            assert_eq!(level.price.unit, PriceUnit::BookUnit);
                        }
                    }
                }
                Event::Trade(trade) => {
                    let trade = trade.fields();
                    assert_eq!(
                        trade.published.map(|p| p.utc()),
                        time(&row["published_ns"]),
                        "{at}: {row}"
                    );
                    unpublished += usize::from(trade.published.is_none());
                    assert_eq!(
                        trade.executed.map(|e| e.utc()),
                        time(&row["executed_ns"]),
                        "{at}: {row}"
                    );
                    assert_eq!(
                        trade.instrument.as_ref().map(|i| i.as_str()),
                        text(&row["instrument"])
                    );
                    // The currency and notation are compared for every report, with or
                    // without a price.
                    let value = match &trade.price {
                        TradePrice::Reported(price) => Some(price.value),
                        TradePrice::Missing(_) => None,
                    };
                    let (notation, unit) = (trade.price.notation(), Some(trade.price.unit()));
                    assert_eq!(value, number(&row["price"]), "{at}: {row}");
                    assert_eq!(notation.map(|n| n.code()), text(&row["notation"]), "{at}: {row}");
                    let currency = match unit {
                        Some(PriceUnit::Currency(code)) => Some(code.as_str()),
                        Some(PriceUnit::NotReported | PriceUnit::BookUnit) | None => None,
                    };
                    assert_eq!(currency, text(&row["currency"]), "{at}: {row}");
                    assert_eq!(
                        trade.quantity.map(|q| q.value()),
                        number(&row["quantity"]),
                        "{at}: {row}"
                    );
                    assert_eq!(
                        trade.execution_venue.as_ref().map(|m| m.as_str()),
                        text(&row["venue"])
                    );
                    assert_eq!(
                        trade.transaction_id.as_ref().map(|t| t.as_str()),
                        text(&row["transaction_id"])
                    );
                    let flags: Vec<&str> = trade.flags.iter().map(|f| f.as_str()).collect();
                    let expected_flags: Vec<&str> = row["flags"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|f| f.as_str().unwrap())
                        .collect();
                    assert_eq!(flags, expected_flags, "{at}: {row}");
                }
            }
        }

        // Python's problem counts, in Rust's terms.
        let mut no_instrument = 0;
        for (problem, count) in expected["problems"].as_object().unwrap() {
            let count = usize::try_from(count.as_u64().unwrap()).unwrap();
            match problem.as_str() {
                "no ISIN: line skipped" => no_instrument = count,
                "no publication time: file minute used" => assert_eq!(unpublished, count, "{at}"),
                other => panic!("{at}: Python reports {other:?}; a parity fixture must be read cleanly"),
            }
        }
        assert!(
            parsed
                .rejections
                .iter()
                .all(|r| r.reason == RowError::NoInstrument),
            "{at}: {:?}",
            parsed.rejections
        );
        assert_eq!(parsed.rejections.len(), no_instrument, "{at}");
    }
}

fn event_source(event: &Event) -> FileVersionId {
    match event {
        Event::Quote(quote) => quote.fields().source.file_version,
        Event::Trade(trade) => trade.fields().source.file_version,
    }
}
