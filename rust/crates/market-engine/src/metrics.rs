//! Per-feed snapshots in the Prometheus text exposition format (0.0.4).

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use market_core::{BatchId, FeedId, UtcNanos};

use crate::coverage::Coverage;

/// Read the committed ingestion (I) and projection (Q) heads together.
/// Each is absent until its first batch. A failed read must fail the scrape.
pub trait HeadReader {
    /// Why the heads could not be read.
    type Error: std::error::Error;

    /// Return (I, Q) from a single snapshot, in batch order Q ≤ I.
    fn heads(&mut self) -> Result<(Option<BatchId>, Option<BatchId>), Self::Error>;
}

/// Inputs for one configured feed. Use the same UTC day for all feeds.
#[derive(Debug, Default)]
pub struct FeedMetrics {
    /// Committed minute files for the day.
    pub coverage: Coverage,
    /// Rejected rows in the day's committed batches.
    pub rejections: u64,
    /// Last successful catalogue read, absent before the first success.
    pub discovered_at: Option<UtcNanos>,
    /// Bytes waiting or being parsed and committed.
    pub queue_bytes: u64,
    /// File versions whose original has no verified copy in object storage yet.
    pub pending_originals: u64,
    /// When this system first held the oldest of them, absent when none is pending.
    pub oldest_pending_original: Option<UtcNanos>,
}

/// Why the scrape could not be assembled.
#[derive(Debug)]
pub enum ScrapeError<E> {
    /// The ledger was unavailable.
    Read(E),
    /// The projection head was ahead of ingestion.
    InvalidHeads,
}

impl<E: fmt::Display> fmt::Display for ScrapeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "reading batch heads: {error}"),
            Self::InvalidHeads => f.write_str("projection head exceeds ingestion head"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for ScrapeError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::InvalidHeads => None,
        }
    }
}

/// Render one scrape. Read the global heads once, even with multiple feeds.
/// Only validated feed ids appear in labels.
///
/// # Errors
/// A failed head read or Q > I returns an error instead of reporting freshness.
pub fn render<R: HeadReader>(
    reader: &mut R,
    now: UtcNanos,
    feeds: &BTreeMap<FeedId, FeedMetrics>,
) -> Result<String, ScrapeError<R::Error>> {
    let (ingested, projected) = reader.heads().map_err(ScrapeError::Read)?;
    if projected > ingested {
        return Err(ScrapeError::InvalidHeads);
    }
    let lag = ingested
        .map_or(0, BatchId::get)
        .abs_diff(projected.map_or(0, BatchId::get));

    let mut text = String::new();
    let mut gauge = |name: &str, help: &str, value: &dyn Fn(&FeedMetrics) -> String| {
        text.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
        for (feed, metrics) in feeds {
            text.push_str(&format!("{name}{{feed=\"{feed}\"}} {}\n", value(metrics)));
        }
    };
    gauge(
        "markets_discovery_lag_seconds",
        "Seconds since the last successful catalogue read.",
        &|m| {
            m.discovered_at.map_or_else(
                || "NaN".to_owned(),
                |at| {
                    let elapsed = now.max(at).nanos().abs_diff(at.nanos());
                    Duration::from_nanos(elapsed).as_secs_f64().to_string()
                },
            )
        },
    );
    gauge(
        "markets_gaps",
        "Runs of missing file minutes in the UTC day.",
        &|m| m.coverage.gaps.len().to_string(),
    );
    gauge(
        "markets_missing_minutes",
        "Missing file minutes in the UTC day.",
        &|m| m.coverage.missing.to_string(),
    );
    gauge(
        "markets_rejections",
        "Rejected rows in committed files for the UTC day.",
        &|m| m.rejections.to_string(),
    );
    gauge("markets_queue_bytes", "Bytes queued or being processed.", &|m| {
        m.queue_bytes.to_string()
    });
    gauge(
        "markets_originals_pending",
        "File versions whose original has no verified copy in object storage yet.",
        &|m| m.pending_originals.to_string(),
    );
    gauge(
        "markets_originals_oldest_pending_seconds",
        "Seconds since the oldest original without a verified copy was received; 0 when none.",
        &|m| {
            m.oldest_pending_original.map_or_else(
                || "0".to_owned(),
                |at| {
                    let elapsed = now.max(at).nanos().abs_diff(at.nanos());
                    Duration::from_nanos(elapsed).as_secs_f64().to_string()
                },
            )
        },
    );
    gauge(
        "markets_projection_lag_batches",
        "Global ingested minus projected batches.",
        &|_| lag.to_string(),
    );
    Ok(text)
}
