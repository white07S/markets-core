//! Codes a feed delivers, each validated in its exact allocated form: ISIN, UPI, MIC, currency,
//! MiFID flag, and the feeds' own text identifiers (book, source venue, transaction, file name).
//!
//! Nothing is trimmed, padded or case-folded: a value that is not exactly in its allocated form
//! is refused, so two spellings of one code never become two keys.

use std::fmt;

/// Why a code was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeError {
    /// Empty, or white space only.
    Blank,
    /// Not the fixed length the code has.
    Length {
        /// The code's length.
        expected: usize,
        /// The text's length, in characters.
        actual: usize,
    },
    /// Longer than the most a free-text identifier may be.
    TooLong {
        /// The limit, in bytes.
        max: usize,
        /// The text's length, in bytes.
        actual: usize,
    },
    /// A character the code does not allow at that position (counted from 0, in characters).
    Character {
        /// Position of the first offending character.
        position: usize,
        /// The character found there.
        found: char,
    },
    /// Starts or ends with a space.
    EdgeSpace,
    /// The check digit does not match.
    CheckDigit,
}

impl fmt::Display for CodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blank => f.write_str("blank"),
            Self::Length { expected, actual } => {
                write!(f, "{actual} characters where {expected} are required")
            }
            Self::TooLong { max, actual } => write!(f, "{actual} bytes, more than {max}"),
            Self::Character { position, found } => {
                write!(f, "character {found:?} not allowed at position {position}")
            }
            Self::EdgeSpace => f.write_str("starts or ends with a space"),
            Self::CheckDigit => f.write_str("check digit does not match"),
        }
    }
}

impl std::error::Error for CodeError {}

/// Checks a fixed-length code: blank, then length, then each character against `allowed`.
fn check_fixed(text: &str, len: usize, allowed: impl Fn(usize, char) -> bool) -> Result<(), CodeError> {
    if text.trim().is_empty() {
        return Err(CodeError::Blank);
    }
    let actual = text.chars().count();
    if actual != len {
        return Err(CodeError::Length {
            expected: len,
            actual,
        });
    }
    match text
        .chars()
        .enumerate()
        .find(|&(position, c)| !allowed(position, c))
    {
        Some((position, found)) => Err(CodeError::Character { position, found }),
        None => Ok(()),
    }
}

