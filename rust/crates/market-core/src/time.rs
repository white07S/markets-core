//! UTC instants as integer nanoseconds, and the five clocks an event can carry.
//!
//! Nothing here reads the system clock: every instant is an argument.

use std::fmt;
use std::time::Duration;

const NANOS_PER_MICRO: i64 = 1_000;
const NANOS_PER_MINUTE: i64 = 60_000_000_000;

/// Why a time could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeError {
    /// The instant falls outside what `i64` nanoseconds since 1970 can hold (about 1677 to 2262).
    OutOfRange,
    /// A file minute must start on a whole UTC minute.
    NotMinuteStart(UtcNanos),
}

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange => f.write_str("time outside the range of i64 nanoseconds since 1970"),
            Self::NotMinuteStart(at) => write!(f, "{at} ns is not the start of a UTC minute"),
        }
    }
}

impl std::error::Error for TimeError {}

/// An instant in UTC: integer nanoseconds since 1970-01-01T00:00:00Z, negative before it.
///
/// This is the form original timestamps are kept in; [`UtcNanos::floor_to_micros`] gives the
/// microsecond form used for partitioning and predicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UtcNanos(i64);

impl UtcNanos {
    /// The instant `nanos` nanoseconds after the epoch.
    #[must_use]
    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    /// The instant `micros` microseconds after the epoch, for sources with microsecond precision.
    ///
    /// # Errors
    /// [`TimeError::OutOfRange`] when it does not fit.
    pub const fn from_micros(micros: i64) -> Result<Self, TimeError> {
        match micros.checked_mul(NANOS_PER_MICRO) {
            Some(nanos) => Ok(Self(nanos)),
            None => Err(TimeError::OutOfRange),
        }
    }

    /// Nanoseconds since the epoch.
    #[must_use]
    pub const fn nanos(self) -> i64 {
        self.0
    }

    /// Microseconds since the epoch, rounded towards the past (also before 1970), so the
    /// microsecond instant never lies after the original.
    #[must_use]
    pub const fn floor_to_micros(self) -> i64 {
        self.0.div_euclid(NANOS_PER_MICRO)
    }

    /// The instant `span` later.
    ///
    /// # Errors
    /// [`TimeError::OutOfRange`] when it does not fit.
    pub fn checked_add(self, span: Duration) -> Result<Self, TimeError> {
        i64::try_from(span.as_nanos())
            .ok()
            .and_then(|nanos| self.0.checked_add(nanos))
            .map(Self)
            .ok_or(TimeError::OutOfRange)
    }
}

impl fmt::Display for UtcNanos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

macro_rules! clock {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(UtcNanos);

        impl $name {
            /// This clock's reading at `at`.
            #[must_use]
            pub const fn new(at: UtcNanos) -> Self {
                Self(at)
            }

            /// The instant.
            #[must_use]
            pub const fn utc(self) -> UtcNanos {
                self.0
            }
        }
    };
}

clock!(
    /// Event time: when the trade executed, or when the quote changed.
    EventTime
);
clock!(
    /// Publication time: when the venue or the approved publication arrangement published the
    /// report.
    PublishedAt
);
clock!(
    /// Distribution time: when the source distributed the row.
    DistributedAt
);
clock!(
    /// Received time: when this system first held the bytes of the file.
    ReceivedAt
);

/// How an [`AvailableAt`] was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Availability {
    /// Observed: the first response of the source's catalogue that listed the file. It is an
    /// upper bound on the moment the file was listed, as close as the polling allows.
    Observed,
    /// Estimated by a named rule, because the file was not seen being listed. A later listing
    /// cannot be excluded.
    Estimated(EstimateRule),
}

/// A versioned rule that estimates when a file became available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EstimateRule {
    /// `dmd-minute-plus-delay` version 1: the end of the minute the file covers plus the feed's
    /// publication delay. See [`DmdMinute`].
    DmdMinutePlusDelayV1,
}

