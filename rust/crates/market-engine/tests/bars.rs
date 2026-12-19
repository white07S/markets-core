//! Minute bars: exact sums for VWAP, open and close from priced rows in execution order,
//! currencies and notations kept apart, roll-up equal to one bar over the whole interval, the
//! spread integrated over valid quotes, and day breakdowns.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "tests compute expected values on small inputs"
)]

use market_core::{
    BookLevel, Currency, Decimal, DistributedAt, EventTime, FeedId, FileVersionId, IdScheme, KeyFields,
    Lifecycle, LineNumber, Mic, MissingPrice, Notation, Price, PriceUnit, PublishedAt, Quantity, QuoteEvent,
    QuoteFields, SeriesId, SeriesKeyRule, SourceRow, TradeEvent, TradeFields, TradeFlags, TradePrice,
    UtcNanos,
};
use market_engine::bars::{
    DaySums, Effective, MINUTE_NS, QuoteBarKey, QuoteStatus, TradeBar, TradeBarKey, currency_day, measurable,
    minute_of, quote_bars, trade_bars, venue_day,
};
use proptest::prelude::*;

const T0: i64 = 1_767_607_200_000_000_000;

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn source(line: u32) -> SourceRow {
    SourceRow {
        file_version: FileVersionId::new(1).unwrap(),
        line: LineNumber::new(line).unwrap(),
    }
}

/// A report executed at `executed` ns after T0 and published a second later.
fn trade(
    line: u32,
    executed: i64,
    price: Option<&str>,
    quantity: &str,
    currency: &str,
    notation: Notation,
) -> TradeEvent {
    let feed = FeedId::parse("example").unwrap();
    let key = KeyFields {
        source_venue: "",
        book: "",
        scheme: IdScheme::Isin,
        instrument: "QZ4417020139",
        mic: "ZXAA",
        currency,
        notation: None,
    };
    let unit = PriceUnit::Currency(Currency::parse(currency).unwrap());
    TradeEvent::new(TradeFields {
        source: source(line),
        series: SeriesKeyRule::InstrumentMicCurrency.key(&feed, &key).unwrap(),
        instrument: None,
        lifecycle: Lifecycle::New,
        executed: Some(EventTime::new(UtcNanos::from_nanos(T0 + executed))),
        published: Some(PublishedAt::new(UtcNanos::from_nanos(
            T0 + executed + 1_000_000_000,
        ))),
        distributed: None,
        sequence: None,
        price: match price {
            Some(value) => TradePrice::Reported(Price {
                value: dec(value),
                notation: Some(notation),
                unit,
            }),
            None => TradePrice::Missing(MissingPrice {
                reason: None,
                notation: Some(notation),
                unit,
            }),
        },
        quantity: Some(Quantity::new(dec(quantity)).unwrap()),
        notional: None,
        execution_venue: None,
        transaction_id: None,
        flags: TradeFlags::default(),
        line_digest: None,
    })
    .unwrap()
}

fn effective(trades: &[TradeEvent]) -> Vec<Effective<'_>> {
    trades
        .iter()
        .map(|report| Effective {
            report,
            available: UtcNanos::from_nanos(T0 + 900_000_000_000),
        })
        .collect()
}

fn key(currency: &str, notation: Notation) -> TradeBarKey {
    TradeBarKey {
        unit: PriceUnit::Currency(Currency::parse(currency).unwrap()),
        notation: Some(notation),
        venue: Some(Mic::parse("ZXAA").unwrap()),
    }
}

#[test]
fn a_trade_minute() {
    let m = Notation::Monetary;
    // Out of order on input; the open is the earliest execution, not the first line.
    let trades = [
        trade(1, 30_000_000_000, Some("10.5"), "100", "EUR", m),
        trade(2, 10_000_000_000, Some("10.0"), "200", "EUR", m),
        trade(3, 20_000_000_000, None, "50", "EUR", m),
        trade(4, 40_000_000_000, Some("99"), "1", "EUR", Notation::Percentage),
        trade(5, 50_000_000_000, Some("11"), "7", "GBP", m),
    ];
    let bars = trade_bars(UtcNanos::from_nanos(T0), &effective(&trades)).unwrap();
    assert_eq!(bars.len(), 3);
    let eur = &bars[&key("EUR", m)];
    assert_eq!(eur.reports, 3);
    assert_eq!(eur.first, UtcNanos::from_nanos(T0 + 10_000_000_000));
    let prices = eur.prices.unwrap();
    assert_eq!((prices.open, prices.close), (dec("10.0"), dec("10.5")));
    assert_eq!((prices.high, prices.low), (dec("10.5"), dec("10.0")));
    assert_eq!(eur.quantity, Some(dec("350")));
    assert_eq!(eur.priced_quantity, Some(dec("300")));
    assert_eq!(eur.price_quantity, Some(dec("3050.0")));
    assert_eq!(eur.cash_turnover, Some(dec("3050.0")));
    // A percentage price times a quantity is not cash.
    let perc = &bars[&key("EUR", Notation::Percentage)];
    assert_eq!((perc.price_quantity, perc.cash_turnover), (Some(dec("99")), None));
    assert_eq!(bars[&key("GBP", m)].price_quantity, Some(dec("77")));
    // A report outside the minute is refused, not moved.
    assert!(trade_bars(UtcNanos::from_nanos(T0 + MINUTE_NS), &effective(&trades)).is_err());
}

