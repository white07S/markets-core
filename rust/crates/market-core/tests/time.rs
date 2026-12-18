//! Clocks: integer nanoseconds, the floor to microseconds, and the availability rule.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    reason = "tests compute expected values on small inputs"
)]

use std::time::Duration;

use market_core::{Availability, AvailableAt, DmdMinute, EstimateRule, ListingTiming, TimeError, UtcNanos};
use proptest::prelude::*;

const MINUTE: i64 = 60_000_000_000;
const DELAY: Duration = Duration::from_secs(15 * 60);

#[test]
fn floor_to_micros_rounds_towards_the_past() {
    assert_eq!(UtcNanos::from_nanos(1_999).floor_to_micros(), 1);
    assert_eq!(UtcNanos::from_nanos(-1).floor_to_micros(), -1);
    assert_eq!(UtcNanos::from_micros(-3).unwrap().nanos(), -3_000);
    assert_eq!(UtcNanos::from_micros(i64::MAX), Err(TimeError::OutOfRange));
    assert_eq!(
        UtcNanos::from_nanos(i64::MAX).checked_add(Duration::from_nanos(1)),
        Err(TimeError::OutOfRange)
    );
}

#[test]
fn a_minute_file_is_estimated_at_the_end_of_its_minute_plus_the_delay() {
    let start = UtcNanos::from_nanos(29_000_000 * MINUTE);
    let minute = DmdMinute::new(start, DELAY).unwrap();
    let estimate = minute.estimate();
    assert_eq!(estimate.at.nanos(), start.nanos() + MINUTE + 15 * MINUTE);
    assert_eq!(
        estimate.method,
        Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1)
    );
    assert!(estimate.is_estimate());
    assert!(!AvailableAt::observed(start).is_estimate());
    assert_eq!(EstimateRule::DmdMinutePlusDelayV1.name(), "dmd-minute-plus-delay");
    assert_eq!(EstimateRule::DmdMinutePlusDelayV1.version(), 1);
}

#[test]
fn listings_outside_the_window_are_flagged() {
    let start = 29_000_000 * MINUTE;
    let minute = DmdMinute::new(UtcNanos::from_nanos(start), DELAY).unwrap();
    let at = |offset: i64| minute.classify(UtcNanos::from_nanos(start + offset));
    assert_eq!(at(15 * MINUTE - 1), ListingTiming::BeforeDelay);
    assert_eq!(at(15 * MINUTE), ListingTiming::Expected);
    assert_eq!(at(15 * MINUTE + 3_000_000_000), ListingTiming::Expected);
    assert_eq!(at(16 * MINUTE), ListingTiming::Expected);
    assert_eq!(at(16 * MINUTE + 1), ListingTiming::AfterEstimate);
}

#[test]
fn a_minute_starts_on_a_whole_minute() {
    let off = UtcNanos::from_nanos(MINUTE + 1);
    assert_eq!(DmdMinute::new(off, DELAY), Err(TimeError::NotMinuteStart(off)));
    assert!(DmdMinute::new(UtcNanos::from_nanos(-MINUTE), DELAY).is_ok());
    assert_eq!(
        DmdMinute::new(UtcNanos::from_nanos(i64::MAX / MINUTE * MINUTE), DELAY),
        Err(TimeError::OutOfRange)
    );
}

proptest! {
    #[test]
    fn floor_is_the_largest_microsecond_not_after(nanos in any::<i64>()) {
        let micros = i128::from(UtcNanos::from_nanos(nanos).floor_to_micros());
        let nanos = i128::from(nanos);
        prop_assert!(micros * 1_000 <= nanos && nanos < micros * 1_000 + 1_000);
    }

    #[test]
    fn clock_order_is_the_order_of_nanoseconds(a in any::<i64>(), b in any::<i64>()) {
        prop_assert_eq!(UtcNanos::from_nanos(a).cmp(&UtcNanos::from_nanos(b)), a.cmp(&b));
    }
}
