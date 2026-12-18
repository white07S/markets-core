//! The exact decimal: parsing, printing, arithmetic and ordering, against an `i128` model.
#![allow(
    clippy::arithmetic_side_effects,
    reason = "the reference model computes in i128 on bounded inputs"
)]
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use market_core::{Decimal, DecimalError};
use proptest::prelude::*;

const NINES_28: i128 = 9_999_999_999_999_999_999_999_999_999;

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn hash_of(value: Decimal) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[test]
fn parses_plain_decimals_and_keeps_their_scale() {
    for (text, mantissa, scale) in [
        ("0", 0, 0),
        ("-0", 0, 0),
        ("007", 7, 0),
        ("101.25", 10_125, 2),
        ("1.50", 150, 2),
        ("-0.000001", -1, 6),
        ("9999999999999999999999999999", NINES_28, 0),
        ("0.0000000000000000000000000001", 1, 28),
    ] {
        let value = d(text);
        assert_eq!((value.mantissa(), value.scale()), (mantissa, scale), "{text}");
    }
}

#[test]
fn refuses_anything_but_a_plain_decimal() {
    for text in [
        "", "-", "+1", "1.", ".5", "1e3", " 1", "1 ", "1,000", "1.2.3", "--1", "½", "١",
    ] {
        assert_eq!(Decimal::parse(text), Err(DecimalError::Malformed), "{text:?}");
    }
    assert_eq!(
        Decimal::parse("10000000000000000000000000000"),
        Err(DecimalError::TooManyDigits)
    );
    assert_eq!(
        Decimal::parse("0.00000000000000000000000000001"),
        Err(DecimalError::TooManyFractionDigits)
    );
    assert_eq!(
        Decimal::parse("0.0000000000000000000000000000x"),
        Err(DecimalError::Malformed)
    );
    assert_eq!(
        Decimal::from_parts(NINES_28 + 1, 0),
        Err(DecimalError::TooManyDigits)
    );
    assert_eq!(
        Decimal::from_parts(1, 29),
        Err(DecimalError::TooManyFractionDigits)
    );
}

#[test]
fn prints_the_plain_form() {
    for (text, printed) in [
        ("-0.00", "0.00"),
        ("007.10", "7.10"),
        ("-0.05", "-0.05"),
        ("12", "12"),
    ] {
        assert_eq!(d(text).to_string(), printed);
    }
}

#[test]
fn arithmetic_is_exact_or_refused() {
    assert_eq!(d("0.1").checked_add(d("0.2")).unwrap().to_string(), "0.3");
    assert_eq!(d("101.25").checked_mul(d("300")).unwrap().to_string(), "30375.00");
    // The exact result fits once trailing zeros are dropped.
    let wide = Decimal::from_parts(NINES_28 - 9, 0).unwrap();
    assert_eq!(wide.checked_add(d("0.0")).unwrap(), wide);
    let product = d("0.5").checked_mul(Decimal::from_parts(2, 28).unwrap()).unwrap();
    assert_eq!(product.to_string(), "0.0000000000000000000000000001");
    // No exact result fits: refused, never rounded.
    let max = Decimal::from_parts(NINES_28, 0).unwrap();
    assert_eq!(max.checked_add(d("1")), Err(DecimalError::TooManyDigits));
    assert_eq!(max.checked_add(d("0.1")), Err(DecimalError::TooManyDigits));
    assert_eq!(
        d("0.1").checked_mul(Decimal::from_parts(1, 28).unwrap()),
        Err(DecimalError::TooManyFractionDigits)
    );
    assert_eq!(max.checked_mul(max), Err(DecimalError::TooManyDigits));
}

#[test]
fn compares_by_value_across_scales_at_the_limits() {
    let max = Decimal::from_parts(NINES_28, 0).unwrap();
    let tiny = Decimal::from_parts(1, 28).unwrap();
    assert!(max > tiny);
    assert!(max.negated() < tiny.negated());
    assert!(Decimal::from_parts(NINES_28, 28).unwrap() < d("1"));
    assert!(d("-1.5") < d("-1.25"));
    assert!(d("-0.9") < d("0.1"));
    assert_eq!(d("1.50"), d("1.5"));
    assert_eq!(hash_of(d("1.50")), hash_of(d("1.5")));
    assert_eq!(d("-0.0"), Decimal::ZERO);
}

/// A decimal small enough that the model never overflows: up to 18 digits, scale up to 9. The
/// digit count is drawn first, so short and long mantissas are equally likely and products both
/// fit and overflow.
fn small() -> impl Strategy<Value = Decimal> {
    (0_u32..=18, 0_u8..=9)
        .prop_flat_map(|(digits, scale)| {
            let bound = 10_i128.pow(digits) - 1;
            (-bound..=bound, Just(scale))
        })
        .prop_map(|(mantissa, scale)| Decimal::from_parts(mantissa, scale).unwrap())
}

/// Any decimal the type can hold.
fn any_decimal() -> impl Strategy<Value = Decimal> {
    (-NINES_28..=NINES_28, 0_u8..=28)
        .prop_map(|(mantissa, scale)| Decimal::from_parts(mantissa, scale).unwrap())
}

/// The value as an integer at scale 18; exact for `small()` values.
fn at_18(value: Decimal) -> i128 {
    value.mantissa() * 10_i128.pow(u32::from(18 - value.scale()))
}

