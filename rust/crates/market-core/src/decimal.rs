//! An exact decimal of at most 28 significant digits that never rounds.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

/// Most significant digits a [`Decimal`] holds.
pub const MAX_DIGITS: u8 = 28;

/// Most digits a [`Decimal`] holds after the decimal point.
pub const MAX_SCALE: u8 = 28;

/// The largest mantissa: 28 nines.
const MAX_MANTISSA: i128 = 9_999_999_999_999_999_999_999_999_999;

/// An exact decimal number: `mantissa × 10^-scale`, with at most 28 significant digits and at
/// most 28 digits after the point.
///
/// Every operation gives the exact result or an error; nothing is rounded. The scale given at
/// construction is kept (`1.50` stays `1.50` when printed), while comparison, equality and
/// hashing are by value (`1.50 == 1.5`).
///
/// ```
/// use market_core::Decimal;
///
/// let price: Decimal = "101.25".parse()?;
/// let size: Decimal = "300".parse()?;
/// assert_eq!(price.checked_mul(size)?.to_string(), "30375.00");
/// assert_eq!("1.50".parse::<Decimal>()?, "1.5".parse::<Decimal>()?);
/// assert!("1e3".parse::<Decimal>().is_err());
/// # Ok::<(), market_core::DecimalError>(())
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Decimal {
    mantissa: i128,
    scale: u8,
}

/// Why a [`Decimal`] could not be built or computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecimalError {
    /// The text is not a plain decimal: an optional `-`, digits, optionally `.` and digits.
    Malformed,
    /// The value needs more than 28 significant digits.
    TooManyDigits,
    /// The value needs more than 28 digits after the point.
    TooManyFractionDigits,
}

impl fmt::Display for DecimalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => f.write_str("not a plain decimal number"),
            Self::TooManyDigits => write!(f, "more than {MAX_DIGITS} significant digits"),
            Self::TooManyFractionDigits => write!(f, "more than {MAX_SCALE} digits after the point"),
        }
    }
}

impl std::error::Error for DecimalError {}

/// `10^exp`, which fits an `i128` for every scale a decimal can have.
fn pow10(exp: u8) -> Option<i128> {
    10_i128.checked_pow(u32::from(exp))
}

impl Decimal {
    /// Zero, with scale 0.
    pub const ZERO: Self = Self {
        mantissa: 0,
        scale: 0,
    };

    /// The value `mantissa × 10^-scale`.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] when `|mantissa|` has more than 28 digits,
    /// [`DecimalError::TooManyFractionDigits`] when `scale` exceeds 28.
    pub fn from_parts(mantissa: i128, scale: u8) -> Result<Self, DecimalError> {
        if scale > MAX_SCALE {
            return Err(DecimalError::TooManyFractionDigits);
        }
        if mantissa.unsigned_abs() > MAX_MANTISSA.unsigned_abs() {
            return Err(DecimalError::TooManyDigits);
        }
        Ok(Self { mantissa, scale })
    }

    /// Parses a plain decimal: an optional `-`, one or more digits, and optionally a `.` followed
    /// by one or more digits. No `+`, exponent, white space, or thousands separator. Leading zeros
    /// are accepted; trailing zeros after the point set the scale.
    ///
    /// # Errors
    /// [`DecimalError::Malformed`] for any other text; the digit limits as for
    /// [`Decimal::from_parts`].
    pub fn parse(text: &str) -> Result<Self, DecimalError> {
        let (negative, unsigned) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (whole, fraction) = match unsigned.split_once('.') {
            Some((whole, fraction)) => (whole, Some(fraction)),
            None => (unsigned, None),
        };
        if whole.is_empty() || fraction.is_some_and(str::is_empty) {
            return Err(DecimalError::Malformed);
        }
        let fraction = fraction.unwrap_or("");
        let scale = u8::try_from(fraction.len())
            .ok()
            .filter(|scale| *scale <= MAX_SCALE)
            .ok_or_else(|| {
                // A long run of anything is refused for its length only if it is all digits.
                if fraction.bytes().all(|b| b.is_ascii_digit()) {
                    DecimalError::TooManyFractionDigits
                } else {
                    DecimalError::Malformed
                }
            })?;
        let mut mantissa: i128 = 0;
        for c in whole.chars().chain(fraction.chars()) {
            let digit = c.to_digit(10).ok_or(DecimalError::Malformed)?;
            mantissa = mantissa
                .checked_mul(10)
                .and_then(|m| m.checked_add(i128::from(digit)))
                .filter(|m| *m <= MAX_MANTISSA)
                .ok_or(DecimalError::TooManyDigits)?;
        }
        if negative {
            mantissa = mantissa.checked_neg().ok_or(DecimalError::TooManyDigits)?;
        }
        Self::from_parts(mantissa, scale)
    }

    /// The integer `m` of `m × 10^-scale`.
    #[must_use]
    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    /// The number of digits after the point, as constructed.
    #[must_use]
    pub const fn scale(self) -> u8 {
        self.scale
    }

    /// Whether the value is zero, at any scale.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    /// Whether the value is below zero.
    #[must_use]
    pub const fn is_negative(self) -> bool {
        self.mantissa < 0
    }

