//! A `market_core::Decimal` in PostgreSQL's binary `numeric` format, for parameters and binary
//! COPY. The scale is kept as the display scale, so `1.2300` is stored as `1.2300`.

use std::error::Error;

use bytes::{BufMut, BytesMut};
use market_core::Decimal;
use postgres::types::{IsNull, ToSql, Type, to_sql_checked};

/// A decimal to be sent as `numeric`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Numeric(pub(crate) Decimal);

const NBASE: u128 = 10_000;
const NEGATIVE: u16 = 0x4000;

/// The base-10000 digits, most significant first, without leading or trailing zero digits, and
/// the weight of the first (the power of 10000 it counts). `None` only if a decimal were outside
/// its own bounds.
fn digits(value: Decimal) -> Option<(Vec<i16>, i16)> {
    let scale = u32::from(value.scale());
    let fraction_groups = scale.div_ceil(4);
    // Align the fraction on whole base-10000 digits: at most three more decimal digits.
    let shift = fraction_groups.checked_mul(4)?.checked_sub(scale)?;
    let mut rest = value
        .mantissa()
        .unsigned_abs()
        .checked_mul(10_u128.checked_pow(shift)?)?;
    // Least significant first.
    let mut groups = Vec::new();
    while rest > 0 {
        groups.push(i16::try_from(rest.checked_rem(NBASE)?).ok()?);
        rest = rest.checked_div(NBASE)?;
    }
    let count = i32::try_from(groups.len()).ok()?;
    let weight = count
        .checked_sub(i32::try_from(fraction_groups).ok()?)?
        .checked_sub(1)?;
    let trailing_zeros = groups.iter().take_while(|&&group| group == 0).count();
    groups.drain(..trailing_zeros);
    groups.reverse();
    Some((groups, i16::try_from(weight).ok()?))
}

impl ToSql for Numeric {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        let (groups, weight) = digits(self.0).ok_or("decimal outside the numeric range")?;
        let (weight, sign) = if groups.is_empty() {
            (0, 0)
        } else if self.0.is_negative() {
            (weight, NEGATIVE)
        } else {
            (weight, 0)
        };
        out.put_i16(i16::try_from(groups.len())?);
        out.put_i16(weight);
        out.put_u16(sign);
        out.put_u16(u16::from(self.0.scale()));
        for group in groups {
            out.put_i16(group);
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }

    to_sql_checked!();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(text: &str) -> Vec<u8> {
        let mut out = BytesMut::new();
        Numeric(text.parse().unwrap())
            .to_sql(&Type::NUMERIC, &mut out)
            .unwrap();
        out.to_vec()
    }

    fn header(ndigits: i16, weight: i16, sign: u16, scale: u16, digits: &[i16]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(ndigits.to_be_bytes());
        out.extend(weight.to_be_bytes());
        out.extend(sign.to_be_bytes());
        out.extend(scale.to_be_bytes());
        for digit in digits {
            out.extend(digit.to_be_bytes());
        }
        out
    }

    #[test]
    fn known_encodings() {
        // What PostgreSQL itself sends for `SELECT '<text>'::numeric` in binary.
        assert_eq!(encoded("1.2300"), header(2, 0, 0, 4, &[1, 2300]));
        assert_eq!(encoded("0"), header(0, 0, 0, 0, &[]));
        assert_eq!(encoded("0.000"), header(0, 0, 0, 3, &[]));
        assert_eq!(encoded("-0.5"), header(1, -1, NEGATIVE, 1, &[5000]));
        assert_eq!(encoded("0.0001"), header(1, -1, 0, 4, &[1]));
        assert_eq!(encoded("0.00000001"), header(1, -2, 0, 8, &[1]));
        assert_eq!(encoded("12345"), header(2, 1, 0, 0, &[1, 2345]));
        assert_eq!(encoded("100000000"), header(1, 2, 0, 0, &[1]));
        assert_eq!(
            encoded("18446744073709551615"),
            header(5, 4, 0, 0, &[1844, 6744, 737, 955, 1615])
        );
        assert_eq!(
            encoded("-9999999999999999999999999999"),
            header(7, 6, NEGATIVE, 0, &[9999, 9999, 9999, 9999, 9999, 9999, 9999])
        );
        assert_eq!(
            encoded("0.0000000000000000000000000001"),
            header(1, -7, 0, 28, &[1])
        );
    }
}
