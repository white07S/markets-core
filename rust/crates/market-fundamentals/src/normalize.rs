//! From what a company filed to its fiscal quarters and years.
//!
//! A source labels a fact with the fiscal period of the *filing*, which for a comparative figure
//! is another period than the fact's own. So nothing here reads that label: a period is known by
//! its dates and the company's fiscal years.
//!
//! - **Fiscal years** are the year-long periods the annual reports state, one to a label, with
//!   whole years between them filled in. Without an annual report yet, the year end the source
//!   states is used. A year is named for the calendar year it ends in, a 52- or 53-week year
//!   ending in early January for the one before.
//! - **Which value.** Tags of one tier mean the same; a later tier means something close. As first
//!   filed, the first filing that states the period decides, whatever the tier. As last restated,
//!   the first tier that states the period at all, then its last filing. A whole year is what an
//!   annual report states, where one does.
//! - **Quarters** are taken as reported, else by subtracting year-to-date amounts, never for a
//!   metric that does not add up (per-share figures). As first filed, whichever was known first.
//! - **What is subtracted from what.** Only amounts of one tier stated in the same round of
//!   filings: both in the year they were new, or both as comparatives a year later. Between two
//!   rounds, a company that sold a business restates both; where only one amount changed, the
//!   round in which they do not match is left out as last restated. As first filed, the first round
//!   counts whatever came later.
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
    /// The day it was filed.
    pub filed: Date,
    /// Whether that filing is an annual report.
    pub annual: bool,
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
/// of each other, or go by one label (a change of year end, the company merged into), the one most
/// facts use is the year.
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
        if !years
            .iter()
            .any(|&(_, end)| near(end, period.1) || label(end) == label(period.1))
        {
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
    let mut years: Vec<Year> = Vec::new();
    for (end, start) in by_end {
        // Whole years that no annual report states, between two that one does.
        while let Some(before) = years.last().copied()
            && let Some(next) = following(before)
            && days(next.end, start) >= -7
        {
            years.push(next);
        }
        years.push(Year {
            start,
            end,
            label: label(end),
        });
    }
    // The years since the last annual report: as far as there are facts, and the one under way.
    while let Some(newest) = years.last().copied()
        && let Some(next) = following(newest)
    {
        if next.end >= last {
            let end = next.start.checked_add(380.days()).unwrap_or(next.end);
            years.push(Year { end, ..next });
            break;
        }
        years.push(next);
    }
    years
}

