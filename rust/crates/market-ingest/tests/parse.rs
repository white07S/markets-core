//! What the parser refuses and how it reads what it keeps, through the public `parse`.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers outside #[test] functions; a failed unwrap or index is a failed test, and counts are small"
)]

use market_core::{
    CodeError, DecimalError, EventError, FeedId, FileVersionId, KeyPart, Lifecycle, MissingPrice,
    MissingPriceReason, Notation, PriceError, PriceUnit, SeriesKey, SeriesKeyError, SeriesKeyRule,
    TradePrice,
};
use market_ingest::{Column, Event, Feed, FileError, HeaderError, Kind, ParsedFile, RowError, parse};

const PRE: &str = "distributionTime;sourceVenue;instrumentId;instrumentIdentificationCode;bidLimitPrice;bidLimitSize;offerLimitPrice;offerLimitSize";
const UK: &str = "sourceVenue;instrumentId;transactionIdentificationCode;mifidPrice;mifidQuantity;tradingDateAndTime;instrumentIdentificationCodeType;instrumentIdentificationCode;priceNotation;priceCurrency;notionalAmount;notionalCurrency;venueOfExecution;publicationDateAndTime;mifidFlags";
const EU: &str = "Trading date and time;Instrument identification code;Price;Missing Price;Price currency;Price notation;Quantity;Venue of execution;Publication date and time;Transaction identification code;Flags";

fn feed(kind: Kind, key: SeriesKeyRule) -> Feed {
    Feed {
        id: FeedId::parse("venue-feed").unwrap(),
        kind,
        key,
    }
}

fn run(feed: &Feed, header: &str, rows: &[&str]) -> ParsedFile {
    let text = std::iter::once(header)
        .chain(rows.iter().copied())
        .collect::<Vec<_>>()
        .join("\n");
    parse(feed, FileVersionId::new(1).unwrap(), text.as_bytes()).unwrap()
}

fn pre(rows: &[&str]) -> ParsedFile {
    run(&feed(Kind::PreTrade, SeriesKeyRule::VenueBook), PRE, rows)
}

fn uk(rows: &[&str]) -> ParsedFile {
    run(&feed(Kind::PostTrade, SeriesKeyRule::VenueBook), UK, rows)
}

fn eu(rows: &[&str]) -> ParsedFile {
    run(
        &feed(Kind::PostTrade, SeriesKeyRule::InstrumentMicCurrency),
        EU,
        rows,
    )
}

fn refused(parsed: &ParsedFile) -> Vec<RowError> {
    assert!(parsed.events.is_empty(), "{:?}", parsed.events);
    parsed.rejections.iter().map(|r| r.reason.clone()).collect()
}

fn trade(parsed: &ParsedFile) -> market_core::TradeFields {
    assert!(parsed.rejections.is_empty(), "{:?}", parsed.rejections);
    match parsed.events.as_slice() {
        [Event::Trade(trade)] => trade.fields().clone(),
        other => panic!("one trade expected: {other:?}"),
    }
}

const T: &str = "2026-01-05T10:00:00Z";
const ISIN: &str = "ZZ0000000016";

#[test]
fn a_value_that_is_not_a_plain_decimal_refuses_the_row() {
    // Python reads these as floats or stores them as missing; here the row is refused.
    for (value, error) in [
        ("1O.5", DecimalError::Malformed),
        ("nan", DecimalError::Malformed),
        ("1e5", DecimalError::Malformed),
        (" 10", DecimalError::Malformed),
        ("+10", DecimalError::Malformed),
    ] {
        let parsed = pre(&[&format!("{T};1;101;{ISIN};{value};100;10.5;100")]);
        assert_eq!(
            refused(&parsed),
            [RowError::Number(Column::Bid, error)],
            "{value}"
        );
    }
    // Even on a side with no order, as Python counts it.
    let parsed = pre(&[&format!("{T};1;101;{ISIN};0;12x;10.5;100")]);
    assert_eq!(
        refused(&parsed),
        [RowError::Number(Column::BidSize, DecimalError::Malformed)]
    );
}

#[test]
fn a_quote_side_is_absent_at_a_zero_or_blank_price_and_needs_a_size_otherwise() {
    let parsed = pre(&[&format!("{T};1;101;{ISIN};0;0;;7")]);
    match parsed.events.as_slice() {
        [Event::Quote(quote)] => {
            assert_eq!((&quote.fields().bid, &quote.fields().offer), (&None, &None));
        }
        other => panic!("{other:?}"),
    }
    let parsed = pre(&[&format!("{T};1;101;{ISIN};10;;11;5")]);
    assert_eq!(refused(&parsed), [RowError::NoSize(Column::Bid)]);
    let parsed = pre(&[&format!("{T};1;101;{ISIN};10;-1;11;5")]);
    assert!(matches!(
        refused(&parsed).as_slice(),
        [RowError::Price(Column::BidSize, PriceError::NegativeQuantity(_))]
    ));
}

