//! The request: which series, over which half-open UTC range, in which view of the trades,
//! knowing what of the market, and as of which batch. Every part is validated when it is built.

use std::collections::BTreeSet;
use std::fmt;

use market_core::{SeriesId, UtcNanos};
use market_engine::bars::{DAY_NS, MINUTE_NS};
use market_engine::knowledge::{Knowledge, Revision};

/// The most series one request may name.
pub const MAX_SERIES: usize = 1_000;

/// Why a request is refused before anything is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    /// No series was named.
    NoSeries,
    /// More series than [`MAX_SERIES`].
    TooManySeries(usize),
    /// The range's end is not after its start.
    EmptyRange,
    /// A bar resolution must be a whole number of minutes that divides a day.
    Resolution(u32),
    /// A bar request's range must start and end on its resolution's boundaries.
    Unaligned,
    /// Trade bars are built from the effective view only.
    TradeBarsAreEffective,
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSeries => f.write_str("a request names at least one series"),
            Self::TooManySeries(given) => {
                write!(f, "a request names at most {MAX_SERIES} series, not {given}")
            }
            Self::EmptyRange => f.write_str("a range ends after it starts"),
            Self::Resolution(minutes) => {
                write!(f, "a bar of {minutes} minutes does not divide a day")
            }
            Self::Unaligned => f.write_str("a bar range starts and ends on its resolution"),
            Self::TradeBarsAreEffective => f.write_str("trade bars are built from the effective view only"),
        }
    }
}

impl std::error::Error for RequestError {}

/// The series a request names: at least one, at most [`MAX_SERIES`], each once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesSet(BTreeSet<SeriesId>);

impl SeriesSet {
    /// The set of `ids`; a repeated id counts once.
    ///
    /// # Errors
    /// [`RequestError::NoSeries`] or [`RequestError::TooManySeries`].
    pub fn new(ids: impl IntoIterator<Item = SeriesId>) -> Result<Self, RequestError> {
        let ids: BTreeSet<SeriesId> = ids.into_iter().collect();
        match ids.len() {
            0 => Err(RequestError::NoSeries),
            n if n > MAX_SERIES => Err(RequestError::TooManySeries(n)),
            _ => Ok(Self(ids)),
        }
    }

    /// Whether `series` is named.
    #[must_use]
    pub fn contains(&self, series: SeriesId) -> bool {
        self.0.contains(&series)
    }

    /// The ids, ascending.
    #[must_use]
    pub fn to_vec(&self) -> Vec<SeriesId> {
        self.0.iter().copied().collect()
    }
}

/// A half-open UTC range `[start, end)`, never empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    start: UtcNanos,
    end: UtcNanos,
}

impl TimeRange {
    /// The range from `start`, included, to `end`, excluded.
    ///
    /// # Errors
    /// [`RequestError::EmptyRange`] unless `end` is after `start`.
    pub const fn new(start: UtcNanos, end: UtcNanos) -> Result<Self, RequestError> {
        if end.nanos() > start.nanos() {
            Ok(Self { start, end })
        } else {
            Err(RequestError::EmptyRange)
        }
    }

    /// The first instant in the range.
    #[must_use]
    pub const fn start(self) -> UtcNanos {
        self.start
    }

    /// The first instant after the range.
    #[must_use]
    pub const fn end(self) -> UtcNanos {
        self.end
    }

    /// Whether `at` is in the range.
    #[must_use]
    pub const fn contains(self, at: UtcNanos) -> bool {
        at.nanos() >= self.start.nanos() && at.nanos() < self.end.nanos()
    }
}

/// Which view of the trades, and by which of their times (`docs/DESIGN.md`, section 6). A quote
/// has one time, its distribution, and no corrections: both views of quotes are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Basis {
    /// Trades that count once corrections are resolved, by execution time (publication time
    /// when the report gives none).
    Effective,
    /// Every report as published, cancellations and amendments included, by publication time
    /// (execution time when the report gives none), each with the status it resolves to.
    AsPublished,
}

/// As of which revision to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Version {
    /// The visible head Q and the reviews recorded when the request is read. The answer names
    /// that revision, so a later request can pin it.
    Visible,
    /// A revision an answer named, or any batch up to Q with at most the reviews recorded: the
    /// answer is the same whenever it is asked.
    Pinned(Revision),
}

/// One request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The series.
    pub series: SeriesSet,
    /// The range, on the basis's time.
    pub range: TimeRange,
    /// The view of the trades.
    pub basis: Basis,
    /// What may be known of the market.
    pub knowledge: Knowledge,
    /// As of which revision.
    pub version: Version,
}

impl Request {
    /// Checks the request can be answered with trade bars of `resolution`.
    ///
    /// # Errors
    /// [`RequestError::TradeBarsAreEffective`] or [`RequestError::Unaligned`].
    pub fn check_trade_bars(&self, resolution: Resolution) -> Result<(), RequestError> {
        if self.basis != Basis::Effective {
            return Err(RequestError::TradeBarsAreEffective);
        }
        self.check_aligned(resolution)
    }

    /// Checks the range starts and ends on `resolution`'s boundaries.
    ///
    /// # Errors
    /// [`RequestError::Unaligned`].
    pub fn check_aligned(&self, resolution: Resolution) -> Result<(), RequestError> {
        if resolution.is_boundary(self.range.start) && resolution.is_boundary(self.range.end) {
            Ok(())
        } else {
            Err(RequestError::Unaligned)
        }
    }
}

/// The length of a bar: a whole number of minutes that divides a day, so bars start on UTC
/// minute boundaries and never straddle midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Resolution {
    minutes: u32,
    nanos: i64,
}

impl Resolution {
    /// One minute: the bars as served.
    pub const MINUTE: Self = Self {
        minutes: 1,
        nanos: MINUTE_NS,
    };

    /// Bars of `minutes` minutes.
    ///
    /// # Errors
    /// [`RequestError::Resolution`] unless `minutes` divides a day.
    pub fn minutes(minutes: u32) -> Result<Self, RequestError> {
        let nanos = MINUTE_NS
            .checked_mul(i64::from(minutes))
            .filter(|&nanos| nanos > 0 && DAY_NS.checked_rem(nanos) == Some(0))
            .ok_or(RequestError::Resolution(minutes))?;
        Ok(Self { minutes, nanos })
    }

    /// The number of minutes.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.minutes
    }

    /// Whether a bar starts at `at`.
    #[must_use]
    pub const fn is_boundary(self, at: UtcNanos) -> bool {
        matches!(at.nanos().checked_rem_euclid(self.nanos), Some(0))
    }

    /// The start of the bar holding `at`; `None` only when it is before the first representable
    /// instant.
    #[must_use]
    pub const fn bar_of(self, at: UtcNanos) -> Option<UtcNanos> {
        match at.nanos().checked_rem_euclid(self.nanos) {
            Some(offset) => match at.nanos().checked_sub(offset) {
                Some(start) => Some(UtcNanos::from_nanos(start)),
                None => None,
            },
            None => None,
        }
    }
}
