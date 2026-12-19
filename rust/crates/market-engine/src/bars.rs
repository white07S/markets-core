//! Minute bars of trades and quotes, their roll-up to longer intervals, and day breakdowns.
//!
//! Every figure is exact: sums of decimals with checked arithmetic, never a float. A bar keeps
//! the sums a longer bar needs (quantities, Σ price × quantity, first and last priced times), so
//! [`TradeBar::merge`] rolls minutes up to any interval and VWAP is
//! `price_quantity / priced_quantity` over any of them.
//!
//! **Trades** count only effective reports (see [`crate::lifecycle`]), in the minute of their
//! execution time, or of their publication time when the report gives no execution time
//! ([`bar_time`]). A bar is per series, price unit (the currency as reported), notation and venue
//! of execution, so currencies and notations never mix. A report without a price counts in
//! `reports` and `quantity` only.
//!
//! **Quotes** are bucketed by distribution time. The mid is `(bid + offer) / 2` of a valid quote:
//! both sides, the same unit and notation, and the offer not below the bid. A quote holds until
//! the series' next quote or the end of the minute; the spread is integrated over the time valid
//! quotes hold. Nothing is carried in from before the minute, since without a session calendar a
//! gap or a closure cannot be told from a quiet book. A quote whose spread or mid needs more than
//! 28 digits cannot be measured exactly; it is left out of the bars ([`measurable`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use market_core::{
    BookLevel, Currency, Decimal, DecimalError, DecimalSum, Mic, Notation, PriceUnit, QuoteEvent, SeriesId,
    SeriesKey, TradeEvent, TradePrice, UtcNanos,
};

/// Nanoseconds in a minute.
pub const MINUTE_NS: i64 = 60_000_000_000;

/// Nanoseconds in a day.
pub const DAY_NS: i64 = 86_400_000_000_000;

/// Why a bar could not be computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarError {
    /// An exact sum or product needs more than 28 digits.
    Decimal(DecimalError),
    /// A count does not fit.
    Count,
    /// An event lies outside the minute it was given for.
    OutsideMinute,
}

impl From<DecimalError> for BarError {
    fn from(error: DecimalError) -> Self {
        Self::Decimal(error)
    }
}

impl fmt::Display for BarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decimal(error) => write!(f, "bar arithmetic: {error}"),
            Self::Count => f.write_str("a bar count overflowed"),
            Self::OutsideMinute => f.write_str("an event lies outside its bar's minute"),
        }
    }
}

impl std::error::Error for BarError {}

/// The start of the UTC minute holding `at`.
#[must_use]
pub const fn minute_of(at: UtcNanos) -> UtcNanos {
    UtcNanos::from_nanos(at.nanos().div_euclid(MINUTE_NS).saturating_mul(MINUTE_NS))
}

/// The start of the UTC day holding `at`.
#[must_use]
pub const fn day_of(at: UtcNanos) -> UtcNanos {
    UtcNanos::from_nanos(at.nanos().div_euclid(DAY_NS).saturating_mul(DAY_NS))
}

/// When a report counts in the effective view: its execution time, else its publication time.
#[must_use]
pub fn bar_time(report: &TradeEvent) -> UtcNanos {
    report
        .fields()
        .executed
        .map_or_else(|| report.ordering_key().at, |executed| executed.utc())
}

/// The first, highest, lowest and last price of a bar, with the times of the first and last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// When the first price was observed.
    pub first: UtcNanos,
    /// When the last price was observed.
    pub last: UtcNanos,
    /// The first price.
    pub open: Decimal,
    /// The highest price.
    pub high: Decimal,
    /// The lowest price.
    pub low: Decimal,
    /// The last price.
    pub close: Decimal,
}

impl Range {
    const fn at(at: UtcNanos, price: Decimal) -> Self {
        Self {
            first: at,
            last: at,
            open: price,
            high: price,
            low: price,
            close: price,
        }
    }

    /// The range after a later price, in time order.
    fn then(self, at: UtcNanos, price: Decimal) -> Self {
        Self {
            last: at,
            high: self.high.max(price),
            low: self.low.min(price),
            close: price,
            ..self
        }
    }

