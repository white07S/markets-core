//! Requests answered from the recent store and, for the batches up to the release head B, the
//! archive (`docs/DESIGN.md`, section 8).
//!
//! Each request reads in one snapshot of its own (read-only, REPEATABLE READ): the heads, the
//! rows and the reviews are of the same committed state, so the revision an answer names is the
//! one its rows are as of, and the release it reads is the one B named in that state.
//!
//! Without a release every row comes from the recent store (route A). Trade bars then come from
//! the serving tables when they hold exactly the answer: the revision the tables are at (Q and the
//! reviews the projector applied) has the answer's batch and the reviews that count at it, and a
//! knowledge cutoff admits every version committed or reviewed in the series' feeds. Otherwise, and for every other answer,
//! the rows are read and the answer computed ([`crate::compute`]). Both give the same bars; the
//! answer says which was read. With a release, the rows up to B come from it and the rest from
//! the recent store (route C, or route B when the revision is not after B), and the answer is
//! computed.

use market_core::{BatchId, FeedId, FileVersionId, QuoteEvent, TradeEvent, TransactionId};
use market_engine::bars::minute_of;
use market_engine::knowledge::{Knowledge, Recorded, Revision, VersionRecord};
use market_store::recent::{ReadError, ReportClock, Snapshot};
use postgres::Client;

use crate::request::{Basis, Request, Resolution, SeriesSet, TimeRange, Version};
use crate::route::{Archive, NoArchive, RouteError, Routed};
use crate::source::{Batches, Rows, Source};
use crate::{Answer, QueryError, QuoteBarRow, QuoteRow, Read, TradeBarRow, TradeRow, compute};

fn bounds(batches: Batches) -> (Option<BatchId>, BatchId) {
    (batches.after(), batches.last())
}

impl Rows for Snapshot<'_> {
    type Error = ReadError;

    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, ReadError> {
        let clock = match basis {
            Basis::Effective => ReportClock::Bar,
            Basis::AsPublished => ReportClock::Published,
        };
        Snapshot::reports(
            self,
            &series.to_vec(),
            (range.start(), range.end()),
            clock,
            bounds(batches),
        )
    }

    fn chains(
        &mut self,
        chains: &[(FeedId, TransactionId)],
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, ReadError> {
        Snapshot::chain_reports(self, chains, bounds(batches))
    }

    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        batches: Batches,
    ) -> Result<Vec<Recorded<QuoteEvent>>, ReadError> {
        Snapshot::quotes(
            self,
            &series.to_vec(),
            (range.start(), range.end()),
            bounds(batches),
        )
    }
}

impl Source for Snapshot<'_> {
    fn versions(&mut self, ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, ReadError> {
        Snapshot::versions(self, ids)
    }
}

/// Why a [`Store`] did not answer.
pub type StoreError<A> = QueryError<RouteError<<A as Archive>::Error, ReadError>>;

/// The source of one request to a [`Store`].
type Planned<'s, 'c, A> = Routed<<A as Archive>::Release<'s>, &'s mut Snapshot<'c>>;

/// The recent store, read through `client` with read access (`markets_read`), and the archive
/// when there is one.
pub struct Store<'c, A = NoArchive> {
    client: &'c mut Client,
    archive: Option<A>,
}

impl<'c> Store<'c> {
    /// Reads every row from the recent store through `client`.
    pub const fn new(client: &'c mut Client) -> Self {
        Self {
            client,
            archive: None,
        }
    }
}

impl<'c, A: Archive> Store<'c, A> {
    /// Reads through `client`, and the batches up to B from `archive`'s release.
    pub const fn with_archive(client: &'c mut Client, archive: A) -> Self {
        Self {
            client,
            archive: Some(archive),
        }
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
    ) -> Result<Answer<Vec<TradeBarRow>>, StoreError<A>> {
        request.check_trade_bars(resolution)?;
        self.answer(request, |source, revision, serving| {
            if let Some(snapshot) = source.recent_only()
                && served(snapshot, request, revision, serving).map_err(recent)?
            {
                let range = (request.range.start(), request.range.end());
                let minutes = snapshot
                    .served_trade_minutes(&request.series.to_vec(), range)
                    .map_err(recent)?
                    .into_iter()
                    .map(|(series, key, bar)| TradeBarRow {
                        series,
                        start: minute_of(bar.first),
                        key,
                        bar,
                    })
                    .collect();
                return Ok((Read::Serving, compute::roll_up(minutes, resolution)?));
            }
            let bars = compute::trade_bars(source, request, resolution, revision)?;
            Ok((Read::Events, bars))
        })
    }