impl EstimateRule {
    /// The rule's name as recorded.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DmdMinutePlusDelayV1 => "dmd-minute-plus-delay",
        }
    }

    /// The rule's version as recorded.
    #[must_use]
    pub const fn version(self) -> u16 {
        match self {
            Self::DmdMinutePlusDelayV1 => 1,
        }
    }
}

/// Available time (`available_at`): the earliest time a strategy could have used a row, with how
/// it was obtained. It belongs to the file version the row came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AvailableAt {
    /// The instant.
    pub at: UtcNanos,
    /// Observed, or estimated by which rule.
    pub method: Availability,
}

impl AvailableAt {
    /// An observed availability.
    #[must_use]
    pub const fn observed(at: UtcNanos) -> Self {
        Self {
            at,
            method: Availability::Observed,
        }
    }

    /// Whether the instant is an estimate.
    #[must_use]
    pub const fn is_estimate(self) -> bool {
        matches!(self.method, Availability::Estimated(_))
    }
}

/// Where an observed listing falls against the window a minute file is expected in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListingTiming {
    /// Listed before the start of its minute plus the delay: earlier than the source promises.
    BeforeDelay,
    /// Listed within the expected window, both ends included.
    Expected,
    /// Listed after the rule's estimate: the estimate would have been too early.
    AfterEstimate,
}

/// One minute file of a delayed feed that publishes a file per minute, a fixed delay after the
/// minute: the subject of [`EstimateRule::DmdMinutePlusDelayV1`].
///
/// The expected listing window runs from the start of the minute plus the delay to the end of
/// the minute plus the delay. Its end is the estimate used when the listing was not observed.
///
/// ```
/// use std::time::Duration;
/// use market_core::{DmdMinute, ListingTiming, UtcNanos};
///
/// let minute = DmdMinute::new(UtcNanos::from_nanos(1_800_000_000_000_000_000), Duration::from_secs(900))?;
/// assert_eq!(minute.estimate().at.nanos(), 1_800_000_000_000_000_000 + 960_000_000_000);
/// let listed = UtcNanos::from_nanos(1_800_000_000_000_000_000 + 905_000_000_000);
/// assert_eq!(minute.classify(listed), ListingTiming::Expected);
/// # Ok::<(), market_core::TimeError>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DmdMinute {
    start: UtcNanos,
    earliest: UtcNanos,
    estimate: UtcNanos,
}

impl DmdMinute {
    /// The file covering the minute that starts at `start`, published `delay` after it.
    ///
    /// # Errors
    /// [`TimeError::NotMinuteStart`] when `start` is not on a whole UTC minute,
    /// [`TimeError::OutOfRange`] when the estimate does not fit.
    pub fn new(start: UtcNanos, delay: Duration) -> Result<Self, TimeError> {
        if start.nanos().rem_euclid(NANOS_PER_MINUTE) != 0 {
            return Err(TimeError::NotMinuteStart(start));
        }
        let earliest = start.checked_add(delay)?;
        let estimate = earliest.checked_add(Duration::from_secs(60))?;
        Ok(Self {
            start,
            earliest,
            estimate,
        })
    }

    /// The start of the minute the file covers.
    #[must_use]
    pub const fn start(self) -> UtcNanos {
        self.start
    }

    /// The estimate under [`EstimateRule::DmdMinutePlusDelayV1`].
    #[must_use]
    pub const fn estimate(self) -> AvailableAt {
        AvailableAt {
            at: self.estimate,
            method: Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1),
        }
    }

    /// Where an observed listing time falls; anything but [`ListingTiming::Expected`] is worth an
    /// alert.
    #[must_use]
    pub fn classify(self, listed: UtcNanos) -> ListingTiming {
        if listed < self.earliest {
            ListingTiming::BeforeDelay
        } else if listed > self.estimate {
            ListingTiming::AfterEstimate
        } else {
            ListingTiming::Expected
        }
    }
}
