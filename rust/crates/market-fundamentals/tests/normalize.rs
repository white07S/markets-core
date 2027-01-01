//! The period rules, on made-up companies.
#![expect(clippy::unwrap_used, reason = "the helpers of these tests may panic")]

use jiff::civil::{Date, date};
use market_core::Decimal;
use market_fundamentals::normalize::{Basis, Figure, Observation, balances, durations, years};

fn amount(value: i128) -> Decimal {
    Decimal::from_parts(value, 0).unwrap()
}
fn obs(tier: u8, priority: u8, start: Date, end: Date, filing: usize, value: i128) -> Observation {
    Observation {
        tier,
        priority,
        start: Some(start),
        end,
        filing,
        value: amount(value),
    }
}
fn whole(value: Decimal) -> i128 {
    value.to_string().parse().unwrap()
}
fn find(figures: &[Figure], year: i16, quarter: u8) -> Option<(i128, Option<usize>)> {
    figures
        .iter()
        .find(|f| (f.year, f.quarter) == (year, quarter))
        .map(|f| (whole(f.value), f.subtracted))
}
const JAN: Date = date(2024, 1, 1);
const MAR: Date = date(2024, 3, 31);
const JUN: Date = date(2024, 6, 30);
const SEP: Date = date(2024, 9, 30);
const DEC: Date = date(2024, 12, 31);

#[test]
fn a_quarter_not_reported_alone_is_subtracted_and_says_so() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let all = [
        obs(1, 0, JAN, MAR, 0, 11),
        obs(1, 0, JAN, JUN, 1, 23),
        obs(1, 0, JAN, SEP, 2, 36),
        obs(1, 0, JAN, DEC, 3, 52),
    ];
    let got = durations(&all, &years, Basis::First, true);
    assert_eq!(find(&got, 2024, 1), Some((11, None)));
    assert_eq!(find(&got, 2024, 2), Some((12, Some(0))));
    assert_eq!(find(&got, 2024, 4), Some((16, Some(2))));
    assert_eq!(find(&got, 2024, 0), Some((52, None)));
    // Earnings per share do not add up: only what is reported.
    assert_eq!(durations(&all, &years, Basis::First, false).len(), 2);
}

#[test]
fn a_restated_value_is_the_latest_and_never_the_first() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let all = [obs(1, 0, JAN, MAR, 0, 11), obs(1, 0, JAN, MAR, 4, 13)];
    assert_eq!(
        find(&durations(&all, &years, Basis::First, true), 2024, 1),
        Some((11, None))
    );
    assert_eq!(
        find(&durations(&all, &years, Basis::Latest, true), 2024, 1),
        Some((13, None))
    );
}

#[test]
fn nothing_is_subtracted_that_was_not_known_yet() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    // The first quarter was filed as 11 under a synonym and restated as 14 in filing 5, after the
    // half year (filing 1).
    let all = [
        obs(1, 1, JAN, MAR, 0, 11),
        obs(1, 0, JAN, MAR, 5, 14),
        obs(1, 0, JAN, JUN, 1, 23),
    ];
    assert_eq!(
        find(&durations(&all, &years, Basis::First, true), 2024, 2),
        Some((12, Some(0)))
    );
    // Known only later: subtracted all the same, and the later filing is named.
    let late = [obs(1, 0, JAN, MAR, 5, 14), obs(1, 0, JAN, JUN, 1, 23)];
    assert_eq!(
        find(&durations(&late, &years, Basis::First, true), 2024, 2),
        Some((9, Some(5)))
    );
}

#[test]
fn a_later_note_on_part_of_the_revenue_does_not_replace_the_total() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let all = [obs(1, 0, JAN, MAR, 0, 100), obs(2, 0, JAN, MAR, 4, 60)];
    assert_eq!(
        find(&durations(&all, &years, Basis::Latest, true), 2024, 1),
        Some((100, None))
    );
}

#[test]
fn a_year_is_named_for_when_it_ends_and_a_trailing_year_is_none() {
    let jan_end = years(&[(date(2024, 1, 29), date(2025, 2, 2))], None, JAN, DEC);
    assert_eq!(jan_end.first().map(|y| y.label), Some(2025));
    let early_january = years(&[(date(2024, 1, 1), date(2025, 1, 4))], None, JAN, DEC);
    assert_eq!(early_january.first().map(|y| y.label), Some(2024));
    // Twelve months to June of a company whose year ends in December: no figure.
    let trailing = [obs(1, 0, date(2023, 7, 1), JUN, 0, 40)];
    assert!(
        durations(
            &trailing,
            &years(&[(JAN, DEC)], None, JAN, DEC),
            Basis::First,
            true
        )
        .is_empty()
    );
}

