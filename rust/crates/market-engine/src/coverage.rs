//! Coverage of one feed's observed UTC session, independent of event times.

use std::collections::BTreeMap;

use market_core::UtcNanos;

/// A run of missing minutes. Both endpoints are inclusive, in UTC minutes since midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    /// First missing minute.
    pub from: i64,
    /// Last missing minute.
    pub to: i64,
}

/// One feed on one UTC day. No files means no observed session.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Coverage {
    /// First file minute since midnight.
    pub first: Option<i64>,
    /// Last file minute since midnight.
    pub last: Option<i64>,
    /// Minutes from first to last, inclusive.
    pub expected: i64,
    /// Minutes with data lines, including rejected lines.
    pub seen: i64,
    /// Minutes whose files contained only headers.
    pub empty: i64,
    /// Expected minutes without a file.
    pub missing: i64,
    /// Maximal runs of missing minutes, in order.
    pub gaps: Vec<Gap>,
}

/// Summarise the files of one feed and UTC day. Each pair is a file's minute and
/// whether it held data lines. Several versions in a minute count once, with
/// evidence of lines taking precedence over a header alone.
pub fn coverage_of(files: impl IntoIterator<Item = (UtcNanos, bool)>) -> Coverage {
    let mut minutes = BTreeMap::new();
    for (start, lines) in files {
        let minute = start.nanos().div_euclid(60_000_000_000).rem_euclid(1440);
        *minutes.entry(minute).or_insert(false) |= lines;
    }

    let mut day = Coverage::default();
    for (minute, lines) in minutes {
        if let Some(previous) = day.last {
            let from = previous.saturating_add(1);
            if from < minute {
                day.gaps.push(Gap {
                    from,
                    to: minute.saturating_sub(1),
                });
                day.missing = day.missing.saturating_add(minute.saturating_sub(from));
            }
        }
        day.first.get_or_insert(minute);
        day.last = Some(minute);
        if lines {
            day.seen = day.seen.saturating_add(1);
        } else {
            day.empty = day.empty.saturating_add(1);
        }
    }
    day.expected = day.seen.saturating_add(day.empty).saturating_add(day.missing);
    day
}
