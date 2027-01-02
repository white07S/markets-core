//! Share splits, and what makes share counts and per-share figures comparable across them.
//!
//! After a split a company restates the share counts and per-share figures of every earlier
//! period it repeats. So a filing's figures are all on one basis, and two filings compare by the
//! periods both state: three times the shares and a third of the earnings per share is a split of
//! 3 for 1 between them. No date of the split is needed, and a stock dividend, a reverse split
//! or the exchange of shares in a merger shows the same way.
//!
//! - **Evidence.** A changed share count counts when the earnings per share changed inversely. When
//!   they did not, the count was corrected (thousands stated as units). Where earnings say
//!   nothing (none stated, or cents too few to tell), the change must be a ratio the filing itself
//!   states as a split, or two counts that changed by one simple ratio.
//! - **Lanes.** A first quarter is repeated by the next year's first quarter only, so filings
//!   link up in lanes, and nothing says how the lanes compare. They are joined where that leaves the
//!   fewest changes of basis from one filing to the next, and a link that only adds to them is none.
#![expect(
    clippy::float_arithmetic,
    reason = "ratios of rounded share counts are estimates, read as the split they are near to"
)]

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;

use crate::normalize::Rank;

/// Which average of shares a figure is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Average {
    /// Shares outstanding.
    Basic,
    /// With those that options and the like would add.
    Diluted,
    /// One figure stated for both.
    Both,
}

/// Tags of weighted average share counts.
pub const COUNTS: [(&str, &str, Average); 5] = [
    (
        "us-gaap",
        "WeightedAverageNumberOfSharesOutstandingBasic",
        Average::Basic,
    ),
    (
        "us-gaap",
        "WeightedAverageNumberOfDilutedSharesOutstanding",
        Average::Diluted,
    ),
    (
        "us-gaap",
        "WeightedAverageNumberOfShareOutstandingBasicAndDiluted",
        Average::Both,
    ),
    ("ifrs-full", "WeightedAverageShares", Average::Basic),
    ("ifrs-full", "AdjustedWeightedAverageShares", Average::Diluted),
];

/// Tags of earnings per share.
pub const EARNINGS: [(&str, &str, Average); 5] = [
    ("us-gaap", "EarningsPerShareBasic", Average::Basic),
    ("us-gaap", "EarningsPerShareDiluted", Average::Diluted),
    ("us-gaap", "EarningsPerShareBasicAndDiluted", Average::Both),
    ("ifrs-full", "BasicEarningsLossPerShare", Average::Basic),
    ("ifrs-full", "DilutedEarningsLossPerShare", Average::Diluted),
];

/// Tags of a split's ratio, stated either way round.
pub const RATIOS: [(&str, &str); 2] = [
    ("us-gaap", "StockholdersEquityNoteStockSplitConversionRatio1"),
    ("us-gaap", "StockholdersEquityNoteStockSplitConversionRatio"),
];

/// What a filing states of a period.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stated {
    /// Weighted average shares, above zero.
    pub shares: Option<f64>,
    /// Earnings per share.
    pub earnings: Option<f64>,
}

/// What each filing states, by period and average.
pub type Statements = BTreeMap<(Average, Date, Date), BTreeMap<Rank, Stated>>;

/// Ratios this near are one ratio.
const SAME: f64 = 0.005;
/// The smallest change read as a split: a stock dividend of 2 %.
const LEAST: f64 = 0.0195;
/// Half a cent, and room for how a binary fraction holds it.
const HALF_CENT: f64 = 0.0051;

fn near(a: f64, b: f64, within: f64) -> bool {
    (a / b - 1.0).abs() <= within
}