    /// The quote minute bars of `request`, by series, minute and key.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn quote_bars(&mut self, request: &Request) -> Result<Answer<Vec<QuoteBarRow>>, StoreError<A>> {
        request.check_aligned(Resolution::MINUTE)?;
        self.answer(request, |source, revision, _| {
            Ok((Read::Events, compute::quote_bars(source, request, revision)?))
        })
    }

    /// The trade reports of `request` on its basis, in time order.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn trades(&mut self, request: &Request) -> Result<Answer<Vec<TradeRow>>, StoreError<A>> {
        self.answer(request, |source, revision, _| {
            Ok((Read::Events, compute::trades(source, request, revision)?))
        })
    }

    /// The quotes of `request`, in the ordering key.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn quotes(&mut self, request: &Request) -> Result<Answer<Vec<QuoteRow>>, StoreError<A>> {
        self.answer(request, |source, revision, _| {
            Ok((Read::Events, compute::quotes(source, request, revision)?))
        })
    }

    /// The last quote of each series among `request`'s, by series.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn latest_quotes(&mut self, request: &Request) -> Result<Answer<Vec<QuoteRow>>, StoreError<A>> {
        self.answer(request, |source, revision, _| {
            Ok((Read::Events, compute::latest_quotes(source, request, revision)?))
        })
    }

    /// The effective report of each series published last among `request`'s trades, by series.
    ///
    /// # Errors
    /// See [`QueryError`].
    pub fn latest_trades(&mut self, request: &Request) -> Result<Answer<Vec<TradeRow>>, StoreError<A>> {
        self.answer(request, |source, revision, _| {
            Ok((Read::Events, compute::latest_trades(source, request, revision)?))
        })
    }

    /// Opens a snapshot, checks the series exist, finds the revision to answer as of, opens the
    /// release B names when there is an archive, and runs `body` with the routed source, the
    /// revision, and the revision the serving tables are at (Q and the reviews the projector
    /// applied). Before any batch is visible, an unpinned request has an empty answer.
    fn answer<T: Default>(
        &mut self,
        request: &Request,
        body: impl FnOnce(&mut Planned<'_, '_, A>, Revision, Revision) -> Result<(Read, T), StoreError<A>>,
    ) -> Result<Answer<T>, StoreError<A>> {
        let mut snapshot = Snapshot::open(self.client).map_err(recent)?;
        let series = request.series.to_vec();
        let feeds = snapshot.feeds(&series).map_err(recent)?;
        if let Some(unknown) = series.iter().find(|series| !feeds.contains_key(series)) {
            return Err(QueryError::UnknownSeries(*unknown));
        }
        let heads = snapshot.heads().map_err(recent)?;
        let visible = heads.projected.map(|batch| Revision {
            batch,
            reviews: heads.reviewed,
        });
        let (revision, serving) = match (request.version, visible.zip(heads.serving())) {
            (Version::Visible, None) => {
                snapshot.close().map_err(recent)?;
                return Ok(Answer {
                    revision: None,
                    released: None,
                    read: Read::Events,
                    data: T::default(),
                });
            }
            (Version::Visible, Some((visible, serving))) => (visible, serving),
            (Version::Pinned(requested), Some((visible, serving)))
                if requested.batch <= visible.batch && requested.reviews <= visible.reviews =>
            {
                (requested, serving)
            }
            (Version::Pinned(requested), _) => {
                return Err(QueryError::NotVisible { requested, visible });
            }
        };
        let release = match (self.archive.as_mut(), heads.released) {
            (Some(archive), Some(last)) => Some((
                archive
                    .release(last)
                    .map_err(|error| QueryError::Source(RouteError::Archive(error)))?,
                last,
            )),
            (Some(_) | None, _) => None,
        };
        let released = release.as_ref().map(|(_, last)| *last);
        let (read, data) = {
            let mut source = Routed::new(release, &mut snapshot);
            body(&mut source, revision, serving)?
        };
        snapshot.close().map_err(recent)?;
        Ok(Answer {
            revision: Some(revision),
            released,
            read,
            data,
        })
    }
}

/// A failure of the recent store.
const fn recent<A>(error: ReadError) -> QueryError<RouteError<A, ReadError>> {
    QueryError::Source(RouteError::Recent(error))
}

/// Whether the serving tables, at revision `serving`, hold exactly the answer as of `revision`:
/// the same batch and the same reviews counting (the tables' are the first `serving.reviews`
/// recorded, all counting by their batch), and a cutoff that admits every version committed or
/// reviewed by then in the series' feeds (so no correction or version is unknown at the cutoff).
fn served(
    snapshot: &mut Snapshot<'_>,
    request: &Request,
    revision: Revision,
    serving: Revision,
) -> Result<bool, ReadError> {
    if revision.batch != serving.batch || snapshot.reviews_counting(revision)? != serving.reviews {
        return Ok(false);
    }
    match request.knowledge {
        Knowledge::Latest => Ok(true),
        Knowledge::Cutoff(_) => {
            let available = snapshot.feed_availability(&request.series.to_vec(), revision.batch)?;
            Ok(request
                .knowledge
                .admits_all(available.latest, available.any_estimated))
        }
    }
}
