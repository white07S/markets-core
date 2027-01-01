//! The period rules, on made-up companies.
#![expect(clippy::unwrap_used, reason = "the helpers of these tests may panic")]

use std::collections::BTreeMap;

use jiff::ToSpan;
use jiff::civil::{Date, date};
use market_core::Decimal;
use market_fundamentals::normalize::{
    Basis, Figure, Observation, balances, durations, stated_years, totals_only, years,
};

fn amount(value: i128) -> Decimal {
    Decimal::from_parts(value, 0).unwrap()
}
/// A value stated forty days after its period; a year, in an annual report.
fn obs(tier: u8, priority: u8, start: Date, end: Date, filing: usize, value: i128) -> Observation {
    Observation {
        tier,
        priority,
        start: Some(start),
        end,
        filing,
        filed: end.checked_add(40.days()).unwrap(),
        annual: start.until(end).unwrap().get_days() > 340,
        value: amount(value),
    }
}
/// The same, stated as a comparative a year later.
fn again(tier: u8, priority: u8, start: Date, end: Date, filing: usize, value: i128) -> Observation {
    let new = obs(tier, priority, start, end, filing, value);
    Observation {
        filed: new.filed.checked_add(1.year()).unwrap(),
        ..new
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
    // The first quarter was filed as 11 under a synonym, and restated as 14 a year later.
    let all = [
        obs(1, 1, JAN, MAR, 0, 11),
        again(1, 0, JAN, MAR, 5, 14),
        obs(1, 0, JAN, JUN, 1, 23),
    ];
    let got = durations(&all, &years, Basis::First, true);
    assert_eq!(find(&got, 2024, 2), Some((12, Some(0))));
    // Stated only a year later: of another round than the half year, so no quarter.
    let late = [again(1, 0, JAN, MAR, 5, 14), obs(1, 0, JAN, JUN, 1, 23)];
    assert_eq!(find(&durations(&late, &years, Basis::First, true), 2024, 2), None);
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

#[test]
fn a_single_fact_about_another_year_makes_no_fiscal_year() {
    let next = (date(2025, 1, 1), date(2025, 12, 31));
    let before = (date(2023, 1, 1), date(2023, 12, 31));
    // The year reported on, the one it is compared with, and next year's tax rate.
    let report = [((JAN, DEC), 300), (before, 250), (next, 1)].into();
    assert_eq!(stated_years(&[report]), [(JAN, DEC), before]);
    // The same year with another first or last day in a few facts is one year: the commonest.
    let odd = [((JAN, DEC), 300), ((JAN, date(2024, 12, 28)), 90)].into();
    assert_eq!(stated_years(&[odd]), [(JAN, DEC)]);
    // Two years of one label, after a merger say: the one most facts use.
    let shell = (date(2024, 2, 1), date(2025, 1, 10));
    let merged = [[((JAN, DEC), 300)].into(), [(shell, 40)].into()];
    assert_eq!(stated_years(&merged), [(JAN, DEC)]);
}

#[test]
fn a_restated_amount_is_subtracted_only_from_one_restated_with_it() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let fourth = |nine: [i128; 2], year: [i128; 2], basis| {
        let all = [
            obs(1, 0, JAN, SEP, 2, nine[0]),
            obs(1, 0, JAN, DEC, 3, year[0]),
            again(1, 0, JAN, SEP, 6, nine[1]),
            again(1, 0, JAN, DEC, 7, year[1]),
        ];
        find(&durations(&all, &years, basis, true), 2024, 4)
    };
    // A business sold after the next year's third quarter: only the year is restated.
    assert_eq!(fourth([75, 75], [100, 50], Basis::Latest), Some((25, Some(2))));
    // Sold in the fourth quarter: the year never had it, and the months follow a year later.
    assert_eq!(fourth([54, 41], [57, 57], Basis::Latest), Some((16, Some(6))));
    // As first filed it is what the filings of the time gave.
    assert_eq!(fourth([54, 41], [57, 57], Basis::First), Some((3, Some(2))));
    // Restated alike, by about a hundredth each: both rounds match.
    let (nine, year) = ([47_942, 48_476], [63_598, 64_225]);
    assert_eq!(fourth(nine, year, Basis::First), Some((15_656, Some(2))));
    assert_eq!(fourth(nine, year, Basis::Latest), Some((15_749, Some(6))));
    // Both restated: each basis has its own round.
    assert_eq!(fourth([75, 39], [100, 50], Basis::Latest), Some((11, Some(6))));
    assert_eq!(fourth([75, 39], [100, 50], Basis::First), Some((25, Some(2))));
}

#[test]
fn as_first_filed_a_quarter_is_the_one_known_first() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let fourth = date(2024, 10, 1);
    let all = [
        obs(1, 0, JAN, SEP, 2, 59),
        obs(1, 0, JAN, DEC, 3, 100),
        again(1, 0, fourth, DEC, 7, 31),
    ];
    let got = durations(&all, &years, Basis::First, true);
    assert_eq!(find(&got, 2024, 4), Some((41, Some(2))));
    let got = durations(&all, &years, Basis::Latest, true);
    assert_eq!(find(&got, 2024, 4), Some((31, None)));
}

