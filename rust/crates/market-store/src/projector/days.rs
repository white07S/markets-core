//! A day's venue and currency breakdowns, kept up to date by the minute bars a batch replaces and
//! writes rather than summed again from every bar of the day.
//!
//! ```text
//! old bars (deleted) ─┐
//!                     ├─ groups whose membership may change ─▶ probe the day's other bars
//! new bars (computed) ┘                                          (between delete and insert)
//! after insert: stored group − old bars + new bars ─▶ venue_day, currency_day
//! ```
//!
//! **Exactness.** The sums are [`DaySums`]: each optional sum carries how many bars give it a
//! value, so it is absent exactly when none of the day's bars does. A group's series are the
//! series with a bar in it that day; a batch changes that only for a series whose touched
//! minutes gained or lost the group, and then whether its other bars of the day are in the
//! group decides. The latest availability can only fall when a bar holding it is replaced by
//! bars that are all older; only then is it read again from the day's bars.
//!
//! **Determinism.** Every row is a function of the day's bars and of the last batch that
//! recomputed a trade minute of that day, not of how it got there: a sum is stored without
//! trailing zeros after the point, and every group row of a day the batch recomputed minutes of
//! carries the batch ([`stamp`]), whether its own sums changed or not. That is what the projector
//! did when it summed whole days again, so rows it wrote then are what a replay writes now
//! (migration 8 trims their sums).

use std::collections::{BTreeMap, BTreeSet};

use market_core::{Currency, Decimal, Mic, Notation, SeriesId, UtcNanos};
use market_engine::bars::{
    self, Counted, CurrencyKey, DAY_NS, DaySums, TradeBar, TradeBarKey, VenueKey, day_of,
};
use postgres::{Row, Transaction};

use super::{ProjectError, count, numeric, plus, rows, stored_time};

/// A minute's trade bar of a series.
#[derive(Debug)]
pub(super) struct MinuteBar {
    pub(super) series: SeriesId,
    pub(super) minute: UtcNanos,
    pub(super) key: TradeBarKey,
    pub(super) bar: TradeBar,
}

/// A row of `venue_day` or `currency_day`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Venue(VenueKey),
    Currency(CurrencyKey),
}

impl Group {
    /// The groups a bar of `key` counts in.
    fn of(key: &TradeBarKey) -> impl Iterator<Item = Self> {
        bars::venue_key(key)
            .map(Self::Venue)
            .into_iter()
            .chain(bars::currency_key(key).map(Self::Currency))
    }

    /// The probe of the day's other bars: unit, notation and, for a venue, the venue.
    fn probe(&self) -> (&str, Option<&'static str>, Option<&str>) {
        match self {
            Self::Venue((mic, unit, notation)) => {
                (unit.code(), notation.map(Notation::code), Some(mic.as_str()))
            }
            Self::Currency((currency, notation)) => (currency.as_str(), notation.map(Notation::code), None),
        }
    }
}

/// What a group holds for a day.
#[derive(Debug, Clone, Default)]
struct Stored {
    sums: DaySums,
    series: u64,
    last_available: Option<UtcNanos>,
}

/// The change a batch makes to one group of one day.
#[derive(Debug, Default)]
struct Change<'b> {
    old: Vec<&'b TradeBar>,
    new: Vec<&'b TradeBar>,
    /// Series that join (+1) or leave (−1) the group.
    series: i64,
}

/// The touched minutes of a day and series, by group: in the old bars, in the new.
type Membership = BTreeMap<(UtcNanos, SeriesId), BTreeMap<Group, (bool, bool)>>;

/// The breakdown changes of a batch, prepared between deleting the old bars and inserting the
/// new: the probes of the day's other bars need the table without both.
pub(super) struct Breakdowns<'b> {
    days: BTreeMap<UtcNanos, BTreeMap<Group, Change<'b>>>,
}