proptest! {
    /// Minutes rolled up equal one pass over every report of the interval, in execution order.
    #[test]
    fn minutes_roll_up_to_any_interval(
        rows in proptest::collection::vec((0_i64..180, 1_i64..2_000, 1_i64..1_000, any::<bool>()), 1..40),
    ) {
        let trades: Vec<TradeEvent> = rows
            .iter()
            .enumerate()
            .map(|(line, &(second, cents, quantity, priced))| {
                let price = format!("{}.{:02}", cents / 100, cents % 100);
                trade(
                    u32::try_from(line).unwrap() + 1,
                    second * 1_000_000_000,
                    priced.then_some(price.as_str()),
                    &quantity.to_string(),
                    "EUR",
                    Notation::Monetary,
                )
            })
            .collect();
        let all = effective(&trades);
        let mut rolled: Option<TradeBar> = None;
        for minute in 0..3 {
            let start = UtcNanos::from_nanos(T0 + minute * MINUTE_NS);
            let inside: Vec<Effective<'_>> = all
                .iter()
                .copied()
                .filter(|t| minute_of(t.report.fields().executed.unwrap().utc()) == start)
                .collect();
            for bar in trade_bars(start, &inside).unwrap().values() {
                rolled = Some(match rolled { Some(sum) => sum.merge(bar).unwrap(), None => *bar });
            }
        }
        let rolled = rolled.unwrap();
        // The model: sort by (execution time, line) and fold.
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by_key(|&i| (rows[i].0, i));
        let priced: Vec<usize> = order.iter().copied().filter(|&i| rows[i].3).collect();
        prop_assert_eq!(rolled.reports, rows.len() as u64);
        let total: i64 = rows.iter().map(|r| r.2).sum();
        prop_assert_eq!(rolled.quantity, Some(Decimal::from_parts(i128::from(total), 0).unwrap()));
        let numerator: i64 = priced.iter().map(|&i| rows[i].1 * rows[i].2).sum();
        let denominator: i64 = priced.iter().map(|&i| rows[i].2).sum();
        let cents = |v: i64| Decimal::from_parts(i128::from(v), 2).unwrap();
        if priced.is_empty() {
            prop_assert!(rolled.prices.is_none() && rolled.price_quantity.is_none());
        } else {
            let prices = rolled.prices.unwrap();
            prop_assert_eq!(prices.open, cents(rows[priced[0]].1));
            prop_assert_eq!(prices.close, cents(rows[*priced.last().unwrap()].1));
            prop_assert_eq!(prices.high, cents(priced.iter().map(|&i| rows[i].1).max().unwrap()));
            prop_assert_eq!(prices.low, cents(priced.iter().map(|&i| rows[i].1).min().unwrap()));
            prop_assert_eq!(rolled.price_quantity, Some(cents(numerator)));
            prop_assert_eq!(rolled.priced_quantity, Some(Decimal::from_parts(i128::from(denominator), 0).unwrap()));
        }
    }
}

fn level(price: &str) -> BookLevel {
    BookLevel {
        price: Price {
            value: dec(price),
            notation: None,
            unit: PriceUnit::BookUnit,
        },
        size: Quantity::new(dec("5")).unwrap(),
    }
}

fn quote(line: u32, at_seconds: i64, bid: Option<&str>, offer: Option<&str>) -> QuoteEvent {
    let feed = FeedId::parse("example").unwrap();
    let key = KeyFields {
        source_venue: "1",
        book: "42",
        scheme: IdScheme::Isin,
        instrument: "",
        mic: "",
        currency: "",
        notation: None,
    };
    QuoteEvent::new(QuoteFields {
        source: source(line),
        series: SeriesKeyRule::VenueBook.key(&feed, &key).unwrap(),
        instrument: None,
        distributed: DistributedAt::new(UtcNanos::from_nanos(T0 + at_seconds * 1_000_000_000)),
        sequence: None,
        bid: bid.map(level),
        offer: offer.map(level),
    })
    .unwrap()
}

