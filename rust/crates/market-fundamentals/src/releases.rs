//! Earnings per share of fourth quarters, which no periodic report has to state.
//!
//! An annual report states the year, and the year's per-share figure less those of three quarters
//! is not the fourth's: each is on its own average of shares. The earnings release states it. A
//! release is a page laid out freely, so it is not read by its layout but by what is already known:
//! the year's figure and the three quarters', to the cent, and about what the fourth must be.
//!
//! - **What it must be about** ([`Known::expected`]): the year less the three quarters, and the
//!   fourth quarter's net income over its shares. Nothing far from both is taken.
//! - **Where it stands** ([`read`]), the surest way first: in a row of quarters, next to the three
//!   known ones; in a row with the year's known figure, by its place among the columns; in a table
//!   beside the one with the year, in the same column; in the year's row, the one number that fits to
//!   a cent and a half; alone in a row, if it fits to a cent.
//! - **Which rows**: those that say diluted (or basic), or stand under a heading that does. Not
//!   figures a company adjusts, nor a part of them.
//!
//! Where no release can be read and the two sums agree, the quarter is [`Derivation::Estimated`].
#![expect(
    clippy::float_arithmetic,
    reason = "sums of rounded figures only say which stated number is meant, or are an estimate"
)]

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;
use market_core::Decimal;

use crate::accounts::{Accounts, Derivation, Served};
use crate::documents::{Number, Row};
use crate::normalize::{Basis, Figure, Rank};
use crate::splits::Average;

/// A figure known from the reports, and how near a number must be to be it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stated {
    value: f64,
    within: f64,
}

impl Stated {
    /// A figure as a report states it.
    #[must_use]
    pub fn exactly(value: f64) -> Self {
        Self {
            value,
            within: 0.0005,
        }
    }

    fn is(self, number: Number) -> bool {
        (number.value - self.value).abs() < self.within
    }
}

/// What is known of a year's earnings per share before its release is read, all on the share basis
/// of the year's figure.
#[derive(Debug, Clone, PartialEq)]
pub struct Known {
    /// The whole year.
    pub year: Stated,
    /// Its first three quarters.
    pub quarters: [Option<Stated>; 3],
    /// The whole year before.
    pub before: Option<Stated>,
    /// What the fourth quarter must be about.
    pub expected: Vec<f64>,
    /// Whether basic and diluted are one figure, which a release may then call neither.
    pub alike: bool,
}

impl Known {
    /// How far a value is from what the quarter must be about.
    fn off(&self, value: f64) -> f64 {
        let distances = self.expected.iter().map(|e| (value - e).abs());
        distances.fold(f64::INFINITY, f64::min)
    }

    /// Whether a value fits what the quarter must be about, as near as restated quarters and
    /// averages of shares let that be known.
    fn fits(&self, value: f64) -> bool {
        self.off(value) <= (0.08 * value.abs()).max(0.03)
    }

    /// Whether it fits at all: enough where its place alone proves it.
    fn fits_widely(&self, value: f64) -> bool {
        self.off(value) <= (0.25 * value.abs()).max(0.1)
    }

    /// The expected value, where the two ways to it agree.
    fn agreed(&self) -> Option<f64> {
        match self.expected.as_slice() {
            [by_year, by_income] => {
                let near = (by_year - by_income).abs() <= (0.03 * by_year.abs()).max(0.0101);
                near.then_some(*by_year)
            }
            _ => None,
        }
    }
}

/// A document of a release.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// Its rows with amounts.
    pub rows: Vec<Row>,
    /// Whether it was published before the next quarter closed: a later one may be on that.
    pub own: bool,
}

