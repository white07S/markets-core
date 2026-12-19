//! Routing by the release head B (`docs/DESIGN.md`, section 8). The rows of the batches up to B
//! are read from the archive's verified release, those after it from the recent store, and the
//! versions and reviews always from the recent store, which keeps them. Without a release (no
//! archive, or none verified yet) every row comes from the recent store.
//!
//! Corrections and knowledge cutoffs are resolved afterwards over everything read
//! ([`crate::compute`]): a chain whose reports lie on both sides of B is found whole, so the
//! answer is the one the recent store alone would give if it held every row.

use std::convert::Infallible;
use std::fmt;

use market_core::{BatchId, FeedId, FileVersionId, QuoteEvent, TradeEvent, TransactionId};
use market_engine::knowledge::{Recorded, VersionRecord};

use crate::request::{Basis, SeriesSet, TimeRange};
use crate::source::{Batches, Rows, Source};

/// The archive's verified releases (`docs/DESIGN.md`, section 9).
pub trait Archive {
    /// Why the archive could not be read.
    type Error: std::error::Error + Send + Sync + 'static;
    /// The rows of one release, which may borrow the archive (its connection, its client).
    type Release<'a>: Rows<Error = Self::Error>
    where
        Self: 'a;

    /// The release whose last batch is `last`: it holds the rows of every batch up to `last`
    /// and of none after. `last` is B as read with the request's other heads.
    ///
    /// # Errors
    /// No release ends at `last`, or the archive could not be read. Another release is never
    /// returned in its place: a release older than B would leave batches out, a newer one would
    /// count them twice.
    fn release(&mut self, last: BatchId) -> Result<Self::Release<'_>, Self::Error>;
}

/// An archive lent for one request, so that one archive (and its connection) serves many.
impl<A: Archive> Archive for &mut A {
    type Error = A::Error;
    type Release<'a>
        = A::Release<'a>
    where
        Self: 'a;

    fn release(&mut self, last: BatchId) -> Result<Self::Release<'_>, Self::Error> {
        (**self).release(last)
    }
}

/// No archive: every row is read from the recent store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoArchive {}

impl Archive for NoArchive {
    type Error = Infallible;
    type Release<'a> = Self;

    fn release(&mut self, _last: BatchId) -> Result<Self, Infallible> {
        match *self {}
    }
}

impl Rows for NoArchive {
    type Error = Infallible;

    fn reports(
        &mut self,
        _series: &SeriesSet,
        _range: TimeRange,
        _basis: Basis,
        _batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, Infallible> {
        match *self {}
    }

    fn chains(
        &mut self,
        _chains: &[(FeedId, TransactionId)],
        _batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, Infallible> {
        match *self {}
    }

    fn quotes(
        &mut self,
        _series: &SeriesSet,
        _range: TimeRange,
        _batches: Batches,
    ) -> Result<Vec<Recorded<QuoteEvent>>, Infallible> {
        match *self {}
    }
}

/// Which side of B could not be read.
#[derive(Debug)]
pub enum RouteError<A, R> {
    /// The archive.
    Archive(A),
    /// The recent store.
    Recent(R),
}

impl<A: fmt::Display, R: fmt::Display> fmt::Display for RouteError<A, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Archive(error) => write!(f, "reading the archive: {error}"),
            Self::Recent(error) => error.fmt(f),
        }
    }
}

impl<A, R> std::error::Error for RouteError<A, R>
where
    A: std::error::Error + 'static,
    R: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Archive(error) => Some(error),
            Self::Recent(error) => Some(error),
        }
    }
}

/// The source of one request: the rows of the batches up to a release's last batch from the
/// release, the later ones and every version from the recent store.
pub struct Routed<A, R> {
    release: Option<(A, BatchId)>,
    recent: R,
}

impl<A: Rows, R: Source> Routed<A, R> {
    /// Reads the batches up to `last` from `release` when given as `(release, last)`, and
    /// everything else from `recent`.
    pub const fn new(release: Option<(A, BatchId)>, recent: R) -> Self {
        Self { release, recent }
    }

    /// The recent store, when every row is read from it.
    pub(crate) const fn recent_only(&mut self) -> Option<&mut R> {
        match self.release {
            None => Some(&mut self.recent),
            Some(_) => None,
        }
    }

    /// The rows of `batches`: those up to the release's last batch read by `archived`, the rest
    /// by `recent`.
    fn read<T>(
        &mut self,
        batches: Batches,
        archived: impl FnOnce(&mut A, Batches) -> Result<Vec<T>, A::Error>,
        recent: impl FnOnce(&mut R, Batches) -> Result<Vec<T>, R::Error>,
    ) -> Result<Vec<T>, RouteError<A::Error, R::Error>> {
        let (released, later) = match &self.release {
            Some((_, last)) => batches.split_at(*last),
            None => (None, Some(batches)),
        };
        let mut rows = match (&mut self.release, released) {
            (Some((release, _)), Some(released)) => {
                archived(release, released).map_err(RouteError::Archive)?
            }
            _ => Vec::new(),
        };
        if let Some(later) = later {
            rows.extend(recent(&mut self.recent, later).map_err(RouteError::Recent)?);
        }
        Ok(rows)
    }
}

impl<A: Rows, R: Source> Rows for Routed<A, R> {
    type Error = RouteError<A::Error, R::Error>;

    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, Self::Error> {
        self.read(
            batches,
            |release, batches| release.reports(series, range, basis, batches),
            |recent, batches| recent.reports(series, range, basis, batches),
        )
    }

    fn chains(
        &mut self,
        chains: &[(FeedId, TransactionId)],
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, Self::Error> {
        self.read(
            batches,
            |release, batches| release.chains(chains, batches),
            |recent, batches| recent.chains(chains, batches),
        )
    }

    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        batches: Batches,
    ) -> Result<Vec<Recorded<QuoteEvent>>, Self::Error> {
        self.read(
            batches,
            |release, batches| release.quotes(series, range, batches),
            |recent, batches| recent.quotes(series, range, batches),
        )
    }
}

impl<A: Rows, R: Source> Source for Routed<A, R> {
    fn versions(&mut self, ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, Self::Error> {
        self.recent.versions(ids).map_err(RouteError::Recent)
    }
}