    /// Both ranges as one: the open of the earlier, the close of the later. On equal times
    /// `self` counts as earlier, so merging in time order keeps the order within an instant.
    fn merge(self, other: Self) -> Self {
        let (open, first) = if other.first < self.first {
            (other.open, other.first)
        } else {
            (self.open, self.first)
        };
        let (close, last) = if other.last >= self.last {
            (other.close, other.last)
        } else {
            (self.close, self.last)
        };
        Self {
            first,
            last,
            open,
            high: self.high.max(other.high),
            low: self.low.min(other.low),
            close,
        }
    }
}

fn merge_range(a: Option<Range>, b: Option<Range>) -> Option<Range> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.merge(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

fn add(sum: Option<Decimal>, value: Option<Decimal>) -> Result<Option<Decimal>, BarError> {
    Ok(match (sum, value) {
        (Some(sum), Some(value)) => Some(sum.checked_add(value)?),
        (sum, None) => sum,
        (None, value) => value,
    })
}

fn count(a: u64, b: u64) -> Result<u64, BarError> {
    a.checked_add(b).ok_or(BarError::Count)
}

/// What separates trade bars of one series: they never mix.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TradeBarKey {
    /// The price unit as reported (a currency, or not reported).
    pub unit: PriceUnit,
    /// The price notation, if reported.
    pub notation: Option<Notation>,
    /// The venue of execution: the report's, else the MIC of an instrument-keyed series.
    pub venue: Option<Mic>,
}

impl TradeBarKey {
    /// The key a report counts under.
    #[must_use]
    pub fn of(report: &TradeEvent) -> Self {
        let fields = report.fields();
        let venue = fields.execution_venue.clone().or_else(|| match &fields.series {
            SeriesKey::InstrumentMicCurrency { mic, .. } => Some(mic.clone()),
            SeriesKey::VenueBook { .. } => None,
        });
        Self {
            unit: fields.price.unit().clone(),
            notation: fields.price.notation(),
            venue,
        }
    }
}

/// Effective trades of one key over an interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TradeBar {
    /// The first report's bar time.
    pub first: UtcNanos,
    /// The last report's bar time.
    pub last: UtcNanos,
    /// Effective reports.
    pub reports: u64,
    /// Prices of the priced reports, in time order.
    pub prices: Option<Range>,
    /// Σ quantity over the reports that state one.
    pub quantity: Option<Decimal>,
    /// Σ quantity over priced reports that state one: VWAP's denominator.
    pub priced_quantity: Option<Decimal>,
    /// Σ price × quantity over the same reports: VWAP's numerator.
    pub price_quantity: Option<Decimal>,
    /// Σ price × quantity where the notation is monetary (`MONE`), so the product is cash in
    /// the price's currency; absent for other notations, where it would need a nominal.
    pub cash_turnover: Option<Decimal>,
    /// The latest time any of its reports became available.
    pub last_available: UtcNanos,
}

impl TradeBar {
    fn one(
        key: &TradeBarKey,
        at: UtcNanos,
        report: &TradeEvent,
        available: UtcNanos,
    ) -> Result<Self, BarError> {
        let fields = report.fields();
        let quantity = fields.quantity.map(|quantity| quantity.value());
        let (prices, priced_quantity, price_quantity) = match &fields.price {
            TradePrice::Reported(price) => {
                let product = quantity.map(|q| price.value.checked_mul(q)).transpose()?;
                (Some(Range::at(at, price.value)), quantity, product)
            }
            TradePrice::Missing(_) => (None, None, None),
        };
        Ok(Self {
            first: at,
            last: at,
            reports: 1,
            prices,
            quantity,
            priced_quantity,
            price_quantity,
            cash_turnover: if key.notation == Some(Notation::Monetary) {
                price_quantity
            } else {
                None
            },
            last_available: available,
        })
    }