/// Text in lower case, its words apart by one space, with a space at both ends.
fn words(text: &str) -> String {
    let plain: String = text
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    format!(
        " {} ",
        plain
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn any(text: &str, of: &[&str]) -> bool {
    of.iter().any(|part| text.contains(part))
}

/// Words of figures a company makes up beside its accounts.
const OWN_MEASURES: [&str; 10] = [
    "adjusted",
    "non gaap",
    "nongaap",
    " core ",
    "pro forma",
    "proforma",
    " ffo ",
    " affo ",
    "funds from",
    "guidance",
];

/// Words of a row that is not the earnings per share, or not all of them.
const OTHER_ROWS: [&str; 17] = [
    "adjust",
    "excluding",
    "before",
    "normalized",
    "distributable",
    "dividend",
    "book value",
    "cash earnings",
    "estimate",
    "comprehensive",
    " operating earnings",
    " operating income",
    "discontinued",
    "net asset",
    "price",
    "investment income",
    "outlook",
];

/// How clearly a row is of the average asked for: 0 when its label says so, 1 when the nearest
/// heading that speaks of either average does, 2 when nothing does; `None` when it is of the other.
fn about(label: &str, above: &[String], average: Average) -> Option<u8> {
    let (wanted, other) = match average {
        Average::Basic => ("basic", "dilut"),
        Average::Diluted | Average::Both => ("dilut", "basic"),
    };
    if label.contains(wanted) {
        return Some(0);
    }
    if label.contains(other) {
        return None;
    }
    match above.iter().rev().find(|row| any(row, &[wanted, other])) {
        Some(row) => row.contains(wanted).then_some(1),
        None => Some(2),
    }
}

/// Whether the text speaks of an amount per share.
fn per_share(text: &str) -> bool {
    text.contains(" eps ")
        || text.match_indices(" per ").any(|(at, _)| {
            text.get(at..)
                .is_some_and(|rest| rest.find(" share").is_some_and(|to| to <= 45))
        })
}

/// A row that may state the figure.
struct Candidate<'a> {
    document: usize,
    label: String,
    numbers: &'a [Number],
    /// Under a heading of a company's own measures.
    doubtful: bool,
}

/// The fourth quarter's figure in a release, and which document states it.
#[must_use]
pub fn read(known: &Known, average: Average, documents: &[Document]) -> Option<(usize, Number)> {
    // By how sure the way is, then how near the figure: the first is taken.
    let mut found: Vec<(u8, f64, usize, Number)> = Vec::new();
    let mut candidates: Vec<Candidate<'_>> = Vec::new();
    for (at, document) in documents.iter().enumerate() {
        for row in &document.rows {
            let label = words(&row.label);
            let above: Vec<String> = row.above.iter().map(|text| words(text)).collect();
            let Some(clear) = about(&label, &above, average) else {
                continue;
            };
            if any(&label, &OWN_MEASURES) || any(&label, &OTHER_ROWS) {
                continue;
            }
            let nameless = clear == 2;
            if nameless && !(known.alike && per_share(&format!("{}{label}", above.concat()))) {
                continue;
            }
            let doubtful = above.iter().any(|text| any(text, &OWN_MEASURES));
            let doubt = clear.saturating_add(u8::from(doubtful));
            let numbers = row.numbers.as_slice();
            let mut add = |sure: u8, number: Number| {
                found.push((sure, known.off(number.value), at, number));
            };
            for number in between_quarters(known, numbers) {
                add(u8::from(doubtful), number);
            }
            let mut has_year = false;
            for (place, _) in numbers
                .iter()
                .enumerate()
                .filter(|(_, number)| known.year.is(**number))
            {
                has_year = true;
                if let Some(number) = by_place(known, numbers, place, doubtful) {
                    add(doubt.saturating_add(1), number);
                } else if document.own
                    && let Some(number) = by_size(known, numbers, place)
                {
                    add(doubt.saturating_add(5), number);
                }
            }
            if document.own && !has_year && !doubtful && !nameless {
                // A price or a book value is far larger than what is earned on a share.
                let most = known
                    .expected
                    .iter()
                    .fold(known.year.value.abs().max(0.5), |most, e| most.max(e.abs()));
                let small = numbers.iter().all(|n| n.value.abs() <= 20.0 * most);
                if let Some(&first) = numbers.first()
                    && small
                    && known.off(first.value) <= 0.0101
                {
                    add(clear.saturating_add(8), first);
                }
            }
            candidates.push(Candidate {
                document: at,
                label,
                numbers,
                doubtful,
            });
        }
    }
    for (at, number) in beside_the_year(known, documents, &candidates) {
        found.push((4, known.off(number.value), at, number));
    }
    found
        .into_iter()
        .min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)))
        .map(|(_, _, document, number)| (document, number))
}