#[test]
fn a_quote_is_keyed_by_its_book_and_needs_its_time() {
    let parsed = pre(&[&format!("{T};1;101;{ISIN};10;1;11;5")]);
    match parsed.events.as_slice() {
        [Event::Quote(quote)] => match &quote.fields().series {
            SeriesKey::VenueBook {
                source_venue, book, ..
            } => {
                assert_eq!((source_venue.as_str(), book.as_str()), ("1", "101"));
            }
            other @ SeriesKey::InstrumentMicCurrency { .. } => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    let parsed = pre(&[
        &format!("{T};1;;{ISIN};10;1;11;5"),
        &format!(";1;101;{ISIN};10;1;11;5"),
    ]);
    assert_eq!(
        refused(&parsed),
        [
            RowError::SeriesKey(SeriesKeyError::Blank(KeyPart::Book)),
            RowError::Blank(Column::Distributed)
        ]
    );
    let parsed = pre(&[&format!("2026-01-05T10:00:00;1;101;{ISIN};10;1;11;5")]);
    assert_eq!(refused(&parsed), [RowError::Time(Column::Distributed)]);
}

#[test]
fn an_identifier_is_validated_and_a_blank_one_skips_the_line() {
    let parsed = pre(&[
        &format!("{T};1;101;ZZ0000000017;10;1;11;5"),
        &format!("{T};1;101;;10;1;11;5"),
        &format!("{T};1;101; ;10;1;11;5"),
    ]);
    assert_eq!(
        refused(&parsed),
        [
            RowError::Code(Column::Instrument, CodeError::CheckDigit),
            RowError::NoInstrument,
            RowError::NoInstrument
        ]
    );
    let counts = parsed.rejection_counts();
    assert_eq!(counts.get("no instrument identifier"), Some(&2));
    assert_eq!(counts.get("instrument identifier: invalid code"), Some(&1));
}

#[test]
fn an_identifier_type_selects_the_scheme() {
    let row = |kind: &str, code: &str| format!("1;7;T1;10;1;{T};{kind};{code};;GBP;;;XLON;{T};");
    let fields = trade(&uk(&[&row("UPI", "QZ1234567890")]));
    assert_eq!(fields.instrument.unwrap().scheme(), market_core::IdScheme::Upi);
    assert_eq!(
        refused(&uk(&[&row("CUSIP", ISIN)])),
        [RowError::UnknownScheme("CUSIP".to_owned())]
    );
}

#[test]
fn a_report_without_a_publication_time_keeps_it_unknown() {
    let fields = trade(&uk(&[&format!("1;7;T1;10;1;{T};;{ISIN};;GBP;;;XLON;;")]));
    assert_eq!(fields.published, None);
    assert!(fields.executed.is_some());
    let parsed = uk(&[&format!("1;7;T1;10;1;;;{ISIN};;GBP;;;XLON;;")]);
    assert_eq!(refused(&parsed), [RowError::Event(EventError::NoTime)]);
}

#[test]
fn the_notional_is_the_reported_one() {
    let fields = trade(&uk(&[&format!(
        "1;7;T1;99.5;2000;{T};;{ISIN};PERC;GBP;1990;GBP;XLON;{T};"
    )]));
    let notional = fields.notional.clone().unwrap();
    assert_eq!(notional.value.to_string(), "1990");
    assert_eq!(notional.currency.unwrap().as_str(), "GBP");
    let fields = trade(&uk(&[&format!(
        "1;7;T1;99.5;2000;{T};;{ISIN};PERC;GBP;;;XLON;{T};"
    )]));
    assert_eq!(fields.notional, None);
}

#[test]
fn a_missing_price_keeps_its_reason_and_a_blank_one_invents_none() {
    let row = |price: &str, reason: &str| format!("{T};{ISIN};{price};{reason};EUR;PERC;5;XOFF;{T};T1;");
    let missing = |reason| {
        TradePrice::Missing(MissingPrice {
            reason,
            notation: Some(Notation::Percentage),
            unit: PriceUnit::Currency(market_core::Currency::parse("EUR").unwrap()),
        })
    };
    // Review finding: the notation and currency are kept without a price.
    assert_eq!(
        trade(&eu(&[&row("", "PNDG")])).price,
        missing(Some(MissingPriceReason::Pending))
    );
    assert_eq!(trade(&eu(&[&row("", "")])).price, missing(None));
    assert_eq!(
        refused(&eu(&[&row("1", "PNDG")])),
        [RowError::PriceAndMissingReason]
    );
    assert!(matches!(
        refused(&eu(&[&row("", "LATE")])).as_slice(),
        [RowError::Price(
            Column::MissingPrice,
            PriceError::UnknownMissingPrice(_)
        )]
    ));
}

#[test]
fn an_instrument_keyed_row_needs_its_mic_and_currency() {
    let row = |currency: &str, venue: &str| format!("{T};{ISIN};10;;{currency};;5;{venue};{T};T1;");
    let fields = trade(&eu(&[&row("EUR", "XOFF")]));
    let eur = PriceUnit::Currency(market_core::Currency::parse("EUR").unwrap());
    assert!(
        matches!(&fields.price, TradePrice::Reported(price) if price.unit == eur),
        "{:?}",
        fields.price
    );
    assert_eq!(
        refused(&eu(&[&row("", "XOFF"), &row("EUR", "")])),
        [
            RowError::SeriesKey(SeriesKeyError::Blank(KeyPart::Currency)),
            RowError::SeriesKey(SeriesKeyError::Blank(KeyPart::Mic))
        ]
    );
}

/// Issue #68: on an instrument-keyed feed, a report priced in percent of nominal with no price
/// currency is kept, with its notation, its price unit not reported and its series keyed without
/// a currency. The notional keeps its own currency, and no currency is inferred from it.
#[test]
fn a_percentage_price_without_a_currency_is_kept_without_one() {
    let check = |fields: &market_core::TradeFields| {
        assert!(
            matches!(
                &fields.price,
                TradePrice::Reported(price)
                    if price.notation == Some(Notation::Percentage) && price.unit == PriceUnit::NotReported
            ),
            "{:?}",
            fields.price
        );
        assert!(
            matches!(
                &fields.series,
                SeriesKey::InstrumentMicCurrency { currency: None, .. }
            ),
            "{:?}",
            fields.series
        );
    };
    // UK layout, as the TRADEcho UK reports declare it.
    let echo = feed(Kind::PostTrade, SeriesKeyRule::InstrumentMicCurrency);
    let fields = trade(&run(
        &echo,
        UK,
        &[&format!(
            ";;T1;99.875;;{T};ISIN;{ISIN};PERC;;1000000;EUR;XOFF;{T};"
        )],
    ));
    check(&fields);
    let notional = fields.notional.unwrap();
    assert_eq!(
        (notional.value.to_string(), notional.currency.unwrap().as_str()),
        ("1000000".to_owned(), "EUR")
    );
    // EU layout, with and without a price.
    let row = |price: &str, reason: &str, notation: &str| {
        format!("{T};{ISIN};{price};{reason};;{notation};;XOFF;{T};T1;")
    };
    check(&trade(&eu(&[&row("101.5", "", "PERC")])));
    let pending = trade(&eu(&[&row("", "PNDG", "PERC")]));
    assert_eq!(
        pending.price,
        TradePrice::Missing(MissingPrice {
            reason: Some(MissingPriceReason::Pending),
            notation: Some(Notation::Percentage),
            unit: PriceUnit::NotReported,
        })
    );
    // Any other notation, or none, still needs the currency.
    for notation in ["MONE", "YIEL", "BAPO", ""] {
        assert_eq!(
            refused(&eu(&[&row("101.5", "", notation)])),
            [RowError::SeriesKey(SeriesKeyError::Blank(KeyPart::Currency))],
            "{notation}"
        );
    }
}

#[test]
fn correction_flags_set_the_lifecycle() {
    let row = |tid: &str, flags: &str| format!("{T};{ISIN};10;;EUR;;5;XOFF;{T};{tid};{flags}");
    assert_eq!(trade(&eu(&[&row("T1", ",,CANC")])).lifecycle, Lifecycle::Cancel);
    assert_eq!(trade(&eu(&[&row("T1", "AMND")])).lifecycle, Lifecycle::Amend);
    assert_eq!(
        trade(&eu(&[&row("T1", "RFPT,,ALGO,RFPT")])).flags.iter().count(),
        2
    );
    assert_eq!(
        refused(&eu(&[&row("", "CANC"), &row("T1", "CANC,AMND")])),
        [
            RowError::Event(EventError::NoTransactionId(Lifecycle::Cancel)),
            RowError::Event(EventError::LifecycleFlags(Lifecycle::Cancel))
        ]
    );
    assert!(matches!(
        refused(&eu(&[&row("T1", "canc")])).as_slice(),
        [RowError::Code(Column::Flags, _)]
    ));
}

#[test]
fn a_short_row_is_padded_and_line_numbers_count_empty_lines() {
    let parsed = pre(&["", &format!("{T};1;101;{ISIN};10;1"), ""]);
    match parsed.events.as_slice() {
        [Event::Quote(quote)] => {
            assert_eq!(quote.fields().source.line.get(), 2);
            assert_eq!(quote.fields().offer, None);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_file_that_cannot_be_read_as_a_whole_is_refused() {
    let feed = feed(Kind::PreTrade, SeriesKeyRule::VenueBook);
    let version = FileVersionId::new(1).unwrap();
    for text in ["", "\n", " \nx"] {
        assert_eq!(
            parse(&feed, version, text.as_bytes()),
            Err(FileError::NoHeader),
            "{text:?}"
        );
    }
    assert_eq!(parse(&feed, version, b"\xff\xfe"), Err(FileError::NotUtf8));
    assert_eq!(
        parse(&feed, version, b"distributionTime;instrumentIdentificationCode\n"),
        Err(FileError::Header(HeaderError::Missing(Column::SourceVenue)))
    );
    // An instrument-keyed feed needs the venue of execution; the pre-trade layout has none.
    let keyed = Feed {
        key: SeriesKeyRule::InstrumentMicCurrency,
        ..feed.clone()
    };
    assert_eq!(
        parse(&keyed, version, PRE.as_bytes()),
        Err(FileError::Header(HeaderError::Missing(Column::Venue)))
    );
    let with_bom = format!("\u{feff}{PRE}\n{T};1;101;{ISIN};10;1;11;5\n");
    assert_eq!(
        parse(&feed, version, with_bom.as_bytes()).unwrap().events.len(),
        1
    );
}

/// Review finding: a leap second (`:60`) is refused, not clamped to `:59`; times are exact to
/// the nanosecond, checked against values computed by hand.
#[test]
fn times_are_exact_and_a_leap_second_is_refused() {
    let quote_at = |time: &str| -> Result<i64, Vec<RowError>> {
        let parsed = pre(&[&format!("{time};1;101;{ISIN};10;1;11;5")]);
        match parsed.events.as_slice() {
            [Event::Quote(quote)] => Ok(quote.fields().distributed.utc().nanos()),
            _ => Err(refused(&parsed)),
        }
    };
    // 2026-01-05T10:01:00Z is 1_767_607_260 s after the epoch.
    assert_eq!(
        quote_at("2026-01-05T10:01:59.123456789Z"),
        Ok(1_767_607_319_123_456_789)
    );
    assert_eq!(quote_at("2026-01-05T10:01:59.5Z"), Ok(1_767_607_319_500_000_000));
    assert_eq!(
        quote_at("2026-01-05T11:01:59.000001+01:00"),
        Ok(1_767_607_319_000_001_000)
    );
    // The widest offsets RFC 3339 allows, against values computed by hand (±86_340 s).
    assert_eq!(
        quote_at("2026-01-05T10:01:00+23:59"),
        Ok(1_767_520_920_000_000_000)
    );
    assert_eq!(
        quote_at("2026-01-05T10:01:00-23:59"),
        Ok(1_767_693_600_000_000_000)
    );
    for leap in [
        "2026-01-05T10:01:60.123456789Z",
        "2026-12-31T23:59:60Z",
        // Shapes other than RFC 3339's are refused too, not left to a lenient reader.
        "2026-01-05 10:01:59Z",
        "2026-01-05T10:01:59,5Z",
        "2026-01-05T10:01:59.1234567891Z",
        "2026-01-05T10:01:59z",
        "2026-01-05T10:01:59+0100",
        // Review finding: an offset beyond RFC 3339's ±23:59 is refused, not read as a
        // neighbouring day.
        "2026-01-05T10:01:00+24:00",
        "2026-01-05T10:01:00-25:59",
        "2026-01-05T10:01:00+23:60",
    ] {
        assert_eq!(
            quote_at(leap),
            Err(vec![RowError::Time(Column::Distributed)]),
            "{leap}"
        );
    }
}

/// A stored line read again with its header gives the digest the parser gave the report.
#[test]
fn a_stored_line_gives_the_digest_its_report_got() {
    let line = format!("1;7;T-1;10;100;{T};;{ISIN};MONE;GBP;;;XLON;{T};,,,,,,");
    let parsed = uk(&[&line]);
    let header: Vec<String> = UK.split(';').map(str::to_owned).collect();
    assert_eq!(
        market_ingest::trade_line_digest(&header, &line),
        trade(&parsed).line_digest
    );
    assert_eq!(market_ingest::trade_line_digest(&["a".to_owned()], &line), None);
}