    /// Both bars as one, for the same key over adjacent or overlapping intervals: a roll-up of
    /// minutes to any longer bar. `self` is taken as the earlier: on equal times its open and
    /// `other`'s close win.
    ///
    /// # Errors
    /// [`BarError::Decimal`] or [`BarError::Count`] when a sum does not fit.
    pub fn merge(&self, other: &Self) -> Result<Self, BarError> {
        Ok(Self {
            first: self.first.min(other.first),
            last: self.last.max(other.last),
            reports: count(self.reports, other.reports)?,
            prices: merge_range(self.prices, other.prices),
            quantity: add(self.quantity, other.quantity)?,
            priced_quantity: add(self.priced_quantity, other.priced_quantity)?,
            price_quantity: add(self.price_quantity, other.price_quantity)?,
            cash_turnover: add(self.cash_turnover, other.cash_turnover)?,
            last_available: self.last_available.max(other.last_available),
        })
    }
}

/// An effective report and when its file became available.
#[derive(Debug, Clone, Copy)]
pub struct Effective<'a> {
    /// The report.
    pub report: &'a TradeEvent,
    /// When its file version became available.
    pub available: UtcNanos,
}

/// The trade bars of one series in the minute starting at `minute`, one per key.
///
/// # Errors
/// [`BarError::OutsideMinute`] when a report's [`bar_time`] is outside the minute; a sum that
/// does not fit.
pub fn trade_bars(
    minute: UtcNanos,
    trades: &[Effective<'_>],
) -> Result<BTreeMap<TradeBarKey, TradeBar>, BarError> {
    let mut sorted: Vec<(UtcNanos, &Effective<'_>)> =
        trades.iter().map(|t| (bar_time(t.report), t)).collect();
    sorted.sort_by_key(|(at, trade)| (*at, trade.report.ordering_key()));
    let mut bars: BTreeMap<TradeBarKey, TradeBar> = BTreeMap::new();
    for (at, trade) in sorted {
        if minute_of(at) != minute {
            return Err(BarError::OutsideMinute);
        }
        let key = TradeBarKey::of(trade.report);
        let one = TradeBar::one(&key, at, trade.report, trade.available)?;
        let bar = match bars.get(&key) {
            Some(bar) => bar.merge(&one)?,
            None => one,
        };
        bars.insert(key, bar);
    }
    Ok(bars)
}

/// What separates quote bars of one series: the unit and notation of the quote's sides (the
/// bid's when it has one).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QuoteBarKey {
    /// The unit, absent when the quote has no side.
    pub unit: Option<PriceUnit>,
    /// The notation, if any.
    pub notation: Option<Notation>,
}

impl QuoteBarKey {
    /// The key a quote counts under.
    #[must_use]
    pub fn of(quote: &QuoteEvent) -> Self {
        let fields = quote.fields();
        let side = fields.bid.as_ref().or(fields.offer.as_ref());
        Self {
            unit: side.map(|level| level.price.unit.clone()),
            notation: side.and_then(|level| level.price.notation),
        }
    }
}

/// What the latest quote of a series shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QuoteStatus {
    /// A bid and an offer, the offer not below the bid.
    TwoSided,
    /// A bid and an offer, the offer below the bid, or the two in different units.
    Crossed,
    /// A bid only.
    BidOnly,
    /// An offer only.
    OfferOnly,
    /// No order on either side.
    Empty,
}

impl QuoteStatus {
    /// The status of a quote, decided by comparing its sides: no arithmetic, so a quote whose
    /// spread does not fit in 28 digits still has one.
    #[must_use]
    pub fn of(quote: &QuoteEvent) -> Self {
        let fields = quote.fields();
        match (&fields.bid, &fields.offer) {
            (Some(bid), Some(offer)) => {
                if comparable(bid, offer) {
                    Self::TwoSided
                } else {
                    Self::Crossed
                }
            }
            (Some(_), None) => Self::BidOnly,
            (None, Some(_)) => Self::OfferOnly,
            (None, None) => Self::Empty,
        }
    }

    /// The stored code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::TwoSided => "two_sided",
            Self::Crossed => "crossed",
            Self::BidOnly => "bid_only",
            Self::OfferOnly => "offer_only",
            Self::Empty => "empty",
        }
    }
}

/// Whether two sides make a valid quote: same unit and notation, offer not below bid.
fn comparable(bid: &BookLevel, offer: &BookLevel) -> bool {
    bid.price.unit == offer.price.unit
        && bid.price.notation == offer.price.notation
        && offer.price.value >= bid.price.value
}

