//! Rows held in memory, found as the recent store finds them: the recent store before or after
//! eviction, or an archive release.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use market_core::{BatchId, FeedId, FileVersionId, QuoteEvent, TradeEvent, TransactionId};
use market_engine::bars::bar_time;
use market_engine::knowledge::{Recorded, VersionRecord};
use market_query::{Archive, Basis, Batches, Rows, SeriesSet, Source, TimeRange};

/// A fake's failure: the archive holds no release ending at the batch asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NoRelease(pub(crate) BatchId);

impl fmt::Display for NoRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no release ends at batch {}", self.0.get())
    }
}

impl std::error::Error for NoRelease {}

/// Rows and versions in memory. Every version is kept, whatever rows are.
#[derive(Debug, Clone, Default)]
pub(crate) struct Memory {
    pub(crate) reports: Vec<Recorded<TradeEvent>>,
    pub(crate) quotes: Vec<Recorded<QuoteEvent>>,
    pub(crate) versions: Vec<VersionRecord>,
}

impl Memory {
    /// The rows of `batches` only: what a release holds, or the recent store once the batches
    /// before have been evicted.
    pub(crate) fn only(&self, batches: Batches) -> Self {
        Self {
            reports: self
                .reports
                .iter()
                .filter(|report| batches.contains(report.batch))
                .cloned()
                .collect(),
            quotes: self
                .quotes
                .iter()
                .filter(|quote| batches.contains(quote.batch))
                .cloned()
                .collect(),
            versions: self.versions.clone(),
        }
    }
}

fn chain(event: &TradeEvent) -> Option<(FeedId, TransactionId)> {
    let fields = event.fields();
    fields
        .transaction_id
        .as_ref()
        .map(|id| (fields.series.feed().clone(), id.clone()))
}

impl Rows for Memory {
    type Error = NoRelease;

    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, NoRelease> {
        let time = |event: &TradeEvent| match basis {
            Basis::Effective => bar_time(event),
            Basis::AsPublished => event.ordering_key().at,
        };
        Ok(self
            .reports
            .iter()
            .filter(|report| {
                batches.contains(report.batch)
                    && series.contains(report.series)
                    && range.contains(time(&report.event))
            })
            .cloned()
            .collect())
    }

    fn chains(
        &mut self,
        chains: &[(FeedId, TransactionId)],
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, NoRelease> {
        let chains: BTreeSet<&(FeedId, TransactionId)> = chains.iter().collect();
        Ok(self
            .reports
            .iter()
            .filter(|report| {
                batches.contains(report.batch)
                    && chain(&report.event).is_some_and(|key| chains.contains(&key))
            })
            .cloned()
            .collect())
    }

    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        batches: Batches,
    ) -> Result<Vec<Recorded<QuoteEvent>>, NoRelease> {
        Ok(self
            .quotes
            .iter()
            .filter(|quote| {
                batches.contains(quote.batch)
                    && series.contains(quote.series)
                    && range.contains(quote.event.ordering_key().at)
            })
            .cloned()
            .collect())
    }
}

impl Source for Memory {
    /// Every version: a superset of the chains of `ids`.
    fn versions(&mut self, _ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, NoRelease> {
        Ok(self.versions.clone())
    }
}

/// An archive of releases in memory, by their last batch.
#[derive(Debug, Clone, Default)]
pub(crate) struct Releases(pub(crate) BTreeMap<BatchId, Memory>);

impl Archive for Releases {
    type Error = NoRelease;
    type Release<'a> = Memory;

    fn release(&mut self, last: BatchId) -> Result<Memory, NoRelease> {
        self.0.get(&last).cloned().ok_or(NoRelease(last))
    }
}