fn upper_or_digit(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

/// Most bytes a free-text identifier ([`TransactionId`], [`VenueBookId`], [`SourceVenue`],
/// [`FileName`]) may have.
pub const MAX_TEXT_ID_LEN: usize = 128;

/// Checks a free-text identifier: printable ASCII, not blank, no space at either end.
fn check_text_id(text: &str) -> Result<(), CodeError> {
    if text.trim().is_empty() {
        return Err(CodeError::Blank);
    }
    if text.len() > MAX_TEXT_ID_LEN {
        return Err(CodeError::TooLong {
            max: MAX_TEXT_ID_LEN,
            actual: text.len(),
        });
    }
    if let Some((position, found)) = text
        .chars()
        .enumerate()
        .find(|(_, c)| !(c.is_ascii_graphic() || *c == ' '))
    {
        return Err(CodeError::Character { position, found });
    }
    if text.starts_with(' ') || text.ends_with(' ') {
        return Err(CodeError::EdgeSpace);
    }
    Ok(())
}

macro_rules! code_type {
    ($(#[$doc:meta])* $name:ident, $check:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Validates `text` as delivered.
            ///
            /// # Errors
            /// A [`CodeError`] naming the first rule the text breaks.
            pub fn parse(text: &str) -> Result<Self, CodeError> {
                let check: fn(&str) -> Result<(), CodeError> = $check;
                check(text)?;
                Ok(Self(text.to_owned()))
            }

            /// The code as delivered.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

code_type!(
    /// An ISIN (ISO 6166): two letters, nine letters or digits, and a check digit, which is
    /// verified.
    Isin,
    |text| {
        check_fixed(text, 12, |position, c| match position {
            0 | 1 => c.is_ascii_uppercase(),
            11 => c.is_ascii_digit(),
            _ => upper_or_digit(c),
        })?;
        if isin_check_digit_ok(text) { Ok(()) } else { Err(CodeError::CheckDigit) }
    }
);

code_type!(
    /// A Unique Product Identifier (ISO 4914) for an OTC derivative: twelve upper-case letters or
    /// digits. Its check character is not verified here.
    Upi,
    |text| check_fixed(text, 12, |_, c| upper_or_digit(c))
);

code_type!(
    /// A market identifier code (ISO 10383): four upper-case letters or digits. Whether it is a
    /// registered MIC is a reference-data question, not checked here.
    Mic,
    |text| check_fixed(text, 4, |_, c| upper_or_digit(c))
);

code_type!(
    /// A three-letter currency code as the feed reports it, minor units included (`GBX`). No
    /// conversion between major and minor units is implied.
    Currency,
    |text| check_fixed(text, 3, |_, c| c.is_ascii_uppercase())
);

code_type!(
    /// A MiFID II post-trade flag as reported: four upper-case letters or digits (`CANC`, `LRGS`).
    FlagCode,
    |text| check_fixed(text, 4, |_, c| upper_or_digit(c))
);

code_type!(
    /// A provider's transaction identification code, unique within the scope the feed's rules
    /// give it. Printable ASCII, not blank, no space at either end, at most 128 bytes.
    TransactionId,
    check_text_id
);

code_type!(
    /// A venue's id for an order book (a trading line), unique within its [`SourceVenue`].
    /// Printable ASCII, not blank, no space at either end, at most 128 bytes.
    VenueBookId,
    check_text_id
);

code_type!(
    /// A file's logical name in its feed, as the source names it. Printable ASCII, not blank, no
    /// space at either end, at most 128 bytes.
    FileName,
    check_text_id
);

code_type!(
    /// The venue that scopes a [`VenueBookId`], as the feed names it. Printable ASCII, not blank,
    /// no space at either end, at most 128 bytes.
    SourceVenue,
    check_text_id
);

/// The ISIN check: letters become their number (A = 10 … Z = 35), then the Luhn algorithm over
/// the resulting digits, the check digit included, must give a multiple of ten.
fn isin_check_digit_ok(text: &str) -> bool {
    let mut digits: Vec<u32> = Vec::with_capacity(24);
    for c in text.chars() {
        match c.to_digit(36) {
            Some(value) if value >= 10 => {
                digits.push(value.checked_div(10).unwrap_or(0));
                digits.push(value.checked_rem(10).unwrap_or(0));
            }
            Some(value) => digits.push(value),
            None => return false,
        }
    }
    let total = digits
        .iter()
        .rev()
        .enumerate()
        .fold(0_u32, |sum, (position, &digit)| {
            let value = if position % 2 == 1 {
                let doubled = digit.saturating_mul(2);
                if doubled > 9 {
                    doubled.saturating_sub(9)
                } else {
                    doubled
                }
            } else {
                digit
            };
            sum.saturating_add(value)
        });
    total % 10 == 0
}

/// The scheme of an [`InstrumentCode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IdScheme {
    /// ISIN (ISO 6166).
    Isin,
    /// UPI (ISO 4914).
    Upi,
}

/// The identifier a row gives for its instrument, with its scheme.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InstrumentCode {
    /// An ISIN.
    Isin(Isin),
    /// A UPI.
    Upi(Upi),
}

impl InstrumentCode {
    /// Validates `text` under `scheme`.
    ///
    /// # Errors
    /// The scheme's [`CodeError`].
    pub fn parse(scheme: IdScheme, text: &str) -> Result<Self, CodeError> {
        match scheme {
            IdScheme::Isin => Isin::parse(text).map(Self::Isin),
            IdScheme::Upi => Upi::parse(text).map(Self::Upi),
        }
    }

    /// The scheme.
    #[must_use]
    pub const fn scheme(&self) -> IdScheme {
        match self {
            Self::Isin(_) => IdScheme::Isin,
            Self::Upi(_) => IdScheme::Upi,
        }
    }

    /// The identifier as delivered.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Isin(isin) => isin.as_str(),
            Self::Upi(upi) => upi.as_str(),
        }
    }
}