#[test]
fn a_note_in_a_quarterly_report_does_not_replace_the_year() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let note = Observation {
        annual: false,
        ..again(1, 0, JAN, DEC, 6, 17)
    };
    let all = [obs(1, 0, JAN, DEC, 3, 138), note];
    let got = durations(&all, &years, Basis::Latest, true);
    assert_eq!(find(&got, 2024, 0), Some((138, None)));
}

#[test]
fn a_last_quarter_as_large_as_the_year_is_the_year() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let all = [
        obs(1, 0, JAN, SEP, 2, 30),
        obs(1, 0, JAN, DEC, 3, 42),
        obs(1, 0, date(2024, 10, 1), DEC, 3, 42),
    ];
    let got = durations(&all, &years, Basis::Latest, true);
    assert_eq!(find(&got, 2024, 4), Some((12, Some(2))));
}

#[test]
fn a_later_tier_gives_the_quarter_where_it_states_the_same_year() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let with_year = |year| {
        let all = [
            obs(2, 0, JAN, SEP, 2, 312),
            obs(1, 0, JAN, DEC, 3, 405),
            obs(2, 0, JAN, DEC, 3, year),
        ];
        find(&durations(&all, &years, Basis::Latest, true), 2024, 4)
    };
    assert_eq!(with_year(405), Some((93, Some(2))));
    assert_eq!(with_year(380), None);
}

#[test]
fn years_between_and_after_annual_reports_are_filled_in() {
    let day = |year| (date(year, 1, 1), date(year, 12, 31));
    let years = years(&[day(2019), day(2022)], None, day(2019).0, date(2024, 9, 30));
    let labels: Vec<_> = years.iter().map(|y| y.label).collect();
    assert_eq!(labels, [2019, 2020, 2021, 2022, 2023, 2024]);
    assert_eq!(years.get(2).map(|y| (y.start, y.end)), Some(day(2021)));
}

#[test]
fn as_first_filed_is_the_first_filing_whatever_the_tag() {
    let years = years(&[(JAN, DEC)], None, JAN, DEC);
    let all = [obs(2, 0, JAN, DEC, 3, 84), obs(1, 0, JAN, DEC, 7, 29)];
    assert_eq!(
        find(&durations(&all, &years, Basis::First, true), 2024, 0),
        Some((84, None))
    );
    assert_eq!(
        find(&durations(&all, &years, Basis::Latest, true), 2024, 0),
        Some((29, None))
    );
}

#[test]
fn a_part_of_the_revenue_is_not_taken_for_the_total() {
    let none = BTreeMap::new();
    // A bank's fees beside its interest income: no total is stated. Another company's sales
    // beside a little interest are its revenue.
    let sales = vec![obs(2, 0, JAN, DEC, 3, 600)];
    let interest = |value| BTreeMap::from([((JAN, DEC), amount(value))]);
    assert!(totals_only(sales.clone(), &interest(9_000)).is_empty());
    assert_eq!(totals_only(sales.clone(), &interest(5)), sales);
    assert_eq!(totals_only(sales.clone(), &none), sales);
    // The tag of the total mostly on a part: the company's total is the other.
    let pair = |filing, start, end, first, second| {
        [
            obs(1, 0, start, end, filing, first),
            obs(2, 0, start, end, filing, second),
        ]
    };
    let part = [
        pair(0, JAN, MAR, 5, 50),
        pair(1, JAN, JUN, 10, 99),
        pair(3, JAN, DEC, 20, 198),
    ];
    let kept = totals_only(part.concat(), &none);
    assert!(kept.len() == 3 && kept.iter().all(|o| o.tier == 2));
    // In later years the same tag is on the total.
    let next = obs(1, 0, date(2025, 1, 1), date(2025, 12, 31), 7, 210);
    let kept = totals_only([part.concat(), vec![next]].concat(), &none);
    assert!(kept.len() == 4 && kept.contains(&next));
    // Once below, as after a loss on hedges: the tag is the total all the same.
    let hedged = [
        pair(0, JAN, MAR, 50, 50),
        pair(1, JAN, JUN, 40, 99),
        pair(3, JAN, DEC, 200, 198),
    ];
    assert_eq!(totals_only(hedged.concat(), &none), hedged.concat());
}