/// The spread of a valid quote, `None` for any other. A spread that does not fit is an error,
/// never taken for a crossed quote.
fn spread(bid: &BookLevel, offer: &BookLevel) -> Result<Option<Decimal>, BarError> {
    if !comparable(bid, offer) {
        return Ok(None);
    }
    Ok(Some(offer.price.value.checked_sub(bid.price.value)?))
}

/// The mid of two sides, `(bid + offer) / 2`.
fn mid(bid: &BookLevel, offer: &BookLevel) -> Result<Decimal, BarError> {
    Ok(bid
        .price
        .value
        .checked_add(offer.price.value)?
        .checked_mul(Decimal::from_parts(5, 1)?)?)
}

/// Whether the figures a quote adds to a bar fit in 28 digits, exactly as [`quote_bars`] computes
/// them. A quote without two comparable sides adds none and always fits. A valid one fits when
/// its spread, its mid, and its spread times any time it can hold within a minute (up to
/// [`MINUTE_NS`]) do. For the last, two products bound all: below a minute, the time with the
/// most digits (`MINUTE_NS - 1`, ending in 9, so the product keeps every digit after the point
/// the spread has), and a whole minute.
///
/// A quote that does not fit is left out of the quote bars: the bar is as if it was not
/// published. It remains a quote as published, and its [`QuoteStatus`] is decided by comparison.
#[must_use]
pub fn measurable(quote: &QuoteEvent) -> bool {
    let fields = quote.fields();
    let (Some(bid), Some(offer)) = (&fields.bid, &fields.offer) else {
        return true;
    };
    let fits = || -> Result<(), BarError> {
        if let Some(spread) = spread(bid, offer)? {
            mid(bid, offer)?;
            for held in [59_999_999_999, MINUTE_NS] {
                spread.checked_mul(Decimal::from_parts(i128::from(held), 0)?)?;
            }
        }
        Ok(())
    };
    fits().is_ok()
}

/// Quotes of one key over an interval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteBar {
    /// The first quote's distribution time.
    pub first: UtcNanos,
    /// The last quote's distribution time.
    pub last: UtcNanos,
    /// Quotes.
    pub updates: u64,
    /// Mids of the valid quotes, in order.
    pub mids: Option<Range>,
    /// The bid of the last quote.
    pub bid: Option<BookLevel>,
    /// The offer of the last quote.
    pub offer: Option<BookLevel>,
    /// Σ spread × nanoseconds over the time valid quotes held.
    pub spread_time: Option<Decimal>,
    /// Nanoseconds valid quotes held.
    pub valid_ns: i64,
}

/// The quote bars of one series in the minute starting at `minute`, one per key. Quotes that are
/// not [`measurable`] are left out.
///
/// # Errors
/// [`BarError::OutsideMinute`] when a quote is outside the minute; a sum of the minute's spread
/// times that does not fit in 28 digits (each fits, but their scales differ too much).
pub fn quote_bars(
    minute: UtcNanos,
    quotes: &[&QuoteEvent],
) -> Result<BTreeMap<QuoteBarKey, QuoteBar>, BarError> {
    let mut sorted: Vec<&QuoteEvent> = quotes.iter().copied().filter(|quote| measurable(quote)).collect();
    sorted.sort_by_key(|quote| quote.ordering_key());
    let end = minute
        .nanos()
        .checked_add(MINUTE_NS)
        .ok_or(BarError::OutsideMinute)?;
    let mut bars: BTreeMap<QuoteBarKey, QuoteBar> = BTreeMap::new();
    for (index, quote) in sorted.iter().enumerate() {
        let at = quote.ordering_key().at;
        if minute_of(at) != minute {
            return Err(BarError::OutsideMinute);
        }
        let until = sorted
            .get(index.saturating_add(1))
            .map_or(end, |next| next.ordering_key().at.nanos());
        let held = until.checked_sub(at.nanos()).ok_or(BarError::OutsideMinute)?;
        let fields = quote.fields();
        let valid = match (&fields.bid, &fields.offer) {
            (Some(bid), Some(offer)) => spread(bid, offer)?.map(|spread| (bid, offer, spread)),
            (Some(_) | None, None) | (None, Some(_)) => None,
        };
        let (mid, spread_time, valid_ns) = match valid {
            Some((bid, offer, spread)) => {
                let mid = mid(bid, offer)?;
                let time = spread.checked_mul(Decimal::from_parts(i128::from(held), 0)?)?;
                (Some(Range::at(at, mid)), Some(time), held)
            }
            None => (None, None, 0),
        };
        let key = QuoteBarKey::of(quote);
        let bar = match bars.remove(&key) {
            Some(bar) => QuoteBar {
                first: bar.first,
                last: at,
                updates: count(bar.updates, 1)?,
                mids: match (bar.mids, mid) {
                    (Some(range), Some(mid)) => Some(range.then(at, mid.close)),
                    (range, None) => range,
                    (None, mid) => mid,
                },
                bid: fields.bid.clone(),
                offer: fields.offer.clone(),
                spread_time: add(bar.spread_time, spread_time)?,
                valid_ns: bar.valid_ns.checked_add(valid_ns).ok_or(BarError::Count)?,
            },
            None => QuoteBar {
                first: at,
                last: at,
                updates: 1,
                mids: mid,
                bid: fields.bid.clone(),
                offer: fields.offer.clone(),
                spread_time,
                valid_ns,
            },
        };
        bars.insert(key, bar);
    }
    Ok(bars)
}

