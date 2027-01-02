//! One company's files, as the rows to store: its filings, its facts and its figures.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;
use market_core::Decimal;

use crate::metrics::{METRICS, Measure, Metric};
use crate::normalize::{self, Basis, Figure, Observation, Year};
use crate::sec::{self, CompanyFacts, Filing, Submissions};
use crate::splits::{self, Stated, Statements};

/// A fact, its filing by rank.
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    /// The taxonomy and the tag.
    pub concept: (&'a str, &'a str),
    /// The unit.
    pub unit: &'a str,
    /// The first day; `None` for a balance.
    pub start: Option<Date>,
    /// The last day.
    pub end: Date,
    /// The filing's place in [`Accounts::filings`].
    pub filing: usize,
    /// The day it was filed.
    pub filed: Date,
    /// Whether that filing is an annual report.
    pub annual: bool,
    /// The number as the source writes it.
    pub value: &'a str,
}

/// How a figure was had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Derivation {
    /// A report states it for its period.
    Reported,
    /// The difference of two amounts of the year to date.
    Subtracted,
    /// Read from an earnings release: [`crate::releases`].
    Released,
    /// Worked out from the year and its other quarters, and stated nowhere: [`crate::releases`].
    Estimated,
}

/// A figure of a metric, on a basis.
#[derive(Debug, Clone)]
pub struct Served {
    /// The metric.
    pub metric: &'static Metric,
    /// The basis.
    pub basis: Basis,
    /// The figure.
    pub figure: Figure,
    /// The unit it is in: a currency, a currency per share, or shares.
    pub unit: String,
    /// For shares, what the count is multiplied by to be on the share basis of the newest filing;
    /// a figure per share is divided by it.
    pub share_factor: Option<f64>,
    /// How it was had.
    pub derivation: Derivation,
}

/// A company's accounts.
#[derive(Debug)]
pub struct Accounts<'a> {
    /// The filings kept, oldest first; a place in it is the filing's rank.
    pub filings: Vec<Filing>,
    /// Every fact as filed.
    pub facts: Vec<Row<'a>>,
    /// The currency it reports in, in the newest fiscal year with figures.
    pub currency: Option<String>,
    /// The normalised figures.
    pub figures: Vec<Served>,
    /// Numbers of periodic reports that a decimal cannot hold: stored as facts, in no figure.
    pub unread: usize,
}

/// Whether a filing is kept without a fact citing it: the periodic reports, and the 8-K that
/// announces results.
fn is_kept(filing: &Filing) -> bool {
    sec::is_periodic(&filing.form) || (filing.form.starts_with("8-K") && filing.announces_results())
}

fn is_currency(unit: &str) -> bool {
    unit.len() == 3 && unit.bytes().all(|b| b.is_ascii_uppercase())
}

