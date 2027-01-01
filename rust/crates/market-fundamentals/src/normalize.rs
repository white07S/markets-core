//! From what a company filed to its fiscal quarters and years.
//!
//! A source labels a fact with the fiscal period of the *filing*, which for a comparative figure
//! is another period than the fact's own. So nothing here reads that label: a period is known by
//! its dates and the company's fiscal years.
//!
//! - **Fiscal years** are the year-long periods the annual reports close on. Without an annual
//!   report yet, the year end the source states is used. A year is named for the calendar year it
//!   ends in, a 52- or 53-week year ending in early January for the one before.
//! - **Which value.** Tags of one tier mean the same; a later tier means something close. As first
//!   filed, the first filing that states the period decides, whatever the tier, then the tier and
//!   the order of the tags. As last restated, the first tier that states the period at all, then
//!   its last filing.
//! - **Quarters** are taken as reported, else by subtracting year-to-date amounts, never for a
//!   metric that does not add up (per-share figures). The amount subtracted is the one known when
//!   the longer period was filed; if none was, the first filed later. A longer period restated
//!   without the shorter one (after a spin-off, say) is not comparable with it: the quarter is then
//!   taken from the last version of both that is.
//! - **A quarter's place** is the one its last day is nearest to, counted in quarters from the
//!   year's first day, and at most 25 days away: quarters of 12 and 16 weeks fit, a quarter of
//!   another calendar does not.
//! - **A change of year end** makes years overlap. A quarter then belongs to the newer calendar.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{ToSpan, civil::Date};
use market_core::Decimal;

/// A filing's place among the company's filings, oldest first.
pub type Rank = usize;

/// One reported value, in the unit its metric is served in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// The tier of its tag for the metric, 1 first.
    pub tier: u8,
    /// The tag's place within its tier, lowest first; it names the tag.
    pub priority: u8,
    /// The first day; `None` for a balance at a date.
    pub start: Option<Date>,
    /// The last day, or the balance's date.
    pub end: Date,
    /// The filing that states it.
    pub filing: Rank,
    /// The value as filed.
    pub value: Decimal,
}

/// Which filing decides when several state a period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Basis {
    /// The first: as originally reported.
    First,
    /// The last: with every restatement so far.
    Latest,
}

/// A fiscal year's first and last day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Year {
    /// Its first day.
    pub start: Date,
    /// Its last day; for the year under way, a day it cannot outlast.
    pub end: Date,
    /// The name it goes by.
    pub label: i16,
}

/// One figure of one fiscal period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Figure {
    /// The fiscal year's label.
    pub year: i16,
    /// 1 to 4, or 0 for the whole year.
    pub quarter: u8,
    /// The first day; `None` for a balance.
    pub start: Option<Date>,
    /// The last day, or the balance's date.
    pub end: Date,
    /// The value.
    pub value: Decimal,
    /// The tier and priority of the tag it was stated under.
    pub tag: (u8, u8),
    /// The filing that states it, or the longer period it was subtracted from.
    pub filing: Rank,
    /// The filing of the amount subtracted.
    pub subtracted: Option<Rank>,
}

/// Days from `a` to `b`, negative when `b` is earlier.
fn days(a: Date, b: Date) -> i32 {
    a.until(b).map_or(0, |span| span.get_days())
}

/// The length of a period, both days included.
fn length(start: Date, end: Date) -> i32 {
    days(start, end).saturating_add(1)
}

fn near(a: Date, b: Date) -> bool {
    days(a, b).abs() <= 7
}

/// Whether a period is a fiscal year long (52 or 53 weeks, or a calendar year).
#[must_use]
pub fn is_year(start: Date, end: Date) -> bool {
    (350..=380).contains(&length(start, end))
}

/// Whether a period is a fiscal quarter long: 13 weeks, or 12 to 17 where a year has unequal ones.
fn is_quarter(length: i32) -> bool {
    (80..=120).contains(&length)
}

