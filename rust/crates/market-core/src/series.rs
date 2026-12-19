//! The series key: which fields of a row name the stream it belongs to, declared per feed.
//!
//! A feed whose venue gives an order-book id is keyed by that id; a feed without one is keyed by
//! its instrument identifier, MIC and currency. The price notation is never part of the key: it
//! travels on every event, and price aggregates group by series and notation.
//!
//! A blank field never becomes a key part. A row whose declared key field is blank gets no series
//! and stays unresolved; it is never filed under a key with a hole in it. The one exception is
//! the currency of a report priced in percent of nominal: such a price may legitimately have no
//! currency, so the key records that none was reported (`currency: None`), and no currency is
//! inferred from the notional or anywhere else.

use std::fmt;

use crate::codes::{CodeError, Currency, IdScheme, InstrumentCode, Mic, SourceVenue, VenueBookId};
use crate::ids::FeedId;
use crate::price::Notation;

/// The key rule a feed declares for its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeriesKeyRule {
    /// The venue's order-book id, scoped by the source venue. Books are kept apart even when
    /// they trade the same instrument in the same currency (lit and auction books, two lines).
    /// The book's ISIN, currency and MIC are attributes checked against reference data, not key
    /// parts.
    VenueBook,
    /// The instrument identifier with its scheme, the MIC and the currency, for feeds that give no
    /// book id.
    InstrumentMicCurrency,
}

/// The fields of one row a key may be built from, as delivered: an empty or white-space-only
/// field is blank. A field the feed does not have is passed as `""`. Fields the feed's rule does
/// not use are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyFields<'a> {
    /// The venue that scopes the book id.
    pub source_venue: &'a str,
    /// The venue's order-book id.
    pub book: &'a str,
    /// The scheme of `instrument`.
    pub scheme: IdScheme,
    /// The instrument identifier.
    pub instrument: &'a str,
    /// The MIC.
    pub mic: &'a str,
    /// The currency.
    pub currency: &'a str,
    /// The price notation. Not a key part, but a price in percent of nominal may come without a
    /// currency.
    pub notation: Option<Notation>,
}

/// A part of a series key, to name it in an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyPart {
    /// The source venue.
    SourceVenue,
    /// The book id.
    Book,
    /// The instrument identifier.
    Instrument,
    /// The MIC.
    Mic,
    /// The currency.
    Currency,
}

impl fmt::Display for KeyPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SourceVenue => "source venue",
            Self::Book => "book id",
            Self::Instrument => "instrument identifier",
            Self::Mic => "MIC",
            Self::Currency => "currency",
        })
    }
}

/// Why a row has no series key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeriesKeyError {
    /// A field the feed's key needs is blank.
    Blank(KeyPart),
    /// A field the feed's key needs is not a valid code.
    Invalid(KeyPart, CodeError),
}

impl fmt::Display for SeriesKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blank(part) => write!(f, "series key part {part} is blank"),
            Self::Invalid(part, error) => write!(f, "series key part {part}: {error}"),
        }
    }
}

impl std::error::Error for SeriesKeyError {}

/// The key of a series: what a feed itself uses to name a stream. Two rows with equal keys
/// belong to one series.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SeriesKey {
    /// Keyed by [`SeriesKeyRule::VenueBook`].
    VenueBook {
        /// The feed.
        feed: FeedId,
        /// The venue that scopes the book id.
        source_venue: SourceVenue,
        /// The venue's order-book id.
        book: VenueBookId,
    },
    /// Keyed by [`SeriesKeyRule::InstrumentMicCurrency`].
    InstrumentMicCurrency {
        /// The feed.
        feed: FeedId,
        /// The instrument identifier with its scheme.
        instrument: InstrumentCode,
        /// The MIC.
        mic: Mic,
        /// The currency, as reported. `None` only for a report priced in percent of nominal
        /// that gives no currency: that absence is recorded, never filled in.
        currency: Option<Currency>,
    },
}

impl SeriesKey {
    /// The feed the series belongs to.
    #[must_use]
    pub const fn feed(&self) -> &FeedId {
        match self {
            Self::VenueBook { feed, .. } | Self::InstrumentMicCurrency { feed, .. } => feed,
        }
    }

    /// The rule the key was built under.
    #[must_use]
    pub const fn rule(&self) -> SeriesKeyRule {
        match self {
            Self::VenueBook { .. } => SeriesKeyRule::VenueBook,
            Self::InstrumentMicCurrency { .. } => SeriesKeyRule::InstrumentMicCurrency,
        }
    }
}

/// Returns the field, or [`SeriesKeyError::Blank`] when it is empty or white space only, then
/// validates it with `parse`.
fn part<T>(
    which: KeyPart,
    text: &str,
    parse: impl FnOnce(&str) -> Result<T, CodeError>,
) -> Result<T, SeriesKeyError> {
    if text.trim().is_empty() {
        return Err(SeriesKeyError::Blank(which));
    }
    parse(text).map_err(|error| SeriesKeyError::Invalid(which, error))
}

/// Whether a row with this notation may have no currency in its instrument key: a price in
/// percent of nominal is a percentage, not an amount of a currency.
pub(crate) fn currency_optional(notation: Option<Notation>) -> bool {
    notation == Some(Notation::Percentage)
}

impl SeriesKeyRule {
    /// The key of a row of `feed` under this rule.
    ///
    /// # Errors
    /// [`SeriesKeyError::Blank`] when a field the rule needs is blank (the currency of a row
    /// priced in percent of nominal is not needed), [`SeriesKeyError::Invalid`] when it is not a
    /// valid code; the row then has no series.
    ///
    /// ```
    /// use market_core::{FeedId, IdScheme, KeyFields, SeriesKeyError, KeyPart, SeriesKeyRule};
    ///
    /// let feed = FeedId::parse("venue-pre")?;
    /// let row = KeyFields {
    ///     source_venue: "1", book: "12345", scheme: IdScheme::Isin, instrument: "", mic: "", currency: "",
    ///     notation: None,
    /// };
    /// assert!(SeriesKeyRule::VenueBook.key(&feed, &row).is_ok());
    /// assert_eq!(
    ///     SeriesKeyRule::InstrumentMicCurrency.key(&feed, &row),
    ///     Err(SeriesKeyError::Blank(KeyPart::Instrument)),
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn key(self, feed: &FeedId, row: &KeyFields<'_>) -> Result<SeriesKey, SeriesKeyError> {
        match self {
            Self::VenueBook => Ok(SeriesKey::VenueBook {
                feed: feed.clone(),
                source_venue: part(KeyPart::SourceVenue, row.source_venue, SourceVenue::parse)?,
                book: part(KeyPart::Book, row.book, VenueBookId::parse)?,
            }),
            Self::InstrumentMicCurrency => Ok(SeriesKey::InstrumentMicCurrency {
                feed: feed.clone(),
                instrument: part(KeyPart::Instrument, row.instrument, |text| {
                    InstrumentCode::parse(row.scheme, text)
                })?,
                mic: part(KeyPart::Mic, row.mic, Mic::parse)?,
                currency: if row.currency.trim().is_empty() && currency_optional(row.notation) {
                    None
                } else {
                    Some(part(KeyPart::Currency, row.currency, Currency::parse)?)
                },
            }),
        }
    }
}
