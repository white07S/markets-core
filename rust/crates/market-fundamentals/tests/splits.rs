//! Share splits read from what filings restate, on made-up companies.
#![expect(clippy::float_arithmetic, reason = "the made-up counts and ratios are exact")]

use jiff::civil::{Date, date};
use market_fundamentals::splits::{Average, Stated, Statements, factors};

/// A company's filings: each period's basic shares and earnings per share, by filing.
#[derive(Default)]
struct Company(Statements);

impl Company {
    /// Filing `rank` states quarter `quarter` (or with 0 the whole) of `year`.
    fn states(
        &mut self,
        rank: usize,
        year: i16,
        quarter: u8,
        shares: f64,
        earnings: Option<f64>,
    ) -> &mut Self {
        let (start, end) = period(year, quarter);
        let stated = Stated {
            shares: Some(shares),
            earnings,
        };
        let filings = self.0.entry((Average::Basic, start, end)).or_default();
        filings.insert(rank, stated);
        self
    }

    fn factors(&self, ratios: &[(usize, f64)]) -> Vec<f64> {
        factors(&self.0, ratios).into_values().collect()
    }
}

fn period(year: i16, quarter: u8) -> (Date, Date) {
    match quarter {
        1 => (date(year, 1, 1), date(year, 3, 31)),
        2 => (date(year, 4, 1), date(year, 6, 30)),
        3 => (date(year, 7, 1), date(year, 9, 30)),
        _ => (date(year, 1, 1), date(year, 12, 31)),
    }
}

/// Two years of three quarterly reports and an annual one, each repeating its period of the year
/// before, on 100 shares earning 2.00 a period; `basis` is how many shares one of then is, by filing.
fn two_years(basis: [f64; 8]) -> Company {
    let mut company = Company::default();
    let filings = [(2019, 2020), (2020, 2021)]
        .into_iter()
        .flat_map(|years| [1, 2, 3, 0].map(|quarter| (years, quarter)));
    for (rank, (((before, year), quarter), times)) in filings.zip(basis).enumerate() {
        for year in [before, year] {
            company.states(rank, year, quarter, 100.0 * times, Some(2.0 / times));
        }
    }
    company
}

#[test]
fn every_filing_before_a_split_is_put_on_the_basis_after_it() {
    let company = two_years([1.0, 1.0, 1.0, 1.0, 1.0, 4.0, 4.0, 4.0]);
    assert_eq!(company.factors(&[]), [4.0, 4.0, 4.0, 4.0, 4.0, 1.0, 1.0, 1.0]);
    let company = two_years([1.0, 1.0, 1.0, 0.05, 0.05, 0.05, 0.05, 0.05]);
    assert_eq!(company.factors(&[]), [0.05, 0.05, 0.05, 1.0, 1.0, 1.0, 1.0, 1.0]);
}

/// The second quarter's first report is after the split and nothing earlier compares to it: its
/// lane alone never changes, the first quarter's does a year later.
#[test]
fn lanes_that_no_filing_links_are_joined_with_the_fewest_changes() {
    let company = two_years([1.0, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0]);
    assert_eq!(company.factors(&[]), [2.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]);
}

#[test]
fn a_count_corrected_while_earnings_stand_is_no_split() {
    let mut company = Company::default();
    company
        .states(0, 2020, 1, 5_120.0, Some(1.10))
        .states(1, 2020, 1, 5_120_000.0, Some(1.10));
    assert_eq!(company.factors(&[]), [1.0, 1.0]);
    // A third more shares issued in a merger, and a loss restated for another reason.
    let mut company = Company::default();
    company
        .states(0, 2020, 1, 300.0, Some(-1.10))
        .states(1, 2020, 1, 400.0, Some(-1.65));
    assert_eq!(company.factors(&[]), [1.0, 1.0]);
}

#[test]
fn where_earnings_say_nothing_one_odd_count_is_not_enough() {
    let loss = Some(0.0);
    let mut company = Company::default();
    company
        .states(0, 2020, 1, 3_000_000.0, loss)
        .states(1, 2020, 1, 1_000_000.0, loss);
    assert_eq!(company.factors(&[]), [1.0, 1.0]);
    // The filing states the split itself, either way round.
    assert_eq!(company.factors(&[(1, 3.0)]), [0.333_333_333_3, 1.0]);
    assert_eq!(company.factors(&[(0, 3.0)]), [1.0, 1.0]);
    // Or a second period changed alike.
    company
        .states(0, 2019, 1, 2_700_000.0, loss)
        .states(1, 2019, 1, 900_000.0, loss);
    assert_eq!(company.factors(&[]), [0.333_333_333_3, 1.0]);
}

#[test]
fn a_ratio_is_read_within_the_rounding_of_the_counts() {
    // 10 for 1, in millions; a stock dividend of 5 %, in units.
    let mut company = Company::default();
    company
        .states(0, 2020, 1, 122e6, Some(7.10))
        .states(1, 2020, 1, 1_215e6, Some(0.71));
    assert_eq!(company.factors(&[]), [10.0, 1.0]);
    let mut company = Company::default();
    company
        .states(0, 2020, 1, 7_234_511.0, Some(2.10))
        .states(1, 2020, 1, 7_596_237.0, Some(2.00));
    assert_eq!(company.factors(&[]), [1.05, 1.0]);
}

/// A year's average restated by a twentieth, and earnings with it, for another reason than a stock
/// dividend: every annual report before or since would be on another basis than the quarters around it.
#[test]
fn a_restated_year_among_unchanged_quarters_is_no_split() {
    let mut company = Company::default();
    let filings = [2020, 2021, 2022, 2023, 2024, 2025]
        .into_iter()
        .flat_map(|year: i16| [1, 2, 3, 0].map(|quarter| (year, quarter)));
    for (rank, (year, quarter)) in filings.enumerate() {
        let before = if (year, quarter) == (2023, 0) {
            (105.0, 2.0)
        } else {
            (100.0, 2.10)
        };
        company.states(rank, year, quarter, 100.0, Some(2.10)).states(
            rank,
            year.saturating_sub(1),
            quarter,
            before.0,
            Some(before.1),
        );
    }
    assert!(company.factors(&[]).into_iter().all(|factor| factor == 1.0));
}

/// An amended report repeats its figures as they were, after the split was already shown.
#[test]
fn a_filing_on_the_old_basis_after_the_split_is_on_the_old_basis() {
    let mut company = two_years([1.0, 1.0, 1.0, 1.0, 2.0, 2.0, 2.0, 2.0]);
    company
        .states(8, 2020, 0, 100.0, Some(2.0))
        .states(9, 2021, 0, 200.0, Some(1.0));
    let factors = company.factors(&[]);
    assert_eq!(factors[..5], [2.0, 2.0, 2.0, 2.0, 1.0]);
    assert_eq!(factors[7..], [1.0, 2.0, 1.0]);
}
