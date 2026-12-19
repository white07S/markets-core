//! Where the rows of an answer come from. A source finds the rows of a range of batches: the
//! recent store finds every batch it still holds, an archive release the batches up to its last,
//! and [`crate::Routed`] puts the two together. Which rows count at a knowledge cutoff, how
//! corrections resolve and how bars are built are decided once, over everything read, in
//! [`crate::compute`].

use std::cmp::{max, min};

use market_core::{BatchId, FeedId, FileVersionId, QuoteEvent, TradeEvent, TransactionId};
use market_engine::knowledge::{Recorded, VersionRecord};

use crate::request::{Basis, SeriesSet, TimeRange};

/// The committed batches after one (or from the first) up to another, never none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Batches {
    after: Option<BatchId>,
    last: BatchId,
}

impl Batches {
    /// Every batch up to `last`.
    #[must_use]
    pub const fn through(last: BatchId) -> Self {
        Self { after: None, last }
    }

    /// The batches after `after` up to `last`; `None` when there is none.
    #[must_use]
    pub fn new(after: Option<BatchId>, last: BatchId) -> Option<Self> {
        (after < Some(last)).then_some(Self { after, last })
    }

    /// The batch before the first, if any.
    #[must_use]
    pub const fn after(self) -> Option<BatchId> {
        self.after
    }

    /// The last batch.
    #[must_use]
    pub const fn last(self) -> BatchId {
        self.last
    }

    /// Whether `batch` is one of them.
    #[must_use]
    pub fn contains(self, batch: BatchId) -> bool {
        Some(batch) > self.after && batch <= self.last
    }

    /// The batches up to `head`, and those after it; either may be none.
    #[must_use]
    pub fn split_at(self, head: BatchId) -> (Option<Self>, Option<Self>) {
        (
            Self::new(self.after, min(self.last, head)),
            Self::new(max(self.after, Some(head)), self.last),
        )
    }
}

/// The trade reports and quotes of committed batches.
pub trait Rows {
    /// Why a read failed.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The trade reports committed in `batches` of `series` whose time on `basis` is in `range`
    /// (execution time for [`Basis::Effective`], publication time for [`Basis::AsPublished`],
    /// each falling back to the other). Reports of every version, counted or not.
    ///
    /// # Errors
    /// The source could not be read.
    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, Self::Error>;

    /// Every trade report committed in `batches` of `chains` (feed and transaction id), whatever
    /// its series and time. Reports of every version, counted or not.
    ///
    /// # Errors
    /// The source could not be read.
    fn chains(
        &mut self,
        chains: &[(FeedId, TransactionId)],
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, Self::Error>;

    /// The quotes committed in `batches` of `series` distributed in `range`, of every version.
    ///
    /// # Errors
    /// The source could not be read.
    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        batches: Batches,
    ) -> Result<Vec<Recorded<QuoteEvent>>, Self::Error>;
}

/// Rows, and the versions and reviews that decide which of them count.
pub trait Source: Rows {
    /// What decides whether each of `ids` counts, and the same for every version linked to one
    /// of them by reviews, in either direction and however far, with a batch or not.
    ///
    /// # Errors
    /// The source could not be read.
    fn versions(&mut self, ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, Self::Error>;
}

/// A source borrowed for one request.
impl<R: Rows> Rows for &mut R {
    type Error = R::Error;

    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, R::Error> {
        (**self).reports(series, range, basis, batches)
    }

    fn chains(
        &mut self,
        chains: &[(FeedId, TransactionId)],
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, R::Error> {
        (**self).chains(chains, batches)
    }

    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        batches: Batches,
    ) -> Result<Vec<Recorded<QuoteEvent>>, R::Error> {
        (**self).quotes(series, range, batches)
    }
}

impl<R: Source> Source for &mut R {
    fn versions(&mut self, ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, R::Error> {
        (**self).versions(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(id: i64) -> BatchId {
        BatchId::new(id).unwrap()
    }

    #[test]
    fn a_range_splits_at_a_head_without_overlap_or_gap() {
        for after in [None, Some(batch(1)), Some(batch(3))] {
            for last in 2..=6 {
                let Some(batches) = Batches::new(after, batch(last)) else {
                    continue;
                };
                for head in 1..=7 {
                    let (before, later) = batches.split_at(batch(head));
                    for id in 1..=8 {
                        let id = batch(id);
                        let sides = [before, later]
                            .iter()
                            .filter(|side| side.is_some_and(|side| side.contains(id)))
                            .count();
                        assert_eq!(
                            sides,
                            usize::from(batches.contains(id)),
                            "{batches:?} at {head}: {id:?}"
                        );
                        assert!(!before.is_some_and(|side| side.contains(id)) || id <= batch(head));
                    }
                }
            }
        }
        assert_eq!(Batches::new(Some(batch(2)), batch(2)), None);
    }
}
