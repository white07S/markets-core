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
        // Both operands at the common scale, exactly: below 10^56, so the wide form holds them.
        let a = Wide::aligned(self, scale);
        let b = Wide::aligned(other, scale);
        let sum = if a.negative == b.negative {
            Wide {
                negative: a.negative,
                magnitude: a.magnitude.add(b.magnitude),
            }
        } else if a.magnitude >= b.magnitude {
            Wide {
                negative: a.negative,
                magnitude: a.magnitude.sub(b.magnitude),
            }
        } else {
            Wide {
                negative: b.negative,
                magnitude: b.magnitude.sub(a.magnitude),
            }
        };
        sum.fit(scale)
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
        let product = Wide {
            negative: self.is_negative() != other.is_negative(),
            magnitude: U256::product(self.mantissa.unsigned_abs(), other.mantissa.unsigned_abs()),
        };
        // Both scales are at most 28, so the sum (at most 56) fits a u8.
        product.fit(self.scale.saturating_add(other.scale))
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

/// An exact running sum of decimals, held at the largest scale with room for every value a
/// [`Decimal`] can be, so that no partial sum has to fit: only [`DecimalSum::total`] does. Terms
/// can be added and taken out in any order with the same result, where adding them one by one
/// with [`Decimal::checked_add`] can fail on a partial sum that needs more than 28 digits even
/// when the total does not.
///
/// The total's scale is the largest scale of the terms, as for a chain of `checked_add`.
///
/// ```
/// use market_core::{Decimal, DecimalSum};
///
/// let big: Decimal = "1000000000000000000000000000".parse()?;
/// let mut sum = DecimalSum::default();
/// for term in ["0.1", "0.9"] {
///     sum.add(term.parse()?)?;
/// }
/// sum.add(big)?;
/// // Taking 0.1 out first would need 29 digits on the way; the total needs 28.
/// for term in ["0.1", "0.9"] {
///     sum.sub(term.parse()?)?;
/// }
/// assert_eq!(sum.total()?, big);
/// # Ok::<(), market_core::DecimalError>(())
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct DecimalSum {
    negative: bool,
    /// The magnitude at scale [`MAX_SCALE`].
    magnitude: U256,
    scale: u8,
}

impl DecimalSum {
    /// Adds `value`.
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] if the running sum would leave 256 bits, which takes more
    /// than 2^64 terms.
    pub fn add(&mut self, value: Decimal) -> Result<(), DecimalError> {
        self.scale = self.scale.max(value.scale);
        let term = Wide::aligned(value, MAX_SCALE);
        if self.negative == term.negative || self.magnitude == U256::default() {
            if self.magnitude == U256::default() {
                self.negative = term.negative;
            }
            self.magnitude = self
                .magnitude
                .checked_add(term.magnitude)
                .ok_or(DecimalError::TooManyDigits)?;
        } else if self.magnitude >= term.magnitude {
            self.magnitude = self.magnitude.sub(term.magnitude);
        } else {
            self.negative = term.negative;
            self.magnitude = term.magnitude.sub(self.magnitude);
        }
        Ok(())
    }

    /// Takes `value` out.
    ///
    /// # Errors
    /// As for [`DecimalSum::add`].
    pub fn sub(&mut self, value: Decimal) -> Result<(), DecimalError> {
        self.add(value.negated())
    }

    /// The sum as a decimal at the largest scale of its terms (fewer digits after the point
    /// only where trailing zeros must go for it to fit).
    ///
    /// # Errors
    /// [`DecimalError::TooManyDigits`] when the sum needs more than 28 significant digits.
    pub fn total(&self) -> Result<Decimal, DecimalError> {
        let mut magnitude = self.magnitude;
        // Every term has at most `scale` digits after the point, so these divisions are exact.
        for _ in self.scale..MAX_SCALE {
            let (quotient, remainder) = magnitude.div_rem_10();
            if remainder != 0 {
                return Err(DecimalError::TooManyFractionDigits);
            }
            magnitude = quotient;
        }
        Wide {
            negative: self.negative && magnitude != U256::default(),
            magnitude,
        }
        .fit(self.scale)
    }
}

/// An exact intermediate result: a sign and a 256-bit magnitude. Every sum of two aligned
/// operands (below 2 × 10^56) and every product of two mantissas (below 10^56) fits, so no
/// intermediate overflows before trailing zeros can be dropped.
#[derive(Debug, Clone, Copy)]
struct Wide {
    negative: bool,
    magnitude: U256,
}