/// The effective trades of a day for one venue or currency, summed from minute bars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breakdown {
    /// Effective reports.
    pub reports: u64,
    /// Distinct series.
    pub series: u64,
    /// Σ quantity.
    pub quantity: Option<Decimal>,
    /// Σ quantity of priced reports.
    pub priced_quantity: Option<Decimal>,
    /// Σ price × quantity.
    pub price_quantity: Option<Decimal>,
    /// Σ cash turnover (monetary notation only).
    pub cash_turnover: Option<Decimal>,
    /// The latest time any of its reports became available.
    pub last_available: UtcNanos,
}

/// The key of a venue's day: venue of execution, price unit, notation.
pub type VenueKey = (Mic, PriceUnit, Option<Notation>);

/// The key of a currency's day: the price currency and the notation.
pub type CurrencyKey = (Currency, Option<Notation>);

/// One minute bar of a series, as day breakdowns read it.
pub type SeriesBar<'a> = (SeriesId, &'a TradeBarKey, &'a TradeBar);

/// The venue group a bar of `key` counts in: venue of execution, unit and notation. A bar
/// without a venue counts in none.
#[must_use]
pub fn venue_key(key: &TradeBarKey) -> Option<VenueKey> {
    key.venue
        .clone()
        .map(|venue| (venue, key.unit.clone(), key.notation))
}

/// The currency group a bar of `key` counts in: the price currency and the notation. A bar whose
/// price has no currency counts in none.
#[must_use]
pub fn currency_key(key: &TradeBarKey) -> Option<CurrencyKey> {
    match &key.unit {
        PriceUnit::Currency(currency) => Some((currency.clone(), key.notation)),
        PriceUnit::BookUnit | PriceUnit::NotReported => None,
    }
}

/// An optional sum over bars, with how many bars give a value to it: absent exactly when none
/// does, so a bar can be taken out again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counted {
    /// The sum, absent when no bar gives a value.
    pub sum: Option<Decimal>,
    /// The bars that give a value.
    pub bars: u64,
}

impl Counted {
    /// Takes the values of `removed` out and adds those of `added`, as one exact sum: no
    /// partial result has to fit, only the outcome.
    fn apply(
        &mut self,
        removed: impl Iterator<Item = Option<Decimal>>,
        added: impl Iterator<Item = Option<Decimal>>,
    ) -> Result<(), BarError> {
        let mut sum = DecimalSum::default();
        if let Some(held) = self.sum {
            sum.add(held)?;
        }
        let mut bars = i128::from(self.bars);
        for value in removed.flatten() {
            sum.sub(value)?;
            bars = bars.checked_sub(1).ok_or(BarError::Count)?;
        }
        for value in added.flatten() {
            sum.add(value)?;
            bars = bars.checked_add(1).ok_or(BarError::Count)?;
        }
        // A bar taken out that was never added leaves the count below zero.
        self.bars = u64::try_from(bars).map_err(|_| BarError::Count)?;
        self.sum = if self.bars == 0 { None } else { Some(sum.total()?) };
        Ok(())
    }
}

