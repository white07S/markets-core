//! One company's files, as the rows to store: its filings, its facts and its figures.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;
use market_core::Decimal;

use crate::metrics::{METRICS, Measure, Metric};
use crate::normalize::{self, Basis, Figure, Observation};
use crate::sec::{self, CompanyFacts, Filing, Submissions};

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
    /// The number as the source writes it.
    pub value: &'a str,
}

/// A figure of a metric, on a basis.
#[derive(Debug, Clone, Copy)]
pub struct Served {
    /// The metric.
    pub metric: &'static Metric,
    /// The basis.
    pub basis: Basis,
    /// The figure.
    pub figure: Figure,
}

/// A company's accounts.
#[derive(Debug)]
pub struct Accounts<'a> {
    /// The filings kept, oldest first; a place in it is the filing's rank.
    pub filings: Vec<Filing>,
    /// Every fact as filed.
    pub facts: Vec<Row<'a>>,
    /// The currency most of its periodic facts are in.
    pub currency: Option<String>,
    /// The normalised figures.
    pub figures: Vec<Served>,
    /// Numbers of periodic reports that a decimal cannot hold: stored as facts, in no figure.
    pub unread: usize,
}

/// Whether a filing is kept without a fact citing it: the periodic reports, and the 8-K that
/// announces results (item 2.02).
fn is_kept(filing: &Filing) -> bool {
    sec::is_periodic(&filing.form)
        || (filing.form.starts_with("8-K")
            && filing
                .items
                .as_deref()
                .is_some_and(|items| items.split(',').any(|item| item.trim() == "2.02")))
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
    let mut currencies: BTreeMap<&str, usize> = BTreeMap::new();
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
            value: fact.value,
        };
        rows.push(row);
        if !matches!(taxonomy, "us-gaap" | "ifrs-full") || !sec::is_periodic(fact.form) {
            continue;
        }
        if Decimal::parse(fact.value).is_err() {
            unread = unread.saturating_add(1);
        }
        if is_currency(unit) {
            let count = currencies.entry(unit).or_default();
            *count = count.saturating_add(1);
        }
        if let Some(start) = fact.start
            && sec::is_annual(fact.form)
            && normalize::is_year(start, fact.end)
        {
            let count = closing
                .entry(rank)
                .or_default()
                .entry((fact.end, start))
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
    let currency = currencies
        .into_iter()
        .max_by_key(|&(unit, count)| (count, unit))
        .map(|(unit, _)| unit.to_owned());
    // The year an annual report closes on: the last in it, with the first day most of it uses.
    let closed: Vec<(Date, Date)> = closing
        .values()
        .filter_map(|years| {
            let (&(last, _), _) = years.last_key_value()?;
            let (&(end, start), _) = years
                .iter()
                .filter(|((end, _), _)| *end == last)
                .max_by_key(|(_, count)| **count)?;
            Some((start, end))
        })
        .collect();
    let span = rows
        .iter()
        .map(|row| row.end)
        .fold(None, |span: Option<(Date, Date)>, end| {
            Some(span.map_or((end, end), |(first, last)| (first.min(end), last.max(end))))
        });
    let mut figures = Vec::new();
    if let (Some(currency), Some((first, last))) = (currency.as_deref(), span) {
        let years = normalize::years(&closed, year_end(submissions), first, last);
        for metric in METRICS {
            let unit = match metric.measure {
                Measure::Currency => currency.to_owned(),
                Measure::PerShare => format!("{currency}/shares"),
                Measure::Shares => "shares".to_owned(),
            };
            let observations: Vec<Observation> = metric
                .tags()
                .flat_map(|(taxonomy, tag, tier, priority)| {
                    by_concept
                        .get(&(taxonomy, tag, unit.as_str()))
                        .into_iter()
                        .flatten()
                        .filter_map(move |row| {
                            Some(Observation {
                                tier,
                                priority,
                                start: row.start,
                                end: row.end,
                                filing: row.filing,
                                value: Decimal::parse(row.value).ok()?,
                            })
                        })
                })
                .collect();
            for basis in [Basis::First, Basis::Latest] {
                let found = if metric.instant {
                    normalize::balances(&observations, &years, &closings, basis)
                } else {
                    normalize::durations(&observations, &years, basis, metric.additive)
                };
                figures.extend(found.into_iter().map(|figure| Served {
                    metric,
                    basis,
                    figure,
                }));
            }
        }
    }
    Accounts {
        filings,
        facts: rows,
        currency,
        figures,
        unread,
    }
}

fn year_end(submissions: &Submissions) -> Option<(i8, i8)> {
    let text = submissions.fiscal_year_end.as_deref()?;
    Some((text.get(..2)?.parse().ok()?, text.get(2..4)?.parse().ok()?))
}
