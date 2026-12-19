//! Series keys: declared per feed, never built from a blank field.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    reason = "tests compute expected values on small inputs"
)]

use market_core::resolution::Request;
use market_core::{
    CodeError, Currency, FeedId, FileVersionId, IdScheme, InstrumentCode, Isin, KeyFields, KeyPart,
    LineNumber, Mic, Notation, SeriesKey, SeriesKeyError, SeriesKeyRule, SourceRecordId, SourceRow, UtcNanos,
};
use proptest::prelude::*;

fn feed() -> FeedId {
    FeedId::parse("example-post").unwrap()
}

fn row<'a>() -> KeyFields<'a> {
    KeyFields {
        source_venue: "7",
        book: "100200",
        scheme: IdScheme::Isin,
        instrument: "US0378331005",
        mic: "XOFF",
        currency: "EUR",
        notation: None,
    }
}

#[test]
fn a_book_keyed_feed_ignores_isin_mic_and_currency() {
    let lit = SeriesKeyRule::VenueBook.key(&feed(), &row()).unwrap();
    let other_line = SeriesKeyRule::VenueBook
        .key(
            &feed(),
            &KeyFields {
                currency: "GBX",
                ..row()
            },
        )
        .unwrap();
    assert_eq!(lit, other_line);
    let other_book = SeriesKeyRule::VenueBook
        .key(
            &feed(),
            &KeyFields {
                book: "100201",
                ..row()
            },
        )
        .unwrap();
    assert_ne!(lit, other_book, "two books of one ISIN are two series");
    assert_eq!(lit.rule(), SeriesKeyRule::VenueBook);
    assert_eq!(lit.feed(), &feed());
}

#[test]
fn an_identifier_keyed_feed_splits_by_mic_and_currency() {
    let rule = SeriesKeyRule::InstrumentMicCurrency;
    let eur = rule.key(&feed(), &row()).unwrap();
    assert_ne!(
        eur,
        rule.key(
            &feed(),
            &KeyFields {
                currency: "GBP",
                ..row()
            }
        )
        .unwrap()
    );
    assert_ne!(
        eur,
        rule.key(&feed(), &KeyFields { mic: "SINT", ..row() }).unwrap()
    );
    let upi = rule
        .key(
            &feed(),
            &KeyFields {
                scheme: IdScheme::Upi,
                instrument: "QZ0000000001",
                ..row()
            },
        )
        .unwrap();
    assert!(matches!(upi, SeriesKey::InstrumentMicCurrency { .. }));
}

#[test]
fn a_blank_key_field_gives_no_series() {
    let rule = SeriesKeyRule::InstrumentMicCurrency;
    assert_eq!(
        rule.key(
            &feed(),
            &KeyFields {
                currency: "",
                ..row()
            }
        ),
        Err(SeriesKeyError::Blank(KeyPart::Currency))
    );
    assert_eq!(
        rule.key(&feed(), &KeyFields { mic: "    ", ..row() }),
        Err(SeriesKeyError::Blank(KeyPart::Mic))
    );
    assert_eq!(
        SeriesKeyRule::VenueBook.key(
            &feed(),
            &KeyFields {
                source_venue: "",
                ..row()
            }
        ),
        Err(SeriesKeyError::Blank(KeyPart::SourceVenue))
    );
    assert_eq!(
        rule.key(
            &feed(),
            &KeyFields {
                currency: "gbp",
                ..row()
            }
        ),
        Err(SeriesKeyError::Invalid(
            KeyPart::Currency,
            CodeError::Character {
                position: 0,
                found: 'g'
            }
        ))
    );
}