/// The quarter that a period from the year's first day ends with, and how far its last day is
/// from that quarter's even place, in tenths of a day.
fn quarter(length: i32) -> Option<(u8, i32)> {
    (1_u8..=4)
        .zip([913, 1826, 2739, 3652])
        .map(|(number, place)| (number, length.saturating_mul(10).saturating_sub(place).abs()))
        .min_by_key(|&(_, off)| off)
        .filter(|&(_, off)| off <= 250)
}

/// The name of the year ending on `end`.
fn label(end: Date) -> i16 {
    end.checked_sub(15.days()).unwrap_or(end).year()
}

/// The fiscal years that annual reports state, each report given as its year-long periods (first
/// day, last day) with the number of facts on each. A period counts where at least a fifth as
/// many facts use it as the report's commonest: a report states the years it compares, and now
/// and then a single fact about another (next year's tax rate). Of periods that end within a week
/// of each other, the one most facts use is the year.
#[must_use]
pub fn stated_years(reports: &[BTreeMap<(Date, Date), usize>]) -> Vec<(Date, Date)> {
    let mut support: BTreeMap<(Date, Date), usize> = BTreeMap::new();
    for report in reports {
        let most = report.values().copied().max().unwrap_or(0);
        for (&period, &facts) in report
            .iter()
            .filter(|&(_, &facts)| facts.saturating_mul(5) >= most)
        {
            let all = support.entry(period).or_default();
            *all = all.saturating_add(facts);
        }
    }
    let mut periods: Vec<((Date, Date), usize)> = support.into_iter().collect();
    periods.sort_by_key(|&(period, facts)| (std::cmp::Reverse(facts), period));
    let mut years: Vec<(Date, Date)> = Vec::new();
    for (period, _) in periods {
        if !years.iter().any(|&(_, end)| near(end, period.1)) {
            years.push(period);
        }
    }
    years
}

/// The fiscal years, oldest first, the one under way last. `closed` are the year-long periods the
/// annual reports close on; without any, years ending on `year_end` (month, day) that cover
/// `first` to `last`, the dates the company's facts span.
#[must_use]
pub fn years(closed: &[(Date, Date)], year_end: Option<(i8, i8)>, first: Date, last: Date) -> Vec<Year> {
    let mut by_end: BTreeMap<Date, Date> = BTreeMap::new();
    for &(start, end) in closed {
        by_end.entry(end).or_insert(start);
    }
    if by_end.is_empty() {
        let Some((month, day)) = year_end else {
            return Vec::new();
        };
        // 29 February exists only in leap years; the 28th is near enough for a year end.
        let ending = |year| {
            Date::new(year, month, day)
                .or_else(|_| Date::new(year, month, 28))
                .ok()
        };
        for year in first.year()..=last.year().saturating_add(1) {
            if let (Some(before), Some(end)) = (ending(year.saturating_sub(1)), ending(year))
                && let Ok(start) = before.tomorrow()
            {
                by_end.insert(end, start);
            }
        }
        return by_end
            .into_iter()
            .map(|(end, start)| Year {
                start,
                end,
                label: label(end),
            })
            .collect();
    }
    let mut years: Vec<Year> = by_end
        .into_iter()
        .map(|(end, start)| Year {
            start,
            end,
            label: label(end),
        })
        .collect();
    if let Some(newest) = years.last().copied()
        && let Ok(start) = newest.end.tomorrow()
        && let Ok(end) = start.checked_add(380.days())
    {
        years.push(Year {
            start,
            end,
            label: newest.label.saturating_add(1),
        });
    }
    years
}

/// The versions of one period's value: what each filing states, under each tag.
type Versions = Vec<Observation>;

/// The versions that count, oldest filing first and one a filing: of `tier`, or for
/// [`Basis::Latest`] of the first tier there is; only filings up to `upto`.
fn by_filing(
    versions: &[Observation],
    basis: Basis,
    tier: Option<u8>,
    upto: Option<Rank>,
) -> Vec<Observation> {
    let known = |o: &&Observation| tier.is_none_or(|t| o.tier == t) && upto.is_none_or(|u| o.filing <= u);
    let best = versions.iter().filter(known).map(|o| o.tier).min();
    let mut found: Vec<Observation> = versions
        .iter()
        .filter(known)
        .filter(|o| basis == Basis::First || Some(o.tier) == best)
        .copied()
        .collect();
    found.sort_by_key(|o| (o.filing, o.tier, o.priority));
    found.dedup_by_key(|o| o.filing);
    found
}