impl<'b> Breakdowns<'b> {
    /// Groups the old and new bars by day and group, and finds the series that join or leave a
    /// group. Call after the old bars are deleted and before the new are inserted.
    pub(super) fn prepare(
        tx: &mut Transaction<'_>,
        old: &'b [MinuteBar],
        new: &'b [MinuteBar],
    ) -> Result<Self, ProjectError> {
        let mut days: BTreeMap<UtcNanos, BTreeMap<Group, Change<'b>>> = BTreeMap::new();
        let mut membership: Membership = BTreeMap::new();
        for (bars, is_new) in [(old, false), (new, true)] {
            for bar in bars {
                let day = day_of(bar.minute);
                for group in Group::of(&bar.key) {
                    let change = days.entry(day).or_default().entry(group.clone()).or_default();
                    let held = membership
                        .entry((day, bar.series))
                        .or_default()
                        .entry(group)
                        .or_default();
                    if is_new {
                        change.new.push(&bar.bar);
                        held.1 = true;
                    } else {
                        change.old.push(&bar.bar);
                        held.0 = true;
                    }
                }
            }
        }
        // A series stays in a group its touched minutes keep, and its membership only changes
        // where they gained or lost it and none of its other bars of the day is in it.
        let probes: Vec<((UtcNanos, SeriesId), &Group, bool)> = membership
            .iter()
            .flat_map(|(at, groups)| {
                groups
                    .iter()
                    .filter(|(_, (old, new))| old != new)
                    .map(|(group, (_, new))| (*at, group, *new))
            })
            .collect();
        let elsewhere = probe(tx, &probes)?;
        for (((day, _), group, joins), kept) in probes.iter().zip(elsewhere) {
            if kept {
                continue;
            }
            let change = days
                .get_mut(day)
                .and_then(|groups| groups.get_mut(*group))
                .ok_or_else(|| stored_error("breakdown group"))?;
            change.series = if *joins {
                change.series.checked_add(1)
            } else {
                change.series.checked_sub(1)
            }
            .ok_or_else(|| stored_error("breakdown series"))?;
        }
        Ok(Self { days })
    }

    /// Writes each changed group of each day: the stored row less the old bars and plus the new,
    /// as of `batch`. Call after the new bars are inserted.
    pub(super) fn apply(self, tx: &mut Transaction<'_>, feed: &str, batch: i64) -> Result<(), ProjectError> {
        for (day, changes) in self.days {
            let mut stored = read(tx, feed, day)?;
            for (group, change) in changes {
                let mut held = stored.remove(&group).unwrap_or_default();
                let previous = held.last_available;
                held.sums.apply(&change.old, &change.new)?;
                held.series = u64::try_from(
                    i64::try_from(held.series)
                        .ok()
                        .and_then(|series| series.checked_add(change.series))
                        .ok_or_else(|| stored_error("breakdown series"))?,
                )
                .map_err(|_| stored_error("breakdown series"))?;
                let added = change.new.iter().map(|bar| bar.last_available).max();
                let lost = change.old.iter().any(|bar| Some(bar.last_available) == previous);
                held.last_available = match (previous, added) {
                    (Some(previous), added) if lost && added.is_none_or(|added| added < previous) => {
                        latest(tx, feed, day, &group)?
                    }
                    (previous, added) => previous.max(added),
                };
                write(tx, feed, batch, day, &group, &held)?;
            }
        }
        Ok(())
    }
}

/// Marks every group row of `feed`'s `days` as changed by `batch`: the days whose trade minutes
/// the batch recomputed.
pub(super) fn stamp(
    tx: &mut Transaction<'_>,
    feed: &str,
    batch: i64,
    days: &BTreeSet<UtcNanos>,
) -> Result<(), ProjectError> {
    let days: Vec<i64> = days.iter().map(|day| day.nanos()).collect();
    for table in ["venue_day", "currency_day"] {
        tx.execute(
            &format!(
                "UPDATE serving_v2.{table} SET batch_id = $3
                  WHERE feed_id = $1::text AND batch_id <> $3
                    AND day IN (SELECT (market.floor_micros(d) AT TIME ZONE 'UTC')::date
                                  FROM unnest($2::bigint[]) AS d)"
            ),
            &[&feed, &days, &batch],
        )?;
    }
    Ok(())
}

fn stored_error(what: &str) -> ProjectError {
    ProjectError::Stored(what.to_owned())
}

