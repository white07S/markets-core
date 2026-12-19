//! Route A: requests answered from the recent store (`docs/DESIGN.md`, section 8).
//!
//! Each request reads in one snapshot of its own (read-only, REPEATABLE READ): the heads, the
//! rows and the reviews are of the same committed state, so the batch an answer names is the
//! one its rows are as of.
//!
//! Trade bars come from the serving tables when they hold exactly the answer: as of the visible
//! head Q, with every review that counts by Q applied by the projector, and a knowledge cutoff
//! that admits every version committed in the series' feeds. Otherwise, and for every other
//! answer, the rows are read and the answer computed ([`crate::compute`]). Both give the same
//! bars; the answer says which was read.

use market_core::{BatchId, FileVersionId, QuoteEvent, TradeEvent};
use market_engine::bars::minute_of;
use market_engine::knowledge::{Knowledge, Recorded, VersionRecord};
use market_store::recent::{ReadError, ReportClock, Snapshot};
use postgres::Client;

use crate::request::{Basis, Request, Resolution, SeriesSet, TimeRange, Version};
use crate::source::Source;
use crate::{Answer, QueryError, QuoteBarRow, QuoteRow, Read, TradeBarRow, TradeRow, compute};

impl Source for Snapshot<'_> {
    type Error = ReadError;

    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        upto: BatchId,
    ) -> Result<Vec<Recorded<TradeEvent>>, ReadError> {
        let clock = match basis {
            Basis::Effective => ReportClock::Bar,
            Basis::AsPublished => ReportClock::Published,
        };
        Snapshot::reports(self, &series.to_vec(), (range.start(), range.end()), clock, upto)
    }

    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        upto: BatchId,
    ) -> Result<Vec<Recorded<QuoteEvent>>, ReadError> {
        Snapshot::quotes(self, &series.to_vec(), (range.start(), range.end()), upto)
    }

    fn versions(&mut self, ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, ReadError> {
        Snapshot::versions(self, ids)
    }
}

/// The recent store, read through `client` with read access (`markets_read`).
pub struct RecentStore<'c> {
    client: &'c mut Client,
}

impl<'c> RecentStore<'c> {
    /// Reads through `client`.
    pub const fn new(client: &'c mut Client) -> Self {
        Self { client }
    }

    /// The effective trade bars of `request` rolled up to `resolution`, by series, start and
    /// key.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn trade_bars(
        &mut self,
        request: &Request,
        resolution: Resolution,
    ) -> Result<Answer<Vec<TradeBarRow>>, QueryError<ReadError>> {
        request.check_trade_bars(resolution)?;
        self.answer(request, |snapshot, upto, projected| {
            if !served(snapshot, request, upto, projected)? {
                let bars = compute::trade_bars(snapshot, request, resolution, upto)?;
                return Ok((Read::Events, bars));
            }
            let range = (request.range.start(), request.range.end());
            let minutes = snapshot
                .served_trade_minutes(&request.series.to_vec(), range)?
                .into_iter()
                .map(|(series, key, bar)| TradeBarRow {
                    series,
                    start: minute_of(bar.first),
                    key,
                    bar,
                })
                .collect();
            Ok((Read::Serving, compute::roll_up(minutes, resolution)?))
        })
    }

    /// The quote minute bars of `request`, by series, minute and key.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn quote_bars(
        &mut self,
        request: &Request,
    ) -> Result<Answer<Vec<QuoteBarRow>>, QueryError<ReadError>> {
        request.check_aligned(Resolution::MINUTE)?;
        self.answer(request, |snapshot, upto, _| {
            Ok((Read::Events, compute::quote_bars(snapshot, request, upto)?))
        })
    }

    /// The trade reports of `request` on its basis, in time order.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn trades(&mut self, request: &Request) -> Result<Answer<Vec<TradeRow>>, QueryError<ReadError>> {
        self.answer(request, |snapshot, upto, _| {
            Ok((Read::Events, compute::trades(snapshot, request, upto)?))
        })
    }

    /// The quotes of `request`, in the ordering key.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn quotes(&mut self, request: &Request) -> Result<Answer<Vec<QuoteRow>>, QueryError<ReadError>> {
        self.answer(request, |snapshot, upto, _| {
            Ok((Read::Events, compute::quotes(snapshot, request, upto)?))
        })
    }

    /// Opens a snapshot, checks the series exist, finds the batch to answer as of, and runs
    /// `body` with it and Q. Before any batch is visible, an unpinned request has an empty
    /// answer.
    fn answer<T: Default>(
        &mut self,
        request: &Request,
        body: impl FnOnce(&mut Snapshot<'_>, BatchId, BatchId) -> Result<(Read, T), QueryError<ReadError>>,
    ) -> Result<Answer<T>, QueryError<ReadError>> {
        let mut snapshot = Snapshot::open(self.client)?;
        let series = request.series.to_vec();
        let feeds = snapshot.feeds(&series)?;
        if let Some(unknown) = series.iter().find(|series| !feeds.contains_key(series)) {
            return Err(QueryError::UnknownSeries(*unknown));
        }
        let projected = snapshot.heads()?.projected;
        let (upto, visible) = match (request.version, projected) {
            (Version::Visible, None) => {
                snapshot.close()?;
                return Ok(Answer {
                    revision: None,
                    read: Read::Events,
                    data: T::default(),
                });
            }
            (Version::Visible, Some(visible)) => (visible, visible),
            (Version::Batch(requested), Some(visible)) if requested <= visible => (requested, visible),
            (Version::Batch(requested), visible) => {
                return Err(QueryError::NotVisible { requested, visible });
            }
        };
        let (read, data) = body(&mut snapshot, upto, visible)?;
        snapshot.close()?;
        Ok(Answer {
            revision: Some(upto),
            read,
            data,
        })
    }
}

/// Whether the serving tables hold exactly the answer as of `upto`: it is Q, the projector has
/// applied every review that counts by it, and the cutoff admits every version committed by it
/// in the series' feeds (so no correction or version is unknown at the cutoff).
fn served(
    snapshot: &mut Snapshot<'_>,
    request: &Request,
    upto: BatchId,
    projected: BatchId,
) -> Result<bool, ReadError> {
    if upto != projected || snapshot.reviews_pending(upto)? {
        return Ok(false);
    }
    match request.knowledge {
        Knowledge::Latest => Ok(true),
        Knowledge::Cutoff(_) => {
            let available = snapshot.feed_availability(&request.series.to_vec(), upto)?;
            Ok(request
                .knowledge
                .admits_all(available.latest, available.any_estimated))
        }
    }
}