/// The version that decides.
///
/// The last filing often repeats a value unchanged, as a comparative. The value is then the one
/// of the filing that first stated it after the last different one: restated by that filing, and
/// known since.
fn choose(
    versions: &[Observation],
    basis: Basis,
    tier: Option<u8>,
    upto: Option<Rank>,
) -> Option<Observation> {
    let found = by_filing(versions, basis, tier, upto);
    match basis {
        Basis::First => found.first().copied(),
        Basis::Latest => {
            let last = found.last()?.value;
            found.into_iter().rev().take_while(|o| o.value == last).last()
        }
    }
}

/// The amounts of a longer and a shorter year-to-date period whose difference is the time between.
fn comparable(
    longer: &[Observation],
    shorter: &[Observation],
    basis: Basis,
) -> Option<(Observation, Observation)> {
    let newest = choose(longer, basis, None, None)?;
    let tier = Some(newest.tier);
    let known_at = |filing| choose(shorter, Basis::Latest, tier, Some(filing));
    let or_later = |filing| known_at(filing).or_else(|| choose(shorter, Basis::First, tier, None));
    if basis == Basis::First {
        return Some((newest, or_later(newest.filing)?));
    }
    // The longer period's distinct values, each from the filing that first stated it.
    let mut stages = by_filing(longer, basis, tier, None);
    stages.dedup_by_key(|o| o.value);
    while let Some(o) = stages.pop() {
        let Some(before) = stages.last() else {
            return Some((o, or_later(o.filing)?));
        };
        let Some(prior) = known_at(o.filing) else {
            continue;
        };
        // Restated since the longer period's value before this one, or stated only since.
        if known_at(before.filing).is_none_or(|old| old.value != prior.value) {
            return Some((o, prior));
        }
    }
    None
}

/// The figures of a metric measured over a period (revenue, a cash flow, earnings per share).
#[must_use]
pub fn durations(observations: &[Observation], years: &[Year], basis: Basis, additive: bool) -> Vec<Figure> {
    let mut figures = Vec::new();
    // Last days of the quarters taken so far, by the year they went to: the newest year first.
    let mut taken: Vec<(Date, i16)> = Vec::new();
    for year in years.iter().rev() {
        let mut to_date: BTreeMap<Date, Versions> = BTreeMap::new();
        let mut alone: BTreeMap<Date, Versions> = BTreeMap::new();
        for o in observations {
            let Some(start) = o.start else { continue };
            if days(year.end, o.end) > 7 || days(year.start, start) < -7 {
                continue;
            }
            if near(start, year.start) {
                to_date.entry(o.end).or_default().push(*o);
            }
            if is_quarter(length(start, o.end)) {
                alone.entry(o.end).or_default().push(*o);
            }
        }
        let mut ends: Vec<Date> = to_date.keys().chain(alone.keys()).copied().collect();
        ends.sort_unstable();
        ends.dedup();
        for end in ends {
            let Some((number, off)) = quarter(length(year.start, end)) else {
                continue;
            };
            let whole = to_date.get(&end).and_then(|v| choose(v, basis, None, None));
            let figure = |o: Observation, quarter, start, value, subtracted| Figure {
                year: year.label,
                quarter,
                start: Some(start),
                end,
                value,
                tag: (o.tier, o.priority),
                filing: o.filing,
                subtracted,
            };
            if number == 4
                && let Some(o) = whole
                && is_year(year.start, end)
            {
                figures.push((off, figure(o, 0, year.start, o.value, None)));
            }
            if taken.iter().any(|&(at, to)| to != year.label && near(at, end)) {
                continue;
            }
            let reported = alone.get(&end).and_then(|v| choose(v, basis, None, None));
            let quarter = if let Some(o) = reported {
                Some(figure(o, number, o.start.unwrap_or(year.start), o.value, None))
            } else if additive && let Some(longer) = to_date.get(&end) {
                to_date
                    .range(..end)
                    .rev()
                    .filter(|&(&before, _)| is_quarter(days(before, end)))
                    .find_map(|(&before, shorter)| {
                        let (o, prior) = comparable(longer, shorter, basis)?;
                        let value = o.value.checked_sub(prior.value).ok()?;
                        Some(figure(
                            o,
                            number,
                            before.tomorrow().ok()?,
                            value,
                            Some(prior.filing),
                        ))
                    })
            } else {
                None
            };
            if let Some(quarter) = quarter {
                taken.push((end, year.label));
                figures.push((off, quarter));
            }
        }
    }
    one_each(figures)
}