proptest! {
    #[test]
    fn printing_then_parsing_gives_back_the_mantissa_and_scale(value in any_decimal()) {
        let back = Decimal::parse(&value.to_string()).unwrap();
        prop_assert_eq!((back.mantissa(), back.scale()), (value.mantissa(), value.scale()));
    }

    #[test]
    fn addition_matches_the_model(a in small(), b in small()) {
        let sum = a.checked_add(b).unwrap();
        prop_assert_eq!(at_18(sum), at_18(a) + at_18(b));
        prop_assert_eq!(sum.scale(), a.scale().max(b.scale()));
        prop_assert_eq!(sum, b.checked_add(a).unwrap());
        prop_assert_eq!(sum.checked_sub(b).unwrap(), a);
    }

    #[test]
    fn multiplication_matches_the_model(a in small(), b in small()) {
        // The model: the exact product, with trailing zeros dropped only while it does not fit.
        let (mut mantissa, mut scale) = (a.mantissa() * b.mantissa(), a.scale() + b.scale());
        while (mantissa.abs() > NINES_28 || scale > 28) && scale > 0 && mantissa % 10 == 0 {
            (mantissa, scale) = (mantissa / 10, scale - 1);
        }
        let expected = if scale > 28 {
            Err(DecimalError::TooManyFractionDigits)
        } else if mantissa.abs() > NINES_28 {
            Err(DecimalError::TooManyDigits)
        } else {
            Ok((mantissa, scale))
        };
        let product = a.checked_mul(b);
        prop_assert_eq!(product.map(|p| (p.mantissa(), p.scale())), expected);
        prop_assert_eq!(product, b.checked_mul(a));
    }

    #[test]
    fn arithmetic_on_any_values_is_exact_or_refused(a in any_decimal(), b in any_decimal()) {
        // Whatever comes back is exact: subtracting one operand gives the other back.
        if let Ok(sum) = a.checked_add(b) {
            prop_assert_eq!(sum.checked_sub(b), Ok(a));
        }
        if let Ok(product) = a.checked_mul(b) {
            prop_assert!(product.scale() <= 28);
            if b.mantissa() == 1 && b.scale() == 0 {
                prop_assert_eq!(product, a);
            }
        }
    }

    #[test]
    fn ordering_matches_the_model(a in small(), b in small()) {
        prop_assert_eq!(a.cmp(&b), at_18(a).cmp(&at_18(b)));
        if a == b {
            prop_assert_eq!(hash_of(a), hash_of(b));
        }
    }

    #[test]
    fn ordering_is_a_total_order_on_any_values(a in any_decimal(), b in any_decimal(), c in any_decimal()) {
        prop_assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
        if a <= b && b <= c {
            prop_assert!(a <= c);
        }
        prop_assert_eq!(a.cmp(&b), a.negated().cmp(&b.negated()).reverse());
    }

    #[test]
    fn equal_values_hash_equally_whatever_their_scale(value in small(), extra in 0_u8..=9) {
        let rescaled = Decimal::from_parts(value.mantissa() * 10_i128.pow(u32::from(extra)), value.scale() + extra).unwrap();
        prop_assert_eq!(rescaled, value);
        prop_assert_eq!(hash_of(rescaled), hash_of(value));
        prop_assert_eq!(rescaled.normalized(), value.normalized());
        prop_assert_eq!(rescaled.normalized().scale(), value.normalized().scale());
    }
}

#[test]
fn the_largest_values_print_and_parse() {
    let max = Decimal::from_parts(NINES_28, 28).unwrap();
    assert_eq!(Decimal::parse(&max.to_string()).unwrap().mantissa(), NINES_28);
    assert_eq!(max.negated().to_string(), "-0.9999999999999999999999999999");
}

/// Review finding: exact results whose intermediate overflows `i128` before trailing zeros can be
/// dropped.
#[test]
fn removable_zeros_never_cause_overflow() {
    let x = Decimal::from_parts(10_i128.pow(23), 0).unwrap();
    let one = Decimal::from_parts(10_i128.pow(16), 16).unwrap();
    let zero = Decimal::from_parts(0, 16).unwrap();
    assert_eq!(x.checked_mul(one), Ok(x));
    assert_eq!(x.checked_add(zero), Ok(x));
    let max = Decimal::from_parts(NINES_28, 0).unwrap();
    assert_eq!(max.checked_add(Decimal::from_parts(0, 28).unwrap()), Ok(max));
    assert_eq!(
        max.checked_mul(Decimal::from_parts(10_i128.pow(27), 27).unwrap()),
        Ok(max)
    );
    // 2^93 × 5^40 = 2^53 × 10^40: the mantissas' product overflows i128, the value is 2^53.
    let twos = Decimal::from_parts(2_i128.pow(93), 20).unwrap();
    let fives = Decimal::from_parts(5_i128.pow(40), 20).unwrap();
    assert_eq!(
        twos.checked_mul(fives),
        Ok(Decimal::from_parts(2_i128.pow(53), 0).unwrap())
    );
}

proptest! {
    #[test]
    fn identities_hold_on_any_value(a in any_decimal(), scale in 0_u8..=27, zero_scale in 0_u8..=28) {
        let one = Decimal::from_parts(10_i128.pow(u32::from(scale)), scale).unwrap();
        let zero = Decimal::from_parts(0, zero_scale).unwrap();
        prop_assert_eq!(a.checked_mul(one), Ok(a));
        prop_assert_eq!(one.checked_mul(a), Ok(a));
        prop_assert_eq!(a.checked_add(zero), Ok(a));
        prop_assert_eq!(a.checked_sub(zero), Ok(a));
        prop_assert_eq!(a.checked_sub(a).map(Decimal::is_zero), Ok(true));
    }
}