/// Issue #68: a price in percent of nominal may have no currency. Its key records that none was
/// reported, apart from the same instrument's series in a currency, and nothing is inferred.
#[test]
fn a_percentage_price_without_a_currency_is_keyed_without_one() {
    let rule = SeriesKeyRule::InstrumentMicCurrency;
    let perc = |currency| KeyFields {
        currency,
        notation: Some(Notation::Percentage),
        ..row()
    };
    let none = rule.key(&feed(), &perc("")).unwrap();
    assert!(matches!(
        &none,
        SeriesKey::InstrumentMicCurrency { currency: None, .. }
    ));
    assert_eq!(rule.key(&feed(), &perc(" \t")).unwrap(), none);
    let eur = rule.key(&feed(), &perc("EUR")).unwrap();
    assert!(matches!(
        &eur,
        SeriesKey::InstrumentMicCurrency { currency: Some(c), .. } if *c == Currency::parse("EUR").unwrap()
    ));
    assert_ne!(none, eur, "no currency is a series of its own, not the EUR one");
    // A currency that is given is still checked.
    assert!(matches!(
        rule.key(&feed(), &perc("eur")),
        Err(SeriesKeyError::Invalid(KeyPart::Currency, _))
    ));
    // Every other notation, or none, still needs a currency.
    for notation in [
        None,
        Some(Notation::Monetary),
        Some(Notation::Yield),
        Some(Notation::BasisPoints),
    ] {
        assert_eq!(
            rule.key(
                &feed(),
                &KeyFields {
                    currency: "",
                    notation,
                    ..row()
                }
            ),
            Err(SeriesKeyError::Blank(KeyPart::Currency)),
            "{notation:?}"
        );
    }
    // A book-keyed feed has no currency part whatever the notation.
    assert!(SeriesKeyRule::VenueBook.key(&feed(), &perc("")).is_ok());
}

/// The resolver's request keys a row as the parser does: without a currency only when priced in
/// percent of nominal.
#[test]
fn a_resolution_request_keys_a_percentage_price_without_a_currency() {
    let request = |notation| Request {
        source: SourceRow {
            file_version: FileVersionId::new(1).unwrap(),
            line: LineNumber::new(1).unwrap(),
        },
        input: SourceRecordId::new(1).unwrap(),
        feed: feed(),
        key_rule: SeriesKeyRule::InstrumentMicCurrency,
        book: None,
        instrument: Some(InstrumentCode::Isin(Isin::parse("US0378331005").unwrap())),
        mic: Some(Mic::parse("XOFF").unwrap()),
        currency: None,
        notation,
        trade_day: 20_000,
        known_at: UtcNanos::from_nanos(0),
        proposal: None,
    };
    let parsed = SeriesKeyRule::InstrumentMicCurrency
        .key(
            &feed(),
            &KeyFields {
                currency: "",
                notation: Some(Notation::Percentage),
                ..row()
            },
        )
        .unwrap();
    assert_eq!(request(Some(Notation::Percentage)).series_key(), Some(parsed));
    assert_eq!(request(Some(Notation::Monetary)).series_key(), None);
    assert_eq!(request(None).series_key(), None);
}

proptest! {
    #[test]
    fn white_space_in_any_declared_part_is_blank(blank in "[ \t\u{a0}\u{2003}\u{3000}]{0,6}", which in 0_usize..5) {
        let mut fields = row();
        let (rule, part) = match which {
            0 => { fields.source_venue = &blank; (SeriesKeyRule::VenueBook, KeyPart::SourceVenue) }
            1 => { fields.book = &blank; (SeriesKeyRule::VenueBook, KeyPart::Book) }
            2 => { fields.instrument = &blank; (SeriesKeyRule::InstrumentMicCurrency, KeyPart::Instrument) }
            3 => { fields.mic = &blank; (SeriesKeyRule::InstrumentMicCurrency, KeyPart::Mic) }
            _ => { fields.currency = &blank; (SeriesKeyRule::InstrumentMicCurrency, KeyPart::Currency) }
        };
        prop_assert_eq!(rule.key(&feed(), &fields), Err(SeriesKeyError::Blank(part)));
    }
}