    /// The same value with trailing zeros after the point removed (`1.500` → `1.5`, `0.00` → `0`).
    #[must_use]
    pub fn normalized(self) -> Self {
        if self.mantissa == 0 {
            return Self::ZERO;
        }
        let (mut mantissa, mut scale) = (self.mantissa, self.scale);
        while scale > 0 && mantissa.checked_rem(10) == Some(0) {
            match (mantissa.checked_div(10), scale.checked_sub(1)) {
                (Some(m), Some(s)) => (mantissa, scale) = (m, s),
                (None, _) | (_, None) => break,
            }
        }
        Self { mantissa, scale }
    }

    /// The exact sum. The result's scale is the larger of the two.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] or [`DecimalError::TooManyFractionDigits`] when the exact
    /// sum does not fit.
    pub fn checked_add(self, other: Self) -> Result<Self, DecimalError> {
        let scale = self.scale.max(other.scale);
        let sum = Self::rescaled(self.mantissa, self.scale, scale)
            .zip(Self::rescaled(other.mantissa, other.scale, scale))
            .and_then(|(a, b)| a.checked_add(b))
            .ok_or(DecimalError::TooManyDigits)?;
        Self::fit(sum, scale)
    }

    /// The exact difference `self - other`. The result's scale is the larger of the two.
    ///
    /// # Errors
    /// As for [`Decimal::checked_add`].
    pub fn checked_sub(self, other: Self) -> Result<Self, DecimalError> {
        self.checked_add(other.negated())
    }

    /// The exact product. The result's scale is the sum of the two, less any trailing zeros that
    /// must be dropped to fit.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] or [`DecimalError::TooManyFractionDigits`] when the exact
    /// product does not fit.
    pub fn checked_mul(self, other: Self) -> Result<Self, DecimalError> {
        let mantissa = self
            .mantissa
            .checked_mul(other.mantissa)
            .ok_or(DecimalError::TooManyDigits)?;
        // Both scales are at most 28, so the sum fits a u8.
        let scale = self
            .scale
            .checked_add(other.scale)
            .ok_or(DecimalError::TooManyFractionDigits)?;
        Self::fit(mantissa, scale)
    }

    /// The value with its sign reversed; always exact.
    #[must_use]
    pub const fn negated(self) -> Self {
        // |mantissa| <= 28 nines, so negation cannot overflow.
        match self.mantissa.checked_neg() {
            Some(mantissa) => Self {
                mantissa,
                scale: self.scale,
            },
            None => self,
        }
    }

    /// `mantissa` at scale `from` re-expressed at the larger scale `to`.
    fn rescaled(mantissa: i128, from: u8, to: u8) -> Option<i128> {
        to.checked_sub(from)
            .and_then(pow10)
            .and_then(|factor| mantissa.checked_mul(factor))
    }

    /// Brings an exact intermediate within the limits by dropping trailing zeros only.
    fn fit(mut mantissa: i128, mut scale: u8) -> Result<Self, DecimalError> {
        while (mantissa.unsigned_abs() > MAX_MANTISSA.unsigned_abs() || scale > MAX_SCALE)
            && scale > 0
            && mantissa.checked_rem(10) == Some(0)
        {
            match (mantissa.checked_div(10), scale.checked_sub(1)) {
                (Some(m), Some(s)) => (mantissa, scale) = (m, s),
                (None, _) | (_, None) => break,
            }
        }
        if scale > MAX_SCALE {
            return Err(DecimalError::TooManyFractionDigits);
        }
        Self::from_parts(mantissa, scale)
    }

    /// The integer part and the fraction scaled to `to`, both with the value's sign. Comparing
    /// these pairs lexicographically compares the values, and neither can overflow.
    fn split_at_scale(self, to: u8) -> (i128, i128) {
        let unit = pow10(self.scale).unwrap_or(1);
        let whole = self.mantissa.checked_div(unit).unwrap_or(0);
        let fraction = self.mantissa.checked_rem(unit).unwrap_or(0);
        (whole, Self::rescaled(fraction, self.scale, to).unwrap_or(0))
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Decimal {}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        let scale = self.scale.max(other.scale);
        self.split_at_scale(scale).cmp(&other.split_at_scale(scale))
    }
}

impl Hash for Decimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let normal = self.normalized();
        normal.mantissa.hash(state);
        normal.scale.hash(state);
    }
}

impl FromStr for Decimal {
    type Err = DecimalError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for Decimal {
    /// The plain form [`Decimal::parse`] reads back to the same mantissa and scale; zero prints
    /// without a sign.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digits = self.mantissa.unsigned_abs().to_string();
        let scale = usize::from(self.scale);
        // At least one digit before the point.
        let width = scale.saturating_add(1).max(digits.len());
        let padded = format!("{digits:0>width$}");
        let point = padded.len().saturating_sub(scale);
        let (whole, fraction) = padded.split_at_checked(point).unwrap_or((padded.as_str(), ""));
        let sign = if self.mantissa < 0 { "-" } else { "" };
        if fraction.is_empty() {
            write!(f, "{sign}{whole}")
        } else {
            write!(f, "{sign}{whole}.{fraction}")
        }
    }
}
