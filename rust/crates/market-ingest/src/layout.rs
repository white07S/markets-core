//! Which column of a file holds which field, read from the file's own header.
//!
//! The DMD feeds use three headings for the same fields: pre-trade (`bidLimitPrice`, ...), UK
//! post-trade (`mifidPrice`, ...) and EU post-trade (`Price`, ...). A heading is matched with
//! case, spaces, digits and punctuation ignored, as the Python parser does, so the mapping is
//! made per file version and a reordered or renamed column is followed rather than assumed.

use std::fmt;

use market_core::SeriesKeyRule;

/// What a feed publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Pre-trade: one row per change of a book's best bid and offer.
    PreTrade,
    /// Post-trade: one row per published trade report.
    PostTrade,
}

/// A field the parser reads, named after what it holds rather than after any one heading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Column {
    /// When the source distributed the row (`distributionTime`).
    Distributed,
    /// When the trade executed (`tradingDateAndTime`).
    Executed,
    /// When the report was published (`publicationDateAndTime`).
    Published,
    /// The venue that scopes the book id (`sourceVenue`).
    SourceVenue,
    /// The venue's order-book id (`instrumentId`).
    Book,
    /// The instrument identifier (`instrumentIdentificationCode`).
    Instrument,
    /// The instrument identifier's scheme (`instrumentIdentificationCodeType`).
    InstrumentScheme,
    /// The best bid's price.
    Bid,
    /// The size at the best bid.
    BidSize,
    /// The best offer's price.
    Offer,
    /// The size at the best offer.
    OfferSize,
    /// A trade's price (`mifidPrice`, `Price`).
    Price,
    /// Why a trade has no price (`Missing Price`).
    MissingPrice,
    /// The price's currency.
    Currency,
    /// The price notation.
    Notation,
    /// The quantity (`mifidQuantity`, `Quantity`).
    Quantity,
    /// The notional amount.
    Notional,
    /// The notional's currency.
    NotionalCurrency,
    /// The MIC of the venue of execution.
    Venue,
    /// The transaction identification code.
    TransactionId,
    /// The MiFID flags (`mifidFlags`, `Flags`).
    Flags,
}

impl fmt::Display for Column {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Distributed => "distribution time",
            Self::Executed => "execution time",
            Self::Published => "publication time",
            Self::SourceVenue => "source venue",
            Self::Book => "book id",
            Self::Instrument => "instrument identifier",
            Self::InstrumentScheme => "instrument identifier type",
            Self::Bid => "bid price",
            Self::BidSize => "bid size",
            Self::Offer => "offer price",
            Self::OfferSize => "offer size",
            Self::Price => "price",
            Self::MissingPrice => "missing-price reason",
            Self::Currency => "price currency",
            Self::Notation => "price notation",
            Self::Quantity => "quantity",
            Self::Notional => "notional amount",
            Self::NotionalCurrency => "notional currency",
            Self::Venue => "venue of execution",
            Self::TransactionId => "transaction id",
            Self::Flags => "flags",
        })
    }
}

/// The headings each field is found under, after [`heading_key`], in order of preference.
/// The first eight pre-trade and ten post-trade entries are the Python parser's `PRE` and
/// `POST`; the rest are fields the Python parser does not read.
const PRE_TRADE: &[(Column, &[&str])] = &[
    (Column::Distributed, &["distributiontime"]),
    (Column::Instrument, &["instrumentidentificationcode"]),
    (Column::Bid, &["bidlimitprice"]),
    (Column::BidSize, &["bidlimitsize"]),
    (Column::Offer, &["offerlimitprice"]),
    (Column::OfferSize, &["offerlimitsize"]),
    (Column::SourceVenue, &["sourcevenue"]),
    (Column::Book, &["instrumentid"]),
];
const POST_TRADE: &[(Column, &[&str])] = &[
    (Column::Executed, &["tradingdateandtime"]),
    (Column::Published, &["publicationdateandtime"]),
    (Column::Instrument, &["instrumentidentificationcode"]),
    (Column::Price, &["mifidprice", "price"]),
    (Column::Quantity, &["mifidquantity", "quantity"]),
    (Column::Currency, &["pricecurrency"]),
    (Column::Venue, &["venueofexecution"]),
    (Column::TransactionId, &["transactionidentificationcode"]),
    (Column::Flags, &["mifidflags", "flags"]),
    (Column::Notation, &["pricenotation"]),
    (Column::Distributed, &["distributiontime"]),
    (Column::SourceVenue, &["sourcevenue"]),
    (Column::Book, &["instrumentid"]),
    (Column::InstrumentScheme, &["instrumentidentificationcodetype"]),
    (Column::MissingPrice, &["missingprice"]),
    (Column::Notional, &["notionalamount"]),
    (Column::NotionalCurrency, &["notionalcurrency"]),
];