#[test]
fn a_quote_minute() {
    let quotes = [
        quote(1, 10, Some("10.0"), Some("10.2")),
        // Crossed: not valid, holds 10 s.
        quote(2, 20, Some("10.3"), Some("10.1")),
        quote(3, 30, Some("10.0"), None),
        quote(4, 45, Some("10.1"), Some("10.2")),
    ];
    let refs: Vec<&QuoteEvent> = quotes.iter().rev().collect();
    let bars = quote_bars(UtcNanos::from_nanos(T0), &refs).unwrap();
    let bar = &bars[&QuoteBarKey {
        unit: Some(PriceUnit::BookUnit),
        notation: None,
    }];
    assert_eq!(bar.updates, 4);
    // 0.2 for 10 s, then 0.1 for the 15 s left in the minute.
    assert_eq!(bar.valid_ns, 25_000_000_000);
    assert_eq!(bar.spread_time, Some(dec("3500000000")));
    let mids = bar.mids.unwrap();
    assert_eq!((mids.open, mids.close), (dec("10.1"), dec("10.15")));
    assert_eq!(bar.bid, Some(level("10.1")));
    assert_eq!(QuoteStatus::of(&quotes[1]), QuoteStatus::Crossed);
    assert_eq!(QuoteStatus::of(&quotes[2]), QuoteStatus::BidOnly);
    assert_eq!(QuoteStatus::of(&quote(5, 50, None, None)), QuoteStatus::Empty);
}