/// Reads a company's facts beside its filings (`listed`, in any order).
#[must_use]
pub fn read<'a>(facts: &'a CompanyFacts<'a>, submissions: &Submissions, listed: Vec<Filing>) -> Accounts<'a> {
    let each = || {
        facts.facts.iter().flat_map(|(taxonomy, concepts)| {
            concepts.iter().flat_map(move |(tag, concept)| {
                concept.units.iter().flat_map(move |(unit, values)| {
                    values
                        .iter()
                        .map(move |fact| (taxonomy.as_str(), tag.as_str(), unit.as_str(), fact))
                })
            })
        })
    };
    let mut by_accession: BTreeMap<String, Filing> = listed
        .into_iter()
        .map(|filing| (filing.accession.clone(), filing))
        .collect();
    let mut cited: BTreeSet<&str> = BTreeSet::new();
    for (_, _, _, fact) in each() {
        if cited.insert(fact.accession) && !by_accession.contains_key(fact.accession) {
            by_accession.insert(
                fact.accession.to_owned(),
                Filing {
                    accession: fact.accession.to_owned(),
                    form: fact.form.to_owned(),
                    filed: fact.filed,
                    report_date: None,
                    accepted: None,
                    items: None,
                    document: None,
                },
            );
        }
    }
    let mut filings: Vec<Filing> = by_accession
        .into_values()
        .filter(|filing| cited.contains(filing.accession.as_str()) || is_kept(filing))
        .collect();
    filings.sort_by(|a, b| (a.filed, &a.accession).cmp(&(b.filed, &b.accession)));
    let ranks: BTreeMap<&str, usize> = filings
        .iter()
        .enumerate()
        .map(|(rank, f)| (f.accession.as_str(), rank))
        .collect();

    let mut rows = Vec::new();
    let mut amounts: Vec<(&str, Date)> = Vec::new();
    let mut unread = 0_usize;
    let mut closings: BTreeSet<Date> = BTreeSet::new();
    let mut closing: BTreeMap<usize, BTreeMap<(Date, Date), usize>> = BTreeMap::new();
    let mut by_concept: BTreeMap<(&str, &str, &str), Vec<Row<'a>>> = BTreeMap::new();
    for (taxonomy, tag, unit, fact) in each() {
        let Some(&rank) = ranks.get(fact.accession) else {
            continue;
        };
        let row = Row {
            concept: (taxonomy, tag),
            unit,
            start: fact.start,
            end: fact.end,
            filing: rank,
            filed: fact.filed,
            annual: sec::is_annual(fact.form),
            value: fact.value,
        };
        rows.push(row);
        if !matches!(taxonomy, "us-gaap" | "ifrs-full") || !sec::is_periodic(fact.form) {
            continue;
        }
        // A filing cannot report on a period that has not ended: its dates are mistaken.
        if fact.end > fact.filed {
            continue;
        }
        if Decimal::parse(fact.value).is_err() {
            unread = unread.saturating_add(1);
        }
        if is_currency(unit) {
            amounts.push((unit, fact.end));
        }
        if let Some(start) = fact.start
            && sec::is_annual(fact.form)
            && normalize::is_year(start, fact.end)
        {
            let count = closing
                .entry(rank)
                .or_default()
                .entry((start, fact.end))
                .or_default();
            *count = count.saturating_add(1);
        }
        if let Some(start) = fact.start
            && normalize::is_reporting_period(start, fact.end)
        {
            closings.insert(fact.end);
        }
        by_concept.entry((taxonomy, tag, unit)).or_default().push(row);
    }
    // From the first to the last day the company's reported periods end on.
    let span = closings.first().copied().zip(closings.last().copied());
    let mut figures = Vec::new();
    let mut currency = None;
    if let Some((first, last)) = span {
        let reports: Vec<_> = closing.into_values().collect();
        let stated = normalize::stated_years(&reports);
        let years = normalize::years(&stated, year_end(submissions), first, last);
        let by_year = currencies(&amounts, &years);
        let factors = share_factors(&by_concept);
        for metric in METRICS {
            let units: BTreeSet<String> = match metric.measure {
                Measure::Currency => by_year.values().map(|c| (*c).to_owned()).collect(),
                Measure::PerShare => by_year.values().map(|c| per_share(c)).collect(),
                Measure::Shares => BTreeSet::from(["shares".to_owned()]),
            };
            for unit in units {
                let observations = observations(metric, &unit, &by_concept);
                // A year's figures are in the currency of that year, and nothing is subtracted
                // across a change of it.
                let in_unit = |year: i16| match metric.measure {
                    Measure::Currency => by_year.get(&year).is_some_and(|c| *c == unit),
                    Measure::PerShare => by_year.get(&year).is_some_and(|c| per_share(c) == unit),
                    Measure::Shares => true,
                };
                for basis in [Basis::First, Basis::Latest] {
                    let found = if metric.instant {
                        normalize::balances(&observations, &years, &closings, basis)
                    } else {
                        normalize::durations(&observations, &years, basis, metric.additive)
                    };
                    figures.extend(
                        found
                            .into_iter()
                            .filter(|f| in_unit(f.year))
                            .map(|figure| Served {
                                metric,
                                basis,
                                figure,
                                unit: unit.clone(),
                                derivation: match figure.subtracted {
                                    None => Derivation::Reported,
                                    Some(_) => Derivation::Subtracted,
                                },
                                share_factor: match metric.measure {
                                    Measure::Currency => None,
                                    Measure::PerShare | Measure::Shares => {
                                        factors.get(&figure.filing).copied()
                                    }
                                },
                            }),
                    );
                }
            }
        }
        let newest = figures.iter().map(|served| served.figure.year).max();
        currency = newest
            .and_then(|year| by_year.get(&year))
            .map(|c| (*c).to_owned());
    }
    Accounts {
        filings,
        facts: rows,
        currency,
        figures,
        unread,
    }
}

fn per_share(currency: &str) -> String {
    format!("{currency}/shares")
}

