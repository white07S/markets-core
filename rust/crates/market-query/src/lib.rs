//! One request model, answered without the caller knowing where the data lives
//! (`docs/DESIGN.md`, section 8).
//!
//! A [`Request`] names series, a half-open UTC range, a [`Basis`] (the effective view or the
//! reports as published), a knowledge cutoff and a version (the batch to answer as of). The
//! answer is point in time: no row whose file was not available by the cutoff counts, and
//! corrections are resolved over the rows that do, so a cancellation published after the cutoff
//! does not withdraw a trade before it. Pinning the revision the answer names (its last batch
//! and the reviews recorded by then) gives the same answer whenever it is asked.
//!
//! [`Store`] answers from the recent store and, when it is given an [`Archive`], reads the
//! batches up to the release head B from the archive's verified release ([`Routed`]). A
//! [`Source`] finds rows; [`compute`] applies the rules over whatever the sources read, so the
//! answer does not depend on where B is.

pub mod compute;
pub mod request;
mod route;
mod source;
mod store;

use std::fmt;

use market_core::{AvailableAt, BatchId, QuoteEvent, SeriesId, TradeEvent, UtcNanos};
use market_engine::bars::{BarError, QuoteBar, QuoteBarKey, TradeBar, TradeBarKey};
use market_engine::knowledge::MissingVersion;
use market_engine::lifecycle::TradeStatus;

pub use market_engine::knowledge::{Cutoff, Estimates, Knowledge, Revision};
pub use request::{Basis, Request, RequestError, Resolution, SeriesSet, TimeRange, Version};
pub use route::{Archive, NoArchive, RouteError, Routed};
pub use source::{Batches, Rows, Source};
pub use store::{Store, StoreError};

/// An answer and what it is as of.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer<T> {
    /// The revision the answer is as of (the last batch and the reviews recorded): pin it to
    /// ask the same again. Absent only when no batch was visible and none was pinned; the
    /// answer is then empty.
    pub revision: Option<Revision>,
    /// The last batch of the archive release the rows up to it were read from; absent when
    /// every row came from the recent store.
    pub released: Option<BatchId>,
    /// What was read.
    pub read: Read,
    /// The rows or bars.
    pub data: T,
}

/// What an answer was read from. Both give the same answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    /// The projector's serving tables.
    Serving,
    /// The events, with the rules applied for this request.
    Events,
}

/// A trade report in an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeRow {
    /// Its series.
    pub series: SeriesId,
    /// Its status as of the answer's batch and cutoff; always effective on [`Basis::Effective`].
    pub status: TradeStatus,
    /// The batch that committed it.
    pub batch: BatchId,
    /// When its file became available, and how that is known.
    pub available: AvailableAt,
    /// The report.
    pub report: TradeEvent,
}

/// A quote in an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteRow {
    /// Its series.
    pub series: SeriesId,
    /// The batch that committed it.
    pub batch: BatchId,
    /// When its file became available, and how that is known.
    pub available: AvailableAt,
    /// The quote.
    pub quote: QuoteEvent,
}

/// A trade bar in an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeBarRow {
    /// Its series.
    pub series: SeriesId,
    /// The start of its interval.
    pub start: UtcNanos,
    /// What separates it from the series' other bars of the interval.
    pub key: TradeBarKey,
    /// The bar.
    pub bar: TradeBar,
}

/// A quote minute bar in an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteBarRow {
    /// Its series.
    pub series: SeriesId,
    /// The start of its minute.
    pub start: UtcNanos,
    /// What separates it from the series' other bars of the minute.
    pub key: QuoteBarKey,
    /// The bar.
    pub bar: QuoteBar,
}

/// Why a request was not answered.
#[derive(Debug)]
pub enum QueryError<E> {
    /// The request cannot be answered as asked.
    Request(RequestError),
    /// A series the request names does not exist.
    UnknownSeries(SeriesId),
    /// The pinned revision is not visible: its batch is after Q, it counts reviews not yet
    /// recorded, or nothing is visible yet.
    NotVisible {
        /// The revision pinned.
        requested: Revision,
        /// The visible revision, if any batch is visible.
        visible: Option<Revision>,
    },
    /// The source did not give a version of a replacement chain: a defect of the source.
    IncompleteSource(MissingVersion),
    /// A bar's exact arithmetic does not fit.
    Bar(BarError),
    /// The source could not be read; retrying may succeed.
    Source(E),
}

impl<E> From<RequestError> for QueryError<E> {
    fn from(error: RequestError) -> Self {
        Self::Request(error)
    }
}

impl<E> From<MissingVersion> for QueryError<E> {
    fn from(error: MissingVersion) -> Self {
        Self::IncompleteSource(error)
    }
}

impl<E> From<BarError> for QueryError<E> {
    fn from(error: BarError) -> Self {
        Self::Bar(error)
    }
}

impl<E: fmt::Display> fmt::Display for QueryError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(error) => write!(f, "request refused: {error}"),
            Self::UnknownSeries(series) => write!(f, "no series {}", series.get()),
            Self::NotVisible {
                requested,
                visible: Some(visible),
            } => write!(
                f,
                "revision {}/{} is not visible; the visible one is {}/{}",
                requested.batch.get(),
                requested.reviews,
                visible.batch.get(),
                visible.reviews
            ),
            Self::NotVisible {
                requested,
                visible: None,
            } => write!(
                f,
                "revision {}/{} is not visible; no batch is",
                requested.batch.get(),
                requested.reviews
            ),
            Self::IncompleteSource(error) => write!(f, "query: {error}"),
            Self::Bar(error) => error.fmt(f),
            Self::Source(error) => write!(f, "query: {error}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for QueryError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Request(error) => Some(error),
            Self::Bar(error) => Some(error),
            Self::Source(error) => Some(error),
            Self::IncompleteSource(error) => Some(error),
            Self::UnknownSeries(_) | Self::NotVisible { .. } => None,
        }
    }
}
