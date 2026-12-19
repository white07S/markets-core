//! Where the rows of an answer come from. The recent store is one source; the archive's
//! releases will be another, and a request through now reads a release plus the recent tail.
//! A source only finds rows: which of them count at a knowledge cutoff, how corrections resolve
//! and how bars are built are decided once, over everything read, in [`crate::compute`].

use market_core::{BatchId, FileVersionId, QuoteEvent, TradeEvent};
use market_engine::knowledge::{Recorded, VersionRecord};

use crate::request::{Basis, SeriesSet, TimeRange};

/// The rows of committed batches.
pub trait Source {
    /// Why a read failed.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The trade reports committed by `upto` of `series` whose time on `basis` is in `range`
    /// (execution time for [`Basis::Effective`], publication time for [`Basis::AsPublished`],
    /// each falling back to the other), and every report committed by `upto` of their chains
    /// (feed and transaction id), whatever their series and time. Reports of every version,
    /// counted or not.
    ///
    /// # Errors
    /// The source could not be read.
    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        upto: BatchId,
    ) -> Result<Vec<Recorded<TradeEvent>>, Self::Error>;

    /// The quotes committed by `upto` of `series` distributed in `range`, of every version.
    ///
    /// # Errors
    /// The source could not be read.
    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        upto: BatchId,
    ) -> Result<Vec<Recorded<QuoteEvent>>, Self::Error>;

    /// What decides whether each of `ids` counts, and the same for every version linked to one
    /// of them by reviews, in either direction and however far, with a batch or not.
    ///
    /// # Errors
    /// The source could not be read.
    fn versions(&mut self, ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, Self::Error>;
}