/// A quote whose spread, or its spread over the time it holds, needs more than 28 digits is left
/// out of the minute's bar, as if it was not published; its status is still decided. A crossed
/// quote with the same sides needs no arithmetic and counts.
#[test]
fn a_quote_too_wide_to_measure_is_left_out() {
    let tiny = "0.000000000000000000000000001";
    // 100 − 10^-27 needs 29 digits.
    let wide = quote(2, 20, Some(tiny), Some("100"));
    // 0.999999999999999999 × 59 999 999 999 ns needs 29 digits.
    let long = quote(3, 30, Some("1"), Some("1.999999999999999999"));
    let crossed = quote(4, 50, Some("100"), Some(tiny));
    assert!(!measurable(&wide));
    assert!(!measurable(&long));
    assert!(measurable(&crossed));
    assert!(measurable(&quote(5, 0, Some("10.0"), Some("10.2"))));
    assert_eq!(QuoteStatus::of(&wide), QuoteStatus::TwoSided);
    assert_eq!(QuoteStatus::of(&crossed), QuoteStatus::Crossed);

    let quotes = [
        quote(1, 10, Some("10.0"), Some("10.2")),
        wide,
        long,
        quote(4, 40, Some("10.1"), Some("10.2")),
    ];
    let refs: Vec<&QuoteEvent> = quotes.iter().collect();
    let bars = quote_bars(UtcNanos::from_nanos(T0), &refs).unwrap();
    let bar = &bars[&QuoteBarKey {
        unit: Some(PriceUnit::BookUnit),
        notation: None,
    }];
    // The first quote holds until the last: 0.2 for 30 s, then 0.1 for 20 s.
    assert_eq!(bar.updates, 2);
    assert_eq!(bar.valid_ns, 50_000_000_000);
    assert_eq!(bar.spread_time, Some(dec("8000000000")));
    // Alone in its minute, the wide quote leaves no bar.
    assert!(
        quote_bars(UtcNanos::from_nanos(T0), &[&quotes[1]])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn day_breakdowns() {
    let m = Notation::Monetary;
    let a = [trade(1, 0, Some("2"), "10", "EUR", m)];
    let b = [
        trade(2, MINUTE_NS, Some("3"), "10", "EUR", m),
        trade(3, MINUTE_NS, Some("1"), "1", "GBP", m),
    ];
    let bars_a = trade_bars(UtcNanos::from_nanos(T0), &effective(&a)).unwrap();
    let bars_b = trade_bars(UtcNanos::from_nanos(T0 + MINUTE_NS), &effective(&b)).unwrap();
    let series = |id| SeriesId::new(id).unwrap();
    let mut day = Vec::new();
    for (k, bar) in &bars_a {
        day.push((series(1), k, bar));
    }
    for (k, bar) in &bars_b {
        day.push((series(2), k, bar));
    }
    let venues = venue_day(&day).unwrap();
    let eur_venue = &venues[&(
        Mic::parse("ZXAA").unwrap(),
        PriceUnit::Currency(Currency::parse("EUR").unwrap()),
        Some(m),
    )];
    assert_eq!((eur_venue.reports, eur_venue.series), (2, 2));
    assert_eq!(eur_venue.price_quantity, Some(dec("50")));
    let currencies = currency_day(&day).unwrap();
    assert_eq!(currencies.len(), 2);
    assert_eq!(currencies[&(Currency::parse("GBP").unwrap(), Some(m))].series, 1);
}

/// An optional amount of any sign, with up to 28 significant digits and up to 28 after the point.
fn amount() -> impl Strategy<Value = Option<Decimal>> {
    let largest = 9_999_999_999_999_999_999_999_999_999_i128;
    // Mostly a few digits, sometimes nearly all 28, so partial sums cross the limit.
    let digits = prop_oneof![8 => 1_u32..=8, 1 => 24_u32..=28];
    proptest::option::of((-largest..=largest, 0_u8..=28, digits)).prop_map(|parts| {
        parts.map(|(mantissa, scale, digits)| {
            // Keep `digits` significant digits, so small and large values both occur.
            let mantissa = mantissa % 10_i128.pow(digits);
            Decimal::from_parts(mantissa, scale).unwrap()
        })
    })
}

fn bar() -> impl Strategy<Value = TradeBar> {
    (1_u64..5, amount(), amount(), amount(), amount()).prop_map(
        |(reports, quantity, priced_quantity, price_quantity, cash_turnover)| TradeBar {
            first: UtcNanos::from_nanos(T0),
            last: UtcNanos::from_nanos(T0),
            reports,
            prices: None,
            quantity,
            priced_quantity,
            price_quantity,
            cash_turnover,
            last_available: UtcNanos::from_nanos(T0),
        },
    )
}

/// The sums' values and presence, apart from the scale they were written with.
fn values(sums: &DaySums) -> [(Option<Decimal>, u64); 4] {
    [
        sums.quantity,
        sums.priced_quantity,
        sums.price_quantity,
        sums.cash_turnover,
    ]
    .map(|counted| (counted.sum.map(Decimal::normalized), counted.bars))
}

proptest! {
    /// Taking bars out of a day's sums leaves what adding only the others gives: the same
    /// reports, the same values, and a sum absent exactly when no remaining bar gives one. It
    /// fails only when the bars kept do not fit either, whatever the partial sums would need.
    #[test]
    fn day_sums_take_bars_out_exactly(
        bars in proptest::collection::vec((bar(), any::<bool>()), 0..30),
    ) {
        let all: Vec<&TradeBar> = bars.iter().map(|(bar, _)| bar).collect();
        let removed: Vec<&TradeBar> = bars.iter().filter(|(_, keep)| !keep).map(|(bar, _)| bar).collect();
        let kept_bars: Vec<&TradeBar> = bars.iter().filter(|(_, keep)| *keep).map(|(bar, _)| bar).collect();
        let mut delta = DaySums::default();
        if delta.apply(&[], &all).is_err() {
            // All the bars together do not fit: there is nothing to take out of.
            return Ok(());
        }
        let mut kept = DaySums::default();
        let kept_fits = kept.apply(&[], &kept_bars);
        let taken_out = delta.apply(&removed, &[]);
        prop_assert_eq!(kept_fits.is_ok(), taken_out.is_ok());
        if taken_out.is_ok() {
            prop_assert_eq!(delta.reports, kept.reports);
            prop_assert_eq!(values(&delta), values(&kept));
        }
    }
}

fn quantity_bar(quantity: &str) -> TradeBar {
    TradeBar {
        first: UtcNanos::from_nanos(T0),
        last: UtcNanos::from_nanos(T0),
        reports: 1,
        prices: None,
        quantity: Some(dec(quantity)),
        priced_quantity: None,
        price_quantity: None,
        cash_turnover: None,
        last_available: UtcNanos::from_nanos(T0),
    }
}

/// Bars of 0.1, 0.9 and 10^27 sum to a value that fits, and so does 10^27 alone, but taking 0.1
/// out first, one bar at a time, would need 29 digits: the change is applied as one.
#[test]
fn day_sums_take_out_bars_whose_partial_sums_would_not_fit() {
    let bars = [
        quantity_bar("0.1"),
        quantity_bar("0.9"),
        quantity_bar("1000000000000000000000000000"),
    ];
    let [small, other, big] = &bars;
    let mut sums = DaySums::default();
    sums.apply(&[], &[small, other, big]).unwrap();
    assert_eq!(sums.quantity.sum, Some(dec("1000000000000000000000000001")));
    // One bar at a time, the first step does not fit.
    assert!(sums.quantity.sum.unwrap().checked_sub(dec("0.1")).is_err());
    sums.apply(&[small, other], &[]).unwrap();
    assert_eq!(sums.quantity.sum, Some(dec("1000000000000000000000000000")));
    assert_eq!((sums.reports, sums.quantity.bars), (1, 1));
}

/// A bar that was never added cannot be taken out.
#[test]
fn day_sums_refuse_a_bar_never_added() {
    assert!(DaySums::default().apply(&[&quantity_bar("1")], &[]).is_err());
}