/// What a share count of each filing is multiplied by, and its per-share figures divided by, to
/// be on the basis of the newest filing. `ratios` are the split ratios the filings state.
#[must_use]
pub fn factors(statements: &Statements, ratios: &[(Rank, f64)]) -> BTreeMap<Rank, f64> {
    let filings: BTreeSet<Rank> = statements.values().flat_map(BTreeMap::keys).copied().collect();
    let mut links = links(statements, ratios);
    links.sort_by_key(|link| {
        (
            std::cmp::Reverse(link.weight),
            link.later.saturating_sub(link.earlier),
            link.earlier,
        )
    });
    let mut lanes = Lanes::joined(&filings, &links);
    // A link that is wrong (a count restated for another reason, or not restated) puts its lane on
    // another basis than its neighbours, back and forth with every filing. One without which the
    // filings change basis at least three times less is taken out. Without a true one they change as
    // often, once less where nothing else shows the split, or twice less where it is of a single
    // filing that stands on an older basis, as an amended report can.
    loop {
        let most = lanes.changes().checked_sub(3);
        let without = (0..links.len()).filter_map(|at| {
            let (before, after) = links.split_at_checked(at)?;
            let lanes = Lanes::joined(&filings, before.iter().chain(after.iter().skip(1)));
            Some((lanes.changes(), at, lanes))
        });
        let best = match most {
            Some(most) => without
                .filter(|(changes, ..)| *changes <= most)
                .min_by_key(|(n, at, _)| (*n, *at)),
            None => None,
        };
        let Some((_, at, mended)) = best else { break };
        links.remove(at);
        lanes = mended;
    }
    let newest = lanes.0.values().next_back().map_or(1.0, |place| place.level);
    lanes
        .0
        .into_iter()
        .map(|(rank, place)| (rank, tidy(newest / place.level)))
        .collect()
}

/// To ten digits: products of ratios such as a third come out whole where they are.
fn tidy(factor: f64) -> f64 {
    format!("{factor:.9e}").parse().unwrap_or(factor)
}

/// How the basis of a later filing compares to an earlier one's, by the periods both state.
struct Link {
    earlier: Rank,
    later: Rank,
    ratio: f64,
    weight: u32,
}

fn links(statements: &Statements, ratios: &[(Rank, f64)]) -> Vec<Link> {
    let mut votes: BTreeMap<(Rank, Rank), Vec<(f64, u32)>> = BTreeMap::new();
    for filings in statements.values() {
        let counted = || {
            filings
                .iter()
                .filter_map(|(&rank, stated)| Some((rank, stated.shares?, stated.earnings)))
        };
        for (before, after) in counted().zip(counted().skip(1)) {
            let stated = |ratio: f64| {
                ratios
                    .iter()
                    .filter(|&&(rank, value)| rank == after.0 && value > 0.0)
                    .any(|&(_, value)| near(ratio, value, 0.01) || near(ratio, 1.0 / value, 0.01))
            };
            if let Some(vote) = vote((before.1, before.2), (after.1, after.2), stated) {
                votes.entry((before.0, after.0)).or_default().push(vote);
            }
        }
    }
    votes
        .into_iter()
        .filter_map(|((earlier, later), votes)| {
            let support = |ratio: f64| {
                let alike = votes.iter().filter(|(other, _)| near(*other, ratio, 0.02));
                alike.map(|(_, weight)| weight).sum::<u32>()
            };
            let mut best: Option<(u32, u32, f64)> = None;
            for &(ratio, weight) in &votes {
                let all = support(ratio);
                if best.is_none_or(|(most, own, _)| (all, weight) > (most, own)) {
                    best = Some((all, weight, ratio));
                }
            }
            let (weight, _, ratio) = best?;
            let total: u32 = votes.iter().map(|(_, weight)| weight).sum();
            (weight >= 2 && weight.saturating_mul(2) > total).then_some(Link {
                earlier,
                later,
                ratio,
                weight,
            })
        })
        .collect()
}

/// What one period's shares and earnings per share, in an earlier and in a later filing, say of the
/// ratio between the two, and how much that weighs: 2 for evidence that stands alone.
fn vote(
    (count, earned): (f64, Option<f64>),
    (recount, reearned): (f64, Option<f64>),
    stated: impl Fn(f64) -> bool,
) -> Option<(f64, u32)> {
    let change = recount / count;
    if near(change, 1.0, LEAST) {
        return Some((1.0, 2));
    }
    if !(0.0002..=500.0).contains(&change) {
        return None;
    }
    let simple = simple_ratio(count, recount);
    let ratio = simple.unwrap_or(change);
    if let (Some(earned), Some(reearned)) = (earned, reearned) {
        let inverse = (reearned - earned / change).abs() <= HALF_CENT + HALF_CENT / change;
        let unchanged = (reearned - earned).abs() <= HALF_CENT;
        match (inverse, unchanged) {
            (true, false) => return Some((ratio, 2)),
            (false, _) => return None,
            (true, true) => {}
        }
    }
    if stated(ratio) {
        Some((ratio, 2))
    } else {
        simple.filter(|r| (0.005..=200.0).contains(r)).map(|r| (r, 1))
    }
}