/// The figures of a metric measured at a date (assets, equity), at each quarter's last day.
/// `closings` are the days the company's reported periods end on: a balance on another day (of an
/// acquisition, say) is no quarter's.
#[must_use]
pub fn balances(
    observations: &[Observation],
    years: &[Year],
    closings: &BTreeSet<Date>,
    basis: Basis,
) -> Vec<Figure> {
    let mut at: BTreeMap<Date, Versions> = BTreeMap::new();
    for o in observations
        .iter()
        .filter(|o| o.start.is_none() && closings.contains(&o.end))
    {
        at.entry(o.end).or_default().push(*o);
    }
    let figures = at.iter().filter_map(|(&end, versions)| {
        let (year, (quarter, off)) = years.iter().rev().find_map(|year| {
            let inside = end > year.start && days(year.end, end) <= 7;
            let place = quarter(length(year.start, end))?;
            inside.then_some((year.label, place))
        })?;
        let o = choose(versions, basis, None, None)?;
        let figure = Figure {
            year,
            quarter,
            start: None,
            end,
            value: o.value,
            tag: (o.tier, o.priority),
            filing: o.filing,
            subtracted: None,
        };
        Some((off, figure))
    });
    one_each(figures.collect())
}

/// Takes out what states only a part of a total, for a metric whose first tier is the total and
/// whose later tiers may be a part of it. `beside` are the periods for which the company states
/// that its total is another (a bank's interest income): only the first tier counts there. And
/// where one filing states less than half as much under the first tier as under a later one, the
/// first tier is the part, for that period.
#[must_use]
pub fn totals_only(observations: Vec<Observation>, beside: &BTreeSet<(Date, Date)>) -> Vec<Observation> {
    let period = |o: &Observation| (o.start, o.end);
    let parts: BTreeSet<(Option<Date>, Date)> = observations
        .iter()
        .filter(|o| o.tier == 1)
        .filter(|first| {
            observations.iter().any(|o| {
                o.tier > 1
                    && o.filing == first.filing
                    && period(o) == period(first)
                    && first
                        .value
                        .checked_add(first.value)
                        .is_ok_and(|twice| twice < o.value)
            })
        })
        .map(period)
        .collect();
    observations
        .into_iter()
        .filter(|o| {
            if o.tier == 1 {
                !parts.contains(&period(o))
            } else {
                o.start.is_none_or(|start| !beside.contains(&(start, o.end)))
            }
        })
        .collect()
}

/// Whether a period's last day closes one of the company's reporting periods: a quarter, or a
/// year to date.
#[must_use]
pub fn is_reporting_period(start: Date, end: Date) -> bool {
    let length = length(start, end);
    is_quarter(length) || quarter(length).is_some()
}

/// One figure per fiscal period, in order: of several, the one nearest to the period's even
/// place, then the later.
fn one_each(mut figures: Vec<(i32, Figure)>) -> Vec<Figure> {
    figures.sort_by_key(|(off, f)| (f.year, f.quarter, *off, std::cmp::Reverse(f.end)));
    figures.dedup_by_key(|(_, f)| (f.year, f.quarter));
    figures.into_iter().map(|(_, figure)| figure).collect()
}