/// Next to the three known quarters in a row of quarters, whichever way it runs.
fn between_quarters(known: &Known, numbers: &[Number]) -> Vec<Number> {
    let [Some(first), Some(second), Some(third)] = known.quarters else {
        return Vec::new();
    };
    if first.value == second.value && second.value == third.value {
        return Vec::new();
    }
    let are = |window: &[Number], quarters: [Stated; 3]| window.iter().zip(quarters).all(|(n, q)| q.is(*n));
    numbers
        .windows(3)
        .enumerate()
        .filter_map(|(at, window)| {
            let newest_first = at.checked_sub(1).filter(|_| are(window, [third, second, first]));
            let oldest_first = at.checked_add(3).filter(|_| are(window, [first, second, third]));
            newest_first.or(oldest_first).and_then(|at| numbers.get(at))
        })
        .filter(|number| known.fits_widely(number.value))
        .copied()
        .collect()
}

/// By the place of the year's figure in the row: of four numbers, two are quarters and two years
/// in the same order; of more, or of three, the quarter asked for is the first, or follows the
/// third quarter.
fn by_place(known: &Known, numbers: &[Number], year: usize, doubtful: bool) -> Option<Number> {
    let at = |place: usize| numbers.get(place).copied();
    let quarter = match (numbers.len(), year) {
        (4, 0) => at(2),
        (4, 1) => at(3),
        (4, 2) => at(0),
        (4, 3) => at(1),
        (3, 1..) | (5.., 2..) => {
            let (first, second) = (at(0)?, at(1)?);
            let after_third = known.quarters[2].is_some_and(|third| third.is(first))
                && year > 1
                && known.off(second.value) < known.off(first.value);
            Some(if after_third { second } else { first })
        }
        _ => None,
    }?;
    // The year before in its place, too: the columns are what they seem.
    let beside = match (numbers.len(), year) {
        (4, 0 | 2) | (5.., _) => year.checked_add(1),
        (4, _) => year.checked_sub(1),
        _ => None,
    };
    let proven = known
        .before
        .zip(beside.and_then(at))
        .is_some_and(|(before, number)| before.is(number));
    let fits = if proven && !doubtful {
        known.fits_widely(quarter.value)
    } else {
        known.fits(quarter.value)
    };
    fits.then_some(quarter)
}

/// The one number of the year's row that is what the quarter must be about.
fn by_size(known: &Known, numbers: &[Number], year: usize) -> Option<Number> {
    let mut near = numbers
        .iter()
        .enumerate()
        .filter(|&(at, number)| at != year && known.off(number.value) <= 0.0151)
        .map(|(_, number)| *number);
    let first = near.next()?;
    near.all(|number| number == first).then_some(first)
}

/// In another table of the document that has the year, in the column the year is in there.
fn beside_the_year(
    known: &Known,
    documents: &[Document],
    candidates: &[Candidate<'_>],
) -> Vec<(usize, Number)> {
    let sound = |row: &&Candidate<'_>| {
        let own = documents.get(row.document).is_some_and(|document| document.own);
        own && !row.doubtful && row.numbers.len() <= 6
    };
    let partly = |row: &Candidate<'_>| row.label.contains("continuing");
    let mut found = Vec::new();
    for year in candidates.iter().filter(sound) {
        for (at, _) in year
            .numbers
            .iter()
            .enumerate()
            .filter(|(_, number)| known.year.is(**number))
        {
            let quarters = candidates.iter().filter(sound).filter(|row| {
                row.document == year.document
                    && partly(row) == partly(year)
                    && (at == 0 || row.numbers.len() == year.numbers.len())
                    && !row.numbers.iter().any(|number| known.year.is(*number))
            });
            found.extend(
                quarters
                    .filter_map(|row| Some((row.document, *row.numbers.get(at)?)))
                    .filter(|(_, number)| known.fits(number.value)),
            );
        }
    }
    found
}

/// The metrics of an average: earnings per share, and the shares they are on.
const AVERAGES: [(Average, &str, &str); 2] = [
    (Average::Basic, "eps_basic", "shares_basic"),
    (Average::Diluted, "eps_diluted", "shares_diluted"),
];

/// The figures of a basis, by metric, fiscal year and quarter.
type Index<'a> = BTreeMap<(&'static str, i16, u8), &'a Served>;