/// The currency of each fiscal year, by its label. A company reports in one, and may give some
/// amounts in another for convenience: the one most amounts are in overall, unless another has
/// more than twice as many that year. Then the company has changed its currency.
fn currencies<'a>(amounts: &[(&'a str, Date)], years: &[Year]) -> BTreeMap<i16, &'a str> {
    fn most<'a>(counts: &BTreeMap<&'a str, usize>) -> Option<(&'a str, usize)> {
        counts
            .iter()
            .map(|(&unit, &count)| (unit, count))
            .max_by_key(|&(unit, count)| (count, unit))
    }
    let mut overall: BTreeMap<&str, usize> = BTreeMap::new();
    let mut yearly: BTreeMap<i16, BTreeMap<&str, usize>> = BTreeMap::new();
    for &(unit, end) in amounts {
        let all = overall.entry(unit).or_default();
        *all = all.saturating_add(1);
        for year in years.iter().filter(|year| year.start < end && end <= year.end) {
            let count = yearly.entry(year.label).or_default().entry(unit).or_default();
            *count = count.saturating_add(1);
        }
    }
    let usual = most(&overall).map(|(unit, _)| unit);
    yearly
        .into_iter()
        .filter_map(|(year, counts)| {
            let (top, count) = most(&counts)?;
            let usual = usual.filter(|unit| counts.get(unit).is_some_and(|n| n.saturating_mul(2) >= count));
            Some((year, usual.unwrap_or(top)))
        })
        .collect()
}

/// What makes the share counts of each periodic report comparable to the newest one's.
fn share_factors(by_concept: &BTreeMap<(&str, &str, &str), Vec<Row<'_>>>) -> BTreeMap<usize, f64> {
    let rows = |wanted: (&'static str, &'static str)| {
        by_concept
            .iter()
            .filter(move |((taxonomy, tag, _), _)| (*taxonomy, *tag) == wanted)
            .flat_map(|(_, rows)| rows)
            .filter_map(|row| Some((row, row.value.parse::<f64>().ok()?)))
    };
    let mut statements = Statements::new();
    for (taxonomy, tag, average) in splits::COUNTS {
        for (row, value) in rows((taxonomy, tag)).filter(|&(_, value)| value > 0.0) {
            if let Some(start) = row.start {
                let period = statements.entry((average, start, row.end)).or_default();
                period.entry(row.filing).or_default().shares = Some(value);
            }
        }
    }
    for (taxonomy, tag, average) in splits::EARNINGS {
        for (row, value) in rows((taxonomy, tag)) {
            if let Some(start) = row.start {
                let period = statements.entry((average, start, row.end)).or_default();
                let stated: &mut Stated = period.entry(row.filing).or_default();
                stated.earnings = stated.earnings.or(Some(value));
            }
        }
    }
    let ratios: Vec<(usize, f64)> = splits::RATIOS
        .into_iter()
        .flat_map(rows)
        .map(|(row, value)| (row.filing, value))
        .collect();
    splits::factors(&statements, &ratios)
}

/// What a company states of a metric in a unit.
fn observations(
    metric: &Metric,
    unit: &str,
    by_concept: &BTreeMap<(&str, &str, &str), Vec<Row<'_>>>,
) -> Vec<Observation> {
    let rows = |taxonomy, tag| by_concept.get(&(taxonomy, tag, unit)).into_iter().flatten();
    let all = metric
        .tags()
        .flat_map(|(taxonomy, tag, tier, priority)| {
            rows(taxonomy, tag).filter_map(move |row| {
                Some(Observation {
                    tier,
                    priority,
                    start: row.start,
                    end: row.end,
                    filing: row.filing,
                    filed: row.filed,
                    annual: row.annual,
                    value: Decimal::parse(row.value).ok()?,
                })
            })
        })
        .collect();
    let Some(beside) = metric.parts_beside else {
        return all;
    };
    let mut amounts: BTreeMap<(Date, Date), Decimal> = BTreeMap::new();
    for row in beside.iter().flat_map(|tag| rows("us-gaap", tag)) {
        if let (Some(start), Ok(value)) = (row.start, Decimal::parse(row.value)) {
            let most = amounts.entry((start, row.end)).or_insert(value);
            *most = value.max(*most);
        }
    }
    normalize::totals_only(all, &amounts)
}

fn year_end(submissions: &Submissions) -> Option<(i8, i8)> {
    let text = submissions.fiscal_year_end.as_deref()?;
    Some((text.get(..2)?.parse().ok()?, text.get(2..4)?.parse().ok()?))
}