impl Wide {
    /// `value` re-expressed at the scale `to`, which is at least its own.
    fn aligned(value: Decimal, to: u8) -> Self {
        let factor = to
            .checked_sub(value.scale)
            .and_then(pow10)
            .unwrap_or(1)
            .unsigned_abs();
        Self {
            negative: value.is_negative(),
            magnitude: U256::product(value.mantissa.unsigned_abs(), factor),
        }
    }

    /// The decimal with this mantissa at `scale`, dropping trailing zeros only while the mantissa
    /// or the scale is over its limit.
    fn fit(self, mut scale: u8) -> Result<Decimal, DecimalError> {
        let limit = U256::from(MAX_MANTISSA.unsigned_abs());
        let mut magnitude = self.magnitude;
        while (magnitude > limit || scale > MAX_SCALE) && scale > 0 {
            let (quotient, remainder) = magnitude.div_rem_10();
            if remainder != 0 {
                break;
            }
            magnitude = quotient;
            scale = scale.saturating_sub(1);
        }
        if scale > MAX_SCALE {
            return Err(DecimalError::TooManyFractionDigits);
        }
        if magnitude > limit {
            return Err(DecimalError::TooManyDigits);
        }
        let unsigned = i128::try_from(magnitude.low).map_err(|_| DecimalError::TooManyDigits)?;
        let mantissa = if self.negative {
            unsigned.checked_neg().ok_or(DecimalError::TooManyDigits)?
        } else {
            unsigned
        };
        Decimal::from_parts(mantissa, scale)
    }
}

/// An unsigned 256-bit integer, as two 128-bit halves. Ordering compares `high` first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
struct U256 {
    high: u128,
    low: u128,
}

impl From<u128> for U256 {
    fn from(low: u128) -> Self {
        Self { high: 0, low }
    }
}

const LOW_64: u128 = u64::MAX as u128;

/// The upper and lower 64 bits of `value`.
const fn halves(value: u128) -> (u128, u128) {
    (value.wrapping_shr(64), value & LOW_64)
}

impl U256 {
    /// `a × b`, exactly.
    fn product(a: u128, b: u128) -> Self {
        let ((a1, a0), (b1, b0)) = (halves(a), halves(b));
        // Each partial product of two 64-bit halves fits a u128.
        let (low_low, cross_a, cross_b, high_high) = (
            a0.wrapping_mul(b0),
            a0.wrapping_mul(b1),
            a1.wrapping_mul(b0),
            a1.wrapping_mul(b1),
        );
        let (cross, cross_carry) = cross_a.overflowing_add(cross_b);
        let (cross_high, cross_low) = halves(cross);
        let (low, low_carry) = low_low.overflowing_add(cross_low.wrapping_shl(64));
        let high = high_high
            .wrapping_add(cross_high)
            .wrapping_add(u128::from(low_carry))
            .wrapping_add(if cross_carry { 1_u128.wrapping_shl(64) } else { 0 });
        Self { high, low }
    }

    /// `self + other`; the callers' values are far below 2^256.
    fn add(self, other: Self) -> Self {
        let (low, carry) = self.low.overflowing_add(other.low);
        Self {
            high: self.high.wrapping_add(other.high).wrapping_add(u128::from(carry)),
            low,
        }
    }

    /// `self + other`, or `None` beyond 2^256.
    fn checked_add(self, other: Self) -> Option<Self> {
        let (low, carry) = self.low.overflowing_add(other.low);
        let high = self
            .high
            .checked_add(other.high)?
            .checked_add(u128::from(carry))?;
        Some(Self { high, low })
    }

    /// `self - other` for `self >= other`.
    fn sub(self, other: Self) -> Self {
        let (low, borrow) = self.low.overflowing_sub(other.low);
        Self {
            high: self
                .high
                .wrapping_sub(other.high)
                .wrapping_sub(u128::from(borrow)),
            low,
        }
    }

    /// The quotient and remainder of division by ten, by long division over 64-bit limbs.
    fn div_rem_10(self) -> (Self, u128) {
        let (h1, h0) = halves(self.high);
        let (l1, l0) = halves(self.low);
        let mut remainder: u128 = 0;
        let mut quotient = [0_u128; 4];
        for (limb, out) in [h1, h0, l1, l0].into_iter().zip(quotient.iter_mut()) {
            // remainder < 10, so this is below 10 × 2^64 and fits.
            let current = remainder.wrapping_shl(64) | limb;
            *out = current.checked_div(10).unwrap_or(0);
            remainder = current.checked_rem(10).unwrap_or(0);
        }
        let [q3, q2, q1, q0] = quotient;
        (
            Self {
                high: q3.wrapping_shl(64) | q2,
                low: q1.wrapping_shl(64) | q0,
            },
            remainder,
        )
    }
}