/// For each probe, whether the series has another bar of that day in the group. One statement per
/// UTC day, with the day and its series as values, so that TimescaleDB plans only that day's
/// chunk: a day joined from the probes would open every day kept for each of them.
fn probe(
    tx: &mut Transaction<'_>,
    probes: &[((UtcNanos, SeriesId), &Group, bool)],
) -> Result<Vec<bool>, ProjectError> {
    #[derive(Default)]
    struct Columns<'g> {
        number: Vec<i64>,
        series: Vec<i64>,
        unit: Vec<&'g str>,
        notation: Vec<Option<&'static str>>,
        mic: Vec<Option<&'g str>>,
    }
    let mut days: BTreeMap<UtcNanos, Columns<'_>> = BTreeMap::new();
    for (number, ((day, id), group, _)) in (1_i64..).zip(probes) {
        let (unit, notation, mic) = group.probe();
        let c = days.entry(*day).or_default();
        c.number.push(number);
        c.series.push(id.get());
        c.unit.push(unit);
        c.notation.push(notation);
        c.mic.push(mic);
    }
    let mut found: BTreeSet<i64> = BTreeSet::new();
    for (day, c) in days {
        let end = UtcNanos::from_nanos(plus(day, DAY_NS)?);
        let rows = tx.query(
            "SELECT k.n FROM unnest($1::bigint[], $2::bigint[], $3::text[], $4::text[], $5::text[])
                     AS k(n, series, unit, notation, mic)
              WHERE EXISTS (
                  SELECT 1 FROM serving_v2.trade_minute m
                   WHERE m.series_id = k.series AND m.series_id = ANY($2)
                     AND m.minute >= $6 AND m.minute < $7
                     AND m.unit = k.unit AND m.notation IS NOT DISTINCT FROM k.notation::market.notation
                     AND (k.mic IS NULL OR m.execution_mic = k.mic))",
            &[
                &c.number,
                &c.series,
                &c.unit,
                &c.notation,
                &c.mic,
                &stored_time(day)?,
                &stored_time(end)?,
            ],
        )?;
        for row in &rows {
            found.insert(row.try_get(0)?);
        }
    }
    Ok((1_i64..).take(probes.len()).map(|n| found.contains(&n)).collect())
}

/// The columns both breakdown tables share, then the group's own, in the order [`stored`] reads
/// them.
const COLUMNS: &str = "reports, series_count, last_available_ns,
    quantity::text, quantity_bars, priced_quantity::text, priced_quantity_bars,
    price_quantity::text, price_quantity_bars, cash_turnover::text, cash_turnover_bars,
    unit::text, notation::text";

const DAY: &str = "(market.floor_micros($2) AT TIME ZONE 'UTC')::date";

/// The stored groups of `feed`'s `day`.
fn read(
    tx: &mut Transaction<'_>,
    feed: &str,
    day: UtcNanos,
) -> Result<BTreeMap<Group, Stored>, ProjectError> {
    let mut groups = BTreeMap::new();
    for row in tx.query(
        &format!(
            "SELECT {COLUMNS}, mic::text FROM serving_v2.venue_day WHERE feed_id = $1::text AND day = {DAY}"
        ),
        &[&feed, &day.nanos()],
    )? {
        let mic = Mic::parse(&row.try_get::<_, String>(13)?).map_err(|_| stored_error("breakdown MIC"))?;
        let unit = rows::unit(&row.try_get::<_, String>(11)?)?;
        groups.insert(
            Group::Venue((mic, unit, rows::notation(&row, 12)?)),
            stored(&row)?,
        );
    }
    for row in tx.query(
        &format!(
            "SELECT {COLUMNS}, currency::text FROM serving_v2.currency_day WHERE feed_id = $1::text AND day = {DAY}"
        ),
        &[&feed, &day.nanos()],
    )? {
        let currency =
            Currency::parse(&row.try_get::<_, String>(13)?).map_err(|_| stored_error("breakdown currency"))?;
        groups.insert(Group::Currency((currency, rows::notation(&row, 12)?)), stored(&row)?);
    }
    Ok(groups)
}