fn index<'a>(accounts: &'a Accounts<'_>, basis: Basis) -> Index<'a> {
    accounts
        .figures
        .iter()
        .filter(|served| served.basis == basis)
        .map(|served| {
            let at = (served.metric.name, served.figure.year, served.figure.quarter);
            (at, served)
        })
        .collect()
}

fn amount(value: Decimal) -> Option<f64> {
    value.to_string().parse().ok()
}

/// What the reports leave known of a year, of one average.
fn known(figures: &Index<'_>, year: i16, (earnings, shares): (&'static str, &'static str)) -> Option<Known> {
    let whole = figures.get(&(earnings, year, 0))?;
    let basis = whole.share_factor?;
    // On the share basis of the year's figure: exact where the filings are on one, else rounded.
    let on_basis = |metric, year, quarter| {
        let served = figures.get(&(metric, year, quarter))?;
        let times = served.share_factor? / basis;
        let value = amount(served.figure.value)?;
        Some(if (times - 1.0).abs() < 1e-9 {
            Stated::exactly(value)
        } else if metric == shares {
            Stated::exactly(value * times)
        } else {
            Stated {
                value: value / times,
                within: 0.0051,
            }
        })
    };
    let quarters = [1, 2, 3].map(|quarter| on_basis(earnings, year, quarter));
    let value = amount(whole.figure.value)?;
    let mut expected = Vec::new();
    if let [Some(first), Some(second), Some(third)] = quarters {
        expected.push(value - first.value - second.value - third.value);
    }
    let income = figures
        .get(&("net_income", year, 4))
        .filter(|income| whole.unit.strip_suffix("/shares") == Some(income.unit.as_str()))
        .and_then(|income| amount(income.figure.value));
    if let (Some(income), Some(all)) = (income, on_basis(shares, year, 0))
        && all.value > 0.0
    {
        let three: Option<f64> = [1, 2, 3]
            .into_iter()
            .map(|quarter| Some(on_basis(shares, year, quarter)?.value))
            .sum();
        // The year's average is about that of its quarters' averages.
        let fourth = three
            .map(|three| 4.0 * all.value - three)
            .filter(|fourth| (0.5 * all.value..2.0 * all.value).contains(fourth));
        expected.push(income / fourth.unwrap_or(all.value));
    }
    let of = |metric| figures.get(&(metric, year, 0)).map(|served| served.figure.value);
    let (basic, diluted) = (of("eps_basic"), of("eps_diluted"));
    Some(Known {
        year: Stated::exactly(value),
        quarters,
        before: on_basis(earnings, year.checked_sub(1)?, 0),
        expected,
        alike: basic.is_none() || diluted.is_none() || basic == diluted,
    })
    .filter(|known| !known.expected.is_empty())
}

/// Whether the quarter's figure is to be read from the release: none is filed, or one that neither
/// sum comes near while the two agree (a figure filed in the wrong unit, or for another period).
fn is_wanted(figures: &Index<'_>, known: &Known, earnings: &'static str, year: i16) -> bool {
    figures
        .get(&(earnings, year, 4))
        .and_then(|served| amount(served.figure.value))
        .is_none_or(|filed| known.agreed().is_some() && !known.fits(filed))
}

/// The releases that may state a year's fourth quarter: the first two 8-K of the next four months
/// that announce results, and whether each was filed before the next quarter closed.
fn releases_of(accounts: &Accounts<'_>, end: Date) -> Vec<(Rank, bool)> {
    let after = |filed: Date| end.until(filed).map_or(0, |span| span.get_days());
    accounts
        .filings
        .iter()
        .enumerate()
        .filter(|(_, filing)| filing.form == "8-K" && filing.announces_results())
        .map(|(rank, filing)| (rank, after(filing.filed)))
        .filter(|(_, days)| (5..=120).contains(days))
        .take(2)
        .map(|(rank, days)| (rank, days <= 92))
        .collect()
}

/// The fiscal years with a figure, oldest first, and the last day of each.
fn years(figures: &Index<'_>) -> BTreeMap<i16, Date> {
    figures
        .iter()
        .filter(|((metric, _, quarter), _)| metric.starts_with("eps_") && *quarter == 0)
        .map(|((_, year, _), served)| (*year, served.figure.end))
        .collect()
}