/// The year after `year`, twelve months long.
fn following(year: Year) -> Option<Year> {
    Some(Year {
        start: year.end.tomorrow().ok()?,
        end: year.end.checked_add(1.year()).ok()?,
        label: year.label.saturating_add(1),
    })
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

/// Whether two amounts differ by more than a hundredth of `whole`.
fn differ(a: Decimal, b: Decimal, whole: Decimal) -> bool {
    let size = |value: Decimal| {
        if value.is_negative() {
            Decimal::ZERO.checked_sub(value).unwrap_or(value)
        } else {
            value
        }
    };
    let hundred = Decimal::from_parts(100, 0).unwrap_or(Decimal::ZERO);
    a.checked_sub(b)
        .and_then(|change| size(change).checked_mul(hundred))
        .map_or(a != b, |change| change > size(whole))
}

/// The longer and the shorter amount of a round.
type Pair = (Observation, Observation);

/// Which of two rounds does not match in itself, when between them only one of the amounts was
/// restated and the time between the two thereby changed: the later round when it is the longer
/// amount, as the shorter one still has what was sold; the earlier when it is the shorter.
fn mismatched(earlier: &Pair, later: &Pair) -> (bool, bool) {
    let between = |pair: &Pair| pair.0.value.checked_sub(pair.1.value).unwrap_or(Decimal::ZERO);
    let long = differ(earlier.0.value, later.0.value, earlier.0.value);
    let short = differ(earlier.1.value, later.1.value, earlier.1.value);
    let moved = differ(between(earlier), between(later), earlier.0.value);
    (moved && short && !long, moved && long && !short)
}

/// The round of filings an amount is stated in: 0 in the year after its period, 1 as a comparative
/// a year later, and so on.
fn round(o: &Observation) -> i32 {
    days(o.end, o.filed).max(0).checked_div(365).unwrap_or(0)
}

/// The amounts of a longer and a shorter year-to-date period to subtract, as the module says.
/// `served` is the longer period's value as served: a later tier is used only where it states the
/// same.
fn comparable(
    longer: &[Observation],
    shorter: &[Observation],
    basis: Basis,
    served: Observation,
) -> Option<Pair> {
    let tiers: BTreeSet<u8> = longer.iter().map(|o| o.tier).collect();
    tiers.into_iter().find_map(|tier| {
        // One value a round, its last; dated from the filing that first stated it.
        let rounds = |versions: &[Observation]| {
            let mut found: BTreeMap<i32, Observation> = BTreeMap::new();
            for o in by_filing(versions, Basis::First, Some(tier), None) {
                let same = found.values().next_back().filter(|last| last.value == o.value);
                let dated = same.copied().unwrap_or(o);
                found.insert(round(&o), dated);
            }
            found
        };
        let (long, short) = (rounds(longer), rounds(shorter));
        let pairs: Vec<Pair> = long
            .iter()
            .filter_map(|(at, o)| Some((*o, *short.get(at)?)))
            .collect();
        let sound: Vec<Pair> = pairs
            .iter()
            .enumerate()
            .filter(|&(at, pair)| {
                let before = at.checked_sub(1).and_then(|i| pairs.get(i));
                let after = at.checked_add(1).and_then(|i| pairs.get(i));
                !before.is_some_and(|before| mismatched(before, pair).1)
                    && !after.is_some_and(|after| mismatched(pair, after).0)
            })
            .map(|(_, pair)| *pair)
            .collect();
        // As first filed is what could be had then: no later round has a say in it.
        let pair = match basis {
            Basis::First => pairs.first(),
            Basis::Latest => sound.last(),
        }?;
        let same = !differ(pair.0.value, served.value, served.value);
        (tier == served.tier || same).then_some(*pair)
    })
}

/// The figures of a metric measured over a period (revenue, a cash flow, earnings per share).
#[must_use]
pub fn durations(observations: &[Observation], years: &[Year], basis: Basis, additive: bool) -> Vec<Figure> {
    let mut figures = Vec::new();
    // Last days of the quarters taken so far, by the year they went to: the newest year first.
    let mut taken: Vec<(Date, Date)> = Vec::new();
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
            // A whole year is what annual reports state; a later note on it may be of a part.
            let longer = to_date.get(&end).map_or(&[][..], Vec::as_slice);
            let annual: Vec<Observation> = longer.iter().filter(|o| o.annual).copied().collect();
            let longer = if number == 4 && !annual.is_empty() {
                &annual
            } else {
                longer
            };
            let whole = choose(longer, basis, None, None);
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
            if taken.iter().any(|&(at, to)| to != year.end && near(at, end)) {
                continue;
            }
            // A last quarter as large as the year is the year, tagged with the wrong dates.
            let alone: Vec<Observation> = alone
                .get(&end)
                .into_iter()
                .flatten()
                .filter(|o| {
                    number != 4 || o.value.is_zero() || whole.is_none_or(|year| year.value != o.value)
                })
                .copied()
                .collect();
            let reported = choose(&alone, basis, None, None)
                .map(|o| figure(o, number, o.start.unwrap_or(year.start), o.value, None));
            let subtracted = whole.filter(|_| additive).and_then(|served| {
                let shorter = to_date.range(..end).rev();
                shorter
                    .filter(|&(&before, _)| is_quarter(days(before, end)))
                    .find_map(|(&before, shorter)| {
                        let (o, prior) = comparable(longer, shorter, basis, served)?;
                        let value = o.value.checked_sub(prior.value).ok()?;
                        let start = before.tomorrow().ok()?;
                        Some(figure(o, number, start, value, Some(prior.filing)))
                    })
            });
            let known = |f: &Figure| f.subtracted.map_or(f.filing, |prior| prior.max(f.filing));
            let quarter = match (reported, subtracted) {
                (Some(reported), Some(subtracted))
                    if basis == Basis::First && known(&subtracted) < known(&reported) =>
                {
                    Some(subtracted)
                }
                (reported, subtracted) => reported.or(subtracted),
            };
            if let Some(quarter) = quarter {
                taken.push((end, year.end));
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
/// whose later tiers may be a part of it:
/// - a tag of the first tier, for a period for which the company states less than half under it of
///   what it states under a later tier in the same filing, if it mostly does so where it states
///   both (once may be a loss taken off the total): its total is the other;
/// - an amount of a later tier at most five times the company's amount in `beside` for the same
///   period (a bank's fees, beside its interest income): its total is not stated.
#[must_use]
pub fn totals_only(
    observations: Vec<Observation>,
    beside: &BTreeMap<(Date, Date), Decimal>,
) -> Vec<Observation> {
    let times = |value: Decimal, by| {
        Decimal::from_parts(by, 0)
            .and_then(|by| value.checked_mul(by))
            .unwrap_or(value)
    };
    let mut later: BTreeMap<(Rank, Option<Date>, Date), Decimal> = BTreeMap::new();
    for o in observations.iter().filter(|o| o.tier > 1) {
        let most = later.entry((o.filing, o.start, o.end)).or_insert(o.value);
        *most = o.value.max(*most);
    }
    // For each tag of the first tier: how often it stands beside a later tier, and the periods for
    // which it states less than half.
    type Periods = Vec<(Option<Date>, Date)>;
    let mut beside_later: BTreeMap<u8, (usize, Periods)> = BTreeMap::new();
    for o in observations.iter().filter(|o| o.tier == 1) {
        if let Some(&other) = later.get(&(o.filing, o.start, o.end)) {
            let (all, below) = beside_later.entry(o.priority).or_default();
            *all = all.saturating_add(1);
            if times(o.value, 2) < other {
                below.push((o.start, o.end));
            }
        }
    }
    let is_part = |o: &Observation| {
        beside_later.get(&o.priority).is_some_and(|(all, below)| {
            below.len().saturating_mul(2) > *all && below.contains(&(o.start, o.end))
        })
    };
    observations
        .into_iter()
        .filter(|o| {
            if o.tier == 1 {
                !is_part(o)
            } else {
                o.start
                    .and_then(|start| beside.get(&(start, o.end)))
                    .is_none_or(|&other| times(other, 5) < o.value)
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