/// A heading reduced to its lower-case ASCII letters: `Price currency` and `priceCurrency` are
/// both `pricecurrency`.
fn heading_key(heading: &str) -> String {
    heading
        .chars()
        .flat_map(char::to_lowercase)
        .filter(char::is_ascii_lowercase)
        .collect()
}

/// Why a header cannot be read: the file's layout is not one this parser knows, so the file is
/// quarantined rather than read with a guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderError {
    /// A field the feed needs has no column.
    Missing(Column),
    /// Two columns have the heading a field is found under, so which one holds it is unknown.
    Ambiguous(Column),
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(column) => write!(f, "no {column} column"),
            Self::Ambiguous(column) => write!(f, "more than one {column} column"),
        }
    }
}

impl std::error::Error for HeaderError {}

/// Where each field is in the rows of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Columns(Vec<(Column, usize)>);

impl Columns {
    /// Maps `header` for a feed of `kind` keyed by `rule`.
    ///
    /// Every file needs its instrument identifier and its own timestamp (distribution time for
    /// quotes, execution time for trades), as in the Python parser, and the columns its series
    /// key is built from: a book-keyed feed its source venue and book id, an instrument-keyed
    /// feed its venue of execution and currency.
    pub(crate) fn map(header: &[String], kind: Kind, rule: SeriesKeyRule) -> Result<Self, HeaderError> {
        let keys: Vec<String> = header.iter().map(|heading| heading_key(heading)).collect();
        let wanted = match kind {
            Kind::PreTrade => PRE_TRADE,
            Kind::PostTrade => POST_TRADE,
        };
        let mut found = Vec::with_capacity(wanted.len());
        for &(column, aliases) in wanted {
            let Some(alias) = aliases.iter().find(|alias| keys.iter().any(|key| key == *alias)) else {
                continue;
            };
            let mut at = keys
                .iter()
                .enumerate()
                .filter(|(_, key)| key == alias)
                .map(|(i, _)| i);
            if let (Some(index), None) = (at.next(), at.next()) {
                found.push((column, index));
            } else {
                return Err(HeaderError::Ambiguous(column));
            }
        }
        let columns = Self(found);
        let time = match kind {
            Kind::PreTrade => Column::Distributed,
            Kind::PostTrade => Column::Executed,
        };
        let key: &[Column] = match rule {
            SeriesKeyRule::VenueBook => &[Column::SourceVenue, Column::Book],
            SeriesKeyRule::InstrumentMicCurrency => &[Column::Venue, Column::Currency],
        };
        for &needed in [Column::Instrument, time].iter().chain(key) {
            if columns.index(needed).is_none() {
                return Err(HeaderError::Missing(needed));
            }
        }
        Ok(columns)
    }

    /// Where `column` is in a row, if the file has it.
    pub(crate) fn index(&self, column: Column) -> Option<usize> {
        self.0.iter().find(|(c, _)| *c == column).map(|&(_, index)| index)
    }

    /// The field `column` of a row, or `""` when the file has no such column or the row is
    /// shorter than the header (a short row is padded with empty fields, as in Python).
    pub(crate) fn get<'a>(&self, row: &'a [String], column: Column) -> &'a str {
        self.index(column)
            .and_then(|index| row.get(index))
            .map_or("", String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::{Column, Columns, HeaderError, Kind, heading_key};
    use market_core::SeriesKeyRule;

    fn header(text: &str) -> Vec<String> {
        text.split(';').map(str::to_owned).collect()
    }

    #[test]
    fn headings_ignore_case_spaces_and_punctuation() {
        assert_eq!(heading_key("Price currency"), "pricecurrency");
        assert_eq!(heading_key("mifid_Price2"), "mifidprice");
    }

    #[test]
    fn the_first_alias_present_wins() {
        let columns = Columns::map(
            &header(
                "tradingDateAndTime;Price;mifidPrice;instrumentIdentificationCode;sourceVenue;instrumentId",
            ),
            Kind::PostTrade,
            SeriesKeyRule::VenueBook,
        )
        .unwrap();
        let row = header("t;1;2;i;v;b");
        assert_eq!(columns.get(&row, Column::Price), "2");
        assert_eq!(columns.get(&row, Column::Quantity), "");
    }

    #[test]
    fn a_duplicate_or_missing_column_refuses_the_layout() {
        assert_eq!(
            Columns::map(
                &header("distributionTime;instrumentIdentificationCode;Instrument Identification Code"),
                Kind::PreTrade,
                SeriesKeyRule::VenueBook,
            ),
            Err(HeaderError::Ambiguous(Column::Instrument))
        );
        assert_eq!(
            Columns::map(
                &header("distributionTime;instrumentIdentificationCode"),
                Kind::PreTrade,
                SeriesKeyRule::VenueBook,
            ),
            Err(HeaderError::Missing(Column::SourceVenue))
        );
    }
}