fn stored(row: &Row) -> Result<Stored, ProjectError> {
    let unsigned = |index: usize| -> Result<u64, ProjectError> {
        u64::try_from(row.try_get::<_, i64>(index)?).map_err(|_| stored_error("breakdown count"))
    };
    let counted = |sum: usize| -> Result<Counted, ProjectError> {
        Ok(Counted {
            sum: rows::decimal(row, sum)?,
            bars: unsigned(sum.saturating_add(1))?,
        })
    };
    Ok(Stored {
        sums: DaySums {
            reports: unsigned(0)?,
            quantity: counted(3)?,
            priced_quantity: counted(5)?,
            price_quantity: counted(7)?,
            cash_turnover: counted(9)?,
        },
        series: unsigned(1)?,
        last_available: row.try_get::<_, Option<i64>>(2)?.map(UtcNanos::from_nanos),
    })
}

/// The table, the group's column and its value.
fn table(group: &Group) -> (&'static str, &'static str, &str) {
    match group {
        Group::Venue((mic, _, _)) => ("venue_day", "mic", mic.as_str()),
        Group::Currency((currency, _)) => ("currency_day", "currency", currency.as_str()),
    }
}

/// The latest availability of the group's bars of `day`, read again after it may have fallen.
fn latest(
    tx: &mut Transaction<'_>,
    feed: &str,
    day: UtcNanos,
    group: &Group,
) -> Result<Option<UtcNanos>, ProjectError> {
    let (unit, notation, mic) = group.probe();
    let row = tx.query_one(
        "SELECT max(m.last_available_ns) FROM serving_v2.trade_minute m
           JOIN ref.event_series e ON e.series_id = m.series_id
          WHERE e.feed_id = $1::text
            AND m.minute >= market.floor_micros($2) AND m.minute < market.floor_micros($3)
            AND m.unit = $4::text AND m.notation IS NOT DISTINCT FROM $5::text::market.notation
            AND ($6::text IS NULL OR m.execution_mic = $6::text)",
        &[&feed, &day.nanos(), &plus(day, DAY_NS)?, &unit, &notation, &mic],
    )?;
    Ok(row.try_get::<_, Option<i64>>(0)?.map(UtcNanos::from_nanos))
}

/// Replaces the group's row of `day`, or removes it when no bar is left.
fn write(
    tx: &mut Transaction<'_>,
    feed: &str,
    batch: i64,
    day: UtcNanos,
    group: &Group,
    held: &Stored,
) -> Result<(), ProjectError> {
    let (table, column, value) = table(group);
    let (unit, notation, _) = group.probe();
    tx.execute(
        &format!(
            "DELETE FROM serving_v2.{table}
              WHERE feed_id = $1::text AND day = {DAY} AND {column} = $3::text
                AND unit = $4::text AND notation IS NOT DISTINCT FROM $5::text::market.notation"
        ),
        &[&feed, &day.nanos(), &value, &unit, &notation],
    )?;
    if held.sums.reports == 0 {
        return Ok(());
    }
    let last_available = held
        .last_available
        .ok_or_else(|| stored_error("breakdown availability"))?;
    let sums = &held.sums;
    let bars = |counted: &Counted| count(counted.bars);
    tx.execute(
        &format!(
            "INSERT INTO serving_v2.{table} (feed_id, batch_id, last_available_ns, pending, quotes, reports,
                 series_count, day, unit, notation, quantity, priced_quantity, price_quantity, cash_turnover,
                 quantity_bars, priced_quantity_bars, price_quantity_bars, cash_turnover_bars, {column})
             VALUES ($1::text, $6, $7, false, 0, $8, $9, {DAY}, $4::text, $5::text::market.notation,
                 $10::numeric, $11::numeric, $12::numeric, $13::numeric, $14, $15, $16, $17, $3::text)"
        ),
        &[
            &feed,
            &day.nanos(),
            &value,
            &unit,
            &notation,
            &batch,
            &last_available.nanos(),
            &count(sums.reports)?,
            &count(held.series)?,
            &numeric(sums.quantity.sum.map(Decimal::normalized)),
            &numeric(sums.priced_quantity.sum.map(Decimal::normalized)),
            &numeric(sums.price_quantity.sum.map(Decimal::normalized)),
            &numeric(sums.cash_turnover.sum.map(Decimal::normalized)),
            &bars(&sums.quantity)?,
            &bars(&sums.priced_quantity)?,
            &bars(&sums.price_quantity)?,
            &bars(&sums.cash_turnover)?,
        ],
    )?;
    Ok(())
}