/// The ratio of whole numbers, or the stock dividend in whole per cent, that a change from `count`
/// to `recount` shares is, within the rounding of both.
fn simple_ratio(count: f64, recount: f64) -> Option<f64> {
    let change = recount / count;
    let rounding = 0.5 * grain(count) / count + 0.5 * grain(recount) / recount;
    let within = (rounding + 0.0005).min(0.01);
    for parts in 1_u8..=10 {
        let parts = f64::from(parts);
        for (value, inverted) in [(change, false), (1.0 / change, true)] {
            let whole = (value * parts).round();
            let plain = parts < 2.0 || whole <= 15.0;
            if whole >= 1.0 && !near(whole, parts, 1e-9) && plain && near(value, whole / parts, within) {
                return Some(if inverted { parts / whole } else { whole / parts });
            }
        }
    }
    let percent = (change * 100.0).round();
    ((102.0..=125.0).contains(&percent) && near(change, percent / 100.0, within)).then_some(percent / 100.0)
}

/// The unit a count is rounded to, by its trailing zeros.
fn grain(count: f64) -> f64 {
    let (mut rest, mut unit) = (count.trunc(), 1.0);
    while rest >= 10.0 && rest % 10.0 < 0.5 {
        rest = (rest / 10.0).round();
        unit *= 10.0;
    }
    unit
}

/// A filing's share basis, as a level that compares within its lane only.
#[derive(Clone, Copy)]
struct Place {
    lane: Rank,
    level: f64,
}

/// The filings in order, each in a lane of its own until joined.
struct Lanes(BTreeMap<Rank, Place>);

impl Lanes {
    /// The filings on one basis as far as `links` say, and their lanes joined where that leaves the
    /// fewest changes.
    fn joined<'a>(filings: &BTreeSet<Rank>, links: impl IntoIterator<Item = &'a Link>) -> Self {
        let alone = |&rank: &Rank| {
            (
                rank,
                Place {
                    lane: rank,
                    level: 1.0,
                },
            )
        };
        let mut lanes = Self(filings.iter().map(alone).collect());
        for link in links {
            lanes.join(link.earlier, link.later, link.ratio);
        }
        while let Some((a, b)) = lanes.bridge() {
            lanes.join(a, b, 1.0);
        }
        lanes
    }

    /// How often the basis changes from one filing to the next.
    fn changes(&self) -> usize {
        let next = self.0.values().skip(1);
        let pairs = self.0.values().zip(next);
        pairs.filter(|(a, b)| !near(a.level, b.level, SAME)).count()
    }

    /// Joins the lanes of two filings so that `b` is `ratio` times the basis of `a`.
    fn join(&mut self, a: Rank, b: Rank, ratio: f64) {
        let (Some(&to), Some(&from)) = (self.0.get(&a), self.0.get(&b)) else {
            return;
        };
        if to.lane == from.lane {
            return;
        }
        let by = to.level * ratio / from.level;
        for place in self.0.values_mut().filter(|place| place.lane == from.lane) {
            place.lane = to.lane;
            place.level *= by;
        }
    }

    /// Two filings next to each other in different lanes: of all pairs of lanes, and ways to
    /// compare the two, the one that leaves the most such neighbours on one basis; then the one
    /// that does so last.
    fn bridge(&self) -> Option<(Rank, Rank)> {
        struct Way {
            lanes: (Rank, Rank),
            step: f64,
            times: u32,
            last: Rank,
            between: (Rank, Rank),
        }
        let mut ways: Vec<Way> = Vec::new();
        for ((&a, x), (&b, y)) in self.0.iter().zip(self.0.iter().skip(1)) {
            if x.lane == y.lane {
                continue;
            }
            let forward = x.lane < y.lane;
            let (lanes, step, between) = if forward {
                ((x.lane, y.lane), x.level / y.level, (a, b))
            } else {
                ((y.lane, x.lane), y.level / x.level, (b, a))
            };
            let known = ways
                .iter_mut()
                .find(|way| way.lanes == lanes && near(way.step, step, SAME));
            if let Some(way) = known {
                way.times = way.times.saturating_add(1);
                way.last = b;
            } else {
                ways.push(Way {
                    lanes,
                    step,
                    times: 1,
                    last: b,
                    between,
                });
            }
        }
        ways.into_iter()
            .max_by_key(|way| (way.times, way.last))
            .map(|way| way.between)
    }
}
