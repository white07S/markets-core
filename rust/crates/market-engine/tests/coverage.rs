//! Cases from the prototype's coverage API, in UTC minutes since midnight.

use market_core::UtcNanos;
use market_engine::coverage::{Coverage, Gap, coverage_of};

fn at(minute: i64) -> UtcNanos {
    UtcNanos::from_nanos(minute.saturating_mul(60_000_000_000))
}

#[test]
fn no_schedule_outside_the_observed_session() {
    assert_eq!(coverage_of([]), Coverage::default());
    let single = coverage_of([(at(720), false)]);
    assert_eq!(
        single,
        Coverage {
            first: Some(720),
            last: Some(720),
            expected: 1,
            empty: 1,
            ..Coverage::default()
        }
    );
    let full = coverage_of([(at(480), true), (at(481), false), (at(482), true)]);
    assert_eq!((full.expected, full.seen, full.empty, full.missing), (3, 2, 1, 0));
    assert!(full.gaps.is_empty());
}

#[test]
fn missing_runs_are_inclusive_and_files_are_order_independent() {
    let files = [
        (at(484), false),
        (at(485), true),
        (at(478), true),
        (at(480), true),
    ];
    let day = coverage_of(files);
    assert_eq!((day.first, day.last), (Some(478), Some(485)));
    assert_eq!((day.expected, day.seen, day.empty, day.missing), (8, 3, 1, 4));
    assert_eq!(day.gaps, [Gap { from: 479, to: 479 }, Gap { from: 481, to: 483 }]);
    assert_eq!(coverage_of(files.into_iter().rev().chain(files)), day);

    let filled = coverage_of(files.into_iter().chain([(at(479), false), (at(484), true)]));
    assert_eq!((filled.seen, filled.empty, filled.missing), (4, 1, 3));
    let reversed = coverage_of([(at(484), true), (at(479), false)].into_iter().chain(files));
    assert_eq!(filled, reversed);
    assert_eq!(filled.gaps, [Gap { from: 481, to: 483 }]);
}

#[test]
fn utc_day_edges_also_work_before_the_epoch() {
    let day = coverage_of([(at(-1), true), (at(-1440), true)]);
    assert_eq!((day.first, day.last), (Some(0), Some(1439)));
    assert_eq!((day.expected, day.missing), (1440, 1438));
    assert_eq!(day.gaps, [Gap { from: 1, to: 1438 }]);
}