/// The filings whose documents [`fill`] reads, by rank.
#[must_use]
pub fn wanted(accounts: &Accounts<'_>) -> BTreeSet<Rank> {
    let figures = index(accounts, Basis::First);
    let mut ranks = BTreeSet::new();
    for (year, end) in years(&figures) {
        let missing = AVERAGES.iter().any(|&(_, earnings, shares)| {
            known(&figures, year, (earnings, shares))
                .is_some_and(|known| is_wanted(&figures, &known, earnings, year))
        });
        if missing {
            ranks.extend(releases_of(accounts, end).into_iter().map(|(rank, _)| rank));
        }
    }
    ranks
}

/// Adds the fourth quarters' earnings per share that no report states, or states soundly: from the
/// releases' documents (their rows, by the rank of the filing), else estimated.
pub fn fill(accounts: &mut Accounts<'_>, documents: &BTreeMap<Rank, Vec<Vec<Row>>>) {
    let (first, latest) = (index(accounts, Basis::First), index(accounts, Basis::Latest));
    let mut filled: Vec<Served> = Vec::new();
    for (year, end) in years(&first) {
        let mut ranks = Vec::new();
        let mut read_from = Vec::new();
        for (rank, own) in releases_of(accounts, end) {
            for rows in documents.get(&rank).into_iter().flatten() {
                ranks.push(rank);
                read_from.push(Document {
                    rows: rows.clone(),
                    own,
                });
            }
        }
        for (average, earnings, shares) in AVERAGES {
            let Some(then) = known(&first, year, (earnings, shares)) else {
                continue;
            };
            let reading = is_wanted(&first, &then, earnings, year)
                .then(|| read(&then, average, &read_from))
                .flatten()
                .and_then(|(document, number)| Some((*ranks.get(document)?, number)));
            for figures in [&first, &latest] {
                let (Some(whole), Some(now)) = (
                    figures.get(&(earnings, year, 0)),
                    known(figures, year, (earnings, shares)),
                ) else {
                    continue;
                };
                if !is_wanted(figures, &now, earnings, year) {
                    continue;
                }
                let stated = reading.and_then(|(rank, number)| {
                    // The release is on the share basis of the annual report after it. It stands for
                    // the year as last restated, too, unless a restatement changed the year and
                    // leaves no room for it.
                    let factor = first.get(&(earnings, year, 0))?.share_factor?;
                    let times = whole.share_factor? / factor;
                    let unchanged = (then.year.value * times - now.year.value).abs() <= 0.0051;
                    (unchanged || now.fits(number.value * times)).then_some(())?;
                    let value = decimal(number.value, number.decimals)?;
                    Some((value, rank, Some(factor), Derivation::Released))
                });
                let is_filed = figures.contains_key(&(earnings, year, 4));
                let estimate = || {
                    let value = decimal(now.agreed().filter(|_| !is_filed)?, 2)?;
                    Some((
                        value,
                        whole.figure.filing,
                        whole.share_factor,
                        Derivation::Estimated,
                    ))
                };
                let Some((value, filing, share_factor, derivation)) = stated.or_else(estimate) else {
                    continue;
                };
                filled.push(Served {
                    figure: Figure {
                        quarter: 4,
                        start: fourth_start(figures, year, earnings),
                        value,
                        filing,
                        subtracted: None,
                        ..whole.figure
                    },
                    share_factor,
                    derivation,
                    ..(*whole).clone()
                });
            }
        }
    }
    let at = |served: &Served| (served.metric.name, served.basis, served.figure.year);
    let replaced: BTreeSet<_> = filled.iter().map(at).collect();
    accounts
        .figures
        .retain(|served| served.figure.quarter != 4 || !replaced.contains(&at(served)));
    accounts.figures.extend(filled);
}

/// The fourth quarter's first day: the one after the third's last.
fn fourth_start(figures: &Index<'_>, year: i16, earnings: &'static str) -> Option<Date> {
    let day_after = |metric| figures.get(&(metric, year, 3))?.figure.end.tomorrow().ok();
    figures
        .get(&("net_income", year, 4))
        .and_then(|income| income.figure.start)
        .or_else(|| day_after(earnings))
}

fn decimal(value: f64, decimals: u8) -> Option<Decimal> {
    // Not "-0.00".
    let value = if value == 0.0 { 0.0 } else { value };
    Decimal::parse(&format!("{value:.*}", usize::from(decimals.max(2)))).ok()
}