/// The additive part of a day's breakdown for one group: reports and the optional sums, which
/// bars can be added to and taken out of. A sum's scale is the largest of the values that ever
/// entered it; its value and whether it is absent are those of the bars it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DaySums {
    /// Effective reports.
    pub reports: u64,
    /// Σ quantity.
    pub quantity: Counted,
    /// Σ quantity of priced reports.
    pub priced_quantity: Counted,
    /// Σ price × quantity.
    pub price_quantity: Counted,
    /// Σ cash turnover (monetary notation only).
    pub cash_turnover: Counted,
}

impl DaySums {
    /// Takes the bars `removed` out and adds the bars `added`, as one change: a sum fails only
    /// if its outcome does not fit, whatever the partial sums on the way would need.
    ///
    /// # Errors
    /// [`BarError::Count`] when a bar taken out was never added; a sum whose outcome does not
    /// fit.
    pub fn apply(&mut self, removed: &[&TradeBar], added: &[&TradeBar]) -> Result<(), BarError> {
        let mut reports = i128::from(self.reports);
        for bar in removed {
            reports = reports
                .checked_sub(i128::from(bar.reports))
                .ok_or(BarError::Count)?;
        }
        for bar in added {
            reports = reports
                .checked_add(i128::from(bar.reports))
                .ok_or(BarError::Count)?;
        }
        let pick = |field: fn(&TradeBar) -> Option<Decimal>| {
            (
                removed.iter().map(move |bar| field(bar)),
                added.iter().map(move |bar| field(bar)),
            )
        };
        let (out, into) = pick(|bar| bar.quantity);
        self.quantity.apply(out, into)?;
        let (out, into) = pick(|bar| bar.priced_quantity);
        self.priced_quantity.apply(out, into)?;
        let (out, into) = pick(|bar| bar.price_quantity);
        self.price_quantity.apply(out, into)?;
        let (out, into) = pick(|bar| bar.cash_turnover);
        self.cash_turnover.apply(out, into)?;
        self.reports = u64::try_from(reports).map_err(|_| BarError::Count)?;
        Ok(())
    }
}

fn breakdown<K: Ord>(
    bars: &[SeriesBar<'_>],
    key_of: impl Fn(&TradeBarKey) -> Option<K>,
) -> Result<BTreeMap<K, Breakdown>, BarError> {
    let mut groups: BTreeMap<K, (Vec<&TradeBar>, UtcNanos, BTreeSet<SeriesId>)> = BTreeMap::new();
    for &(series, key, bar) in bars {
        let Some(group) = key_of(key) else {
            continue;
        };
        let (held, available, members) = groups
            .entry(group)
            .or_insert_with(|| (Vec::new(), bar.last_available, BTreeSet::new()));
        held.push(bar);
        *available = (*available).max(bar.last_available);
        members.insert(series);
    }
    groups
        .into_iter()
        .map(|(group, (held, last_available, members))| {
            let mut sums = DaySums::default();
            sums.apply(&[], &held)?;
            let series = u64::try_from(members.len()).map_err(|_| BarError::Count)?;
            Ok((
                group,
                Breakdown {
                    reports: sums.reports,
                    series,
                    quantity: sums.quantity.sum,
                    priced_quantity: sums.priced_quantity.sum,
                    price_quantity: sums.price_quantity.sum,
                    cash_turnover: sums.cash_turnover.sum,
                    last_available,
                },
            ))
        })
        .collect()
}

/// A day's effective trades per venue of execution, unit and notation, from its minute bars.
/// Bars without a venue are left out.
///
/// # Errors
/// A sum that does not fit.
pub fn venue_day(bars: &[SeriesBar<'_>]) -> Result<BTreeMap<VenueKey, Breakdown>, BarError> {
    breakdown(bars, venue_key)
}

/// A day's effective trades per price currency and notation, from its minute bars. Bars whose
/// price has no currency are left out.
///
/// # Errors
/// A sum that does not fit.
pub fn currency_day(bars: &[SeriesBar<'_>]) -> Result<BTreeMap<CurrencyKey, Breakdown>, BarError> {
    breakdown(bars, currency_key)
}