#[test]
fn after_a_change_of_year_end_a_quarter_counts_once() {
    let closed = [(JAN, DEC), (date(2024, 7, 1), date(2025, 6, 30))];
    let years = years(&closed, None, JAN, date(2025, 6, 30));
    let all = [obs(1, 0, date(2024, 10, 1), DEC, 0, 5), obs(1, 0, JAN, MAR, 1, 3)];
    let got = durations(&all, &years, Basis::First, true);
    assert_eq!(got.len(), 2);
    assert_eq!(find(&got, 2025, 2), Some((5, None)));
    assert_eq!(find(&got, 2024, 1), Some((3, None)));
}

#[test]
fn without_an_annual_report_the_stated_year_end_gives_the_quarters() {
    let years = years(&[], Some((12, 31)), JAN, JUN);
    let all = [obs(1, 0, JAN, MAR, 0, 7)];
    assert_eq!(
        find(&durations(&all, &years, Basis::First, true), 2024, 1),
        Some((7, None))
    );
    let balance = [Observation {
        start: None,
        ..obs(1, 0, JAN, JUN, 1, 90)
    }];
    assert_eq!(
        find(&balances(&balance, &years, &[JUN].into(), Basis::First), 2024, 2),
        Some((90, None))
    );
}

#[test]
fn quarters_of_twelve_and_sixteen_weeks_are_all_found() {
    let (start, end) = (date(2023, 9, 4), date(2024, 9, 1));
    let years = years(&[(start, end)], None, start, end);
    let (q1, q2, q3) = (date(2023, 11, 26), date(2024, 2, 18), date(2024, 5, 12));
    let all = [
        obs(1, 0, start, q1, 0, 10),
        obs(1, 0, date(2023, 11, 27), q2, 1, 11),
        obs(1, 0, date(2024, 2, 19), q3, 2, 12),
        obs(1, 0, start, q3, 2, 33),
        obs(1, 0, start, end, 3, 50),
    ];
    let got = durations(&all, &years, Basis::First, true);
    let quarters: Vec<_> = (1..=4).map(|q| find(&got, 2024, q)).collect();
    assert_eq!(
        quarters,
        [
            Some((10, None)),
            Some((11, None)),
            Some((12, None)),
            Some((17, Some(2)))
        ]
    );
}

#[test]
fn a_quarter_of_another_calendar_does_not_displace_the_years_own() {
    let (start, end) = (date(2017, 9, 1), date(2018, 8, 31));
    let years = years(&[(start, end)], None, start, end);
    let all = [
        obs(1, 0, date(2018, 3, 1), date(2018, 5, 31), 0, 8),
        obs(1, 0, date(2018, 4, 1), date(2018, 6, 30), 5, 9),
    ];
    let got = durations(&all, &years, Basis::Latest, true);
    assert_eq!(got.len(), 1);
    assert_eq!(find(&got, 2018, 3), Some((8, None)));
}

#[test]
fn a_balance_on_a_day_no_period_ends_is_no_quarters() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let on = |end, value| Observation {
        start: None,
        ..obs(1, 0, JAN, end, 0, value)
    };
    let all = [on(date(2024, 4, 8), 70), on(MAR, 60)];
    assert_eq!(
        find(&balances(&all, &years, &[MAR].into(), Basis::First), 2024, 1),
        Some((60, None))
    );
    assert!(balances(&all, &years, &[DEC].into(), Basis::First).is_empty());
}

#[test]
fn a_value_repeated_later_dates_from_the_filing_that_first_stated_it() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let filing = |all: &[Observation]| {
        durations(all, &years, Basis::Latest, true)
            .first()
            .map(|f| (whole(f.value), f.filing))
    };
    let repeated = [
        obs(1, 0, JAN, MAR, 0, 11),
        obs(1, 0, JAN, MAR, 4, 11),
        obs(1, 0, JAN, MAR, 8, 11),
    ];
    assert_eq!(filing(&repeated), Some((11, 0)));
    let restated = [
        obs(1, 0, JAN, MAR, 0, 11),
        obs(1, 0, JAN, MAR, 4, 13),
        obs(1, 0, JAN, MAR, 8, 13),
    ];
    assert_eq!(filing(&restated), Some((13, 4)));
}
