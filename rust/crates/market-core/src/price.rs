//! Prices, quantities and notionals as reported, each an exact [`Decimal`] with its unit.
//!
//! Nothing here converts between notations, between major and minor currency units, or from a
//! quantity to a nominal: a value is kept as the source reported it, with what the row says
//! about its unit.

use std::fmt;

use crate::codes::Currency;
use crate::decimal::Decimal;

/// Why a price or quantity was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PriceError {
    /// A quantity below zero.
    NegativeQuantity(Decimal),
    /// A price notation code other than `MONE`, `PERC`, `YIEL` or `BAPO`.
    UnknownNotation(String),
    /// A missing-price code other than `PNDG` or `NOAP`.
    UnknownMissingPrice(String),
}

impl fmt::Display for PriceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NegativeQuantity(value) => write!(f, "quantity {value} is negative"),
            Self::UnknownNotation(code) => write!(f, "unknown price notation {code:?}"),
            Self::UnknownMissingPrice(code) => write!(f, "unknown missing-price code {code:?}"),
        }
    }
}

impl std::error::Error for PriceError {}

/// How a price is expressed (MiFID II price notation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Notation {
    /// `MONE`: an amount of money per unit.
    Monetary,
    /// `PERC`: a percentage of nominal.
    Percentage,
    /// `YIEL`: a yield.
    Yield,
    /// `BAPO`: basis points.
    BasisPoints,
}

impl Notation {
    /// Reads a four-letter notation code exactly as delivered.
    ///
    /// # Errors
    /// [`PriceError::UnknownNotation`] for any other text, a blank included: a blank notation is
    /// absent (`None` on the price), never a notation.
    pub fn from_code(code: &str) -> Result<Self, PriceError> {
        match code {
            "MONE" => Ok(Self::Monetary),
            "PERC" => Ok(Self::Percentage),
            "YIEL" => Ok(Self::Yield),
            "BAPO" => Ok(Self::BasisPoints),
            other => Err(PriceError::UnknownNotation(other.to_owned())),
        }
    }

    /// The four-letter code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Monetary => "MONE",
            Self::Percentage => "PERC",
            Self::Yield => "YIEL",
            Self::BasisPoints => "BAPO",
        }
    }
}

/// What a price's number is counted in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PriceUnit {
    /// The currency the row reports with the price, minor units included (`GBX`), as reported.
    Currency(Currency),
    /// The order book's own quote unit, which the row does not carry: it is the quote currency of
    /// the listing the book belongs to, known only once the series is resolved through reference
    /// data. Pre-trade rows are in this unit.
    BookUnit,
    /// The row has a currency field and it is blank.
    NotReported,
}

/// A price as reported: an exact number, its notation and its unit.
///
/// A price may be zero or negative (yields, spreads, some contracts); sign is the instrument's
/// business, not this type's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Price {
    /// The number as reported.
    pub value: Decimal,
    /// The notation the row gives, or `None` when it gives none (pre-trade rows; a blank field).
    pub notation: Option<Notation>,
    /// What the number is counted in.
    pub unit: PriceUnit,
}

impl PriceUnit {
    /// The unit as stored and shown: the currency's code, `book` or `not_reported`.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Currency(currency) => currency.as_str(),
            Self::BookUnit => "book",
            Self::NotReported => "not_reported",
        }
    }
}

/// A quantity as reported: a number of units of the instrument (shares, contracts, or nominal
/// where the feed reports that), never below zero. The feed decides what one unit is; nothing
/// here infers a nominal or a scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Quantity(Decimal);

impl Quantity {
    /// A quantity of `value` units.
    ///
    /// # Errors
    /// [`PriceError::NegativeQuantity`] below zero.
    pub fn new(value: Decimal) -> Result<Self, PriceError> {
        if value.is_negative() {
            Err(PriceError::NegativeQuantity(value))
        } else {
            Ok(Self(value))
        }
    }

    /// The number.
    #[must_use]
    pub const fn value(self) -> Decimal {
        self.0
    }
}

/// A notional amount as reported, with the currency the row gives for it.
///
/// What the amount means differs between rows of one feed (a cash amount; minor units when the
/// currency is blank; a repeat of the quantity), so it is stored as reported and never derived
/// from, or used to derive, a price or a quantity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Notional {
    /// The number as reported.
    pub value: Decimal,
    /// The notional's currency, or `None` when the field is blank.
    pub currency: Option<Currency>,
}

/// Why a trade report carries no price (MiFID II RTS 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MissingPriceReason {
    /// `PNDG`: the price was not yet available when the trade was published.
    Pending,
    /// `NOAP`: no price applies.
    NotApplicable,
}

impl MissingPriceReason {
    /// Reads a four-letter missing-price code exactly as delivered.
    ///
    /// # Errors
    /// [`PriceError::UnknownMissingPrice`] for any other text.
    pub fn from_code(code: &str) -> Result<Self, PriceError> {
        match code {
            "PNDG" => Ok(Self::Pending),
            "NOAP" => Ok(Self::NotApplicable),
            other => Err(PriceError::UnknownMissingPrice(other.to_owned())),
        }
    }

    /// The four-letter code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Pending => "PNDG",
            Self::NotApplicable => "NOAP",
        }
    }
}

/// A trade report without a price: why, if the row says, and what the row says about the price
/// it does not give. The notation and currency of a report are kept whether or not it has a
/// price, so a pending price loses neither.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MissingPrice {
    /// The reason (`PNDG`, `NOAP`), or `None` when the price is blank and the row states none:
    /// no reason is invented.
    pub reason: Option<MissingPriceReason>,
    /// The notation the row gives, if any.
    pub notation: Option<Notation>,
    /// The unit the row gives for its price.
    pub unit: PriceUnit,
}

/// A trade report's price: present, or missing with what the row says about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TradePrice {
    /// The reported price.
    Reported(Price),
    /// No price.
    Missing(MissingPrice),
}

impl TradePrice {
    /// The unit the row gives, with or without a price.
    #[must_use]
    pub const fn unit(&self) -> &PriceUnit {
        match self {
            Self::Reported(price) => &price.unit,
            Self::Missing(missing) => &missing.unit,
        }
    }

    /// The notation the row gives, with or without a price.
    #[must_use]
    pub const fn notation(&self) -> Option<Notation> {
        match self {
            Self::Reported(price) => price.notation,
            Self::Missing(missing) => missing.notation,
        }
    }
}
