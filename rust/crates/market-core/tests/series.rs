//! Series keys: declared per feed, never built from a blank field.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    reason = "tests compute expected values on small inputs"
)]

use market_core::{
    CodeError, FeedId, IdScheme, KeyFields, KeyPart, SeriesKey, SeriesKeyError, SeriesKeyRule,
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
