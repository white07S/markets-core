//! Answers computed from the rows of a [`Source`]: the reports found and every report of their
//! chains, the versions that count as of the revision and the knowledge cutoff, the trade chains
//! resolved over the reports that count, then rows or bars. The rules are `market-engine`'s;
//! this module only applies them to a request.

use std::collections::{BTreeMap, BTreeSet};

use market_core::{
    AvailableAt, FeedId, FileVersionId, QuoteEvent, SeriesId, TradeEvent, TransactionId, UtcNanos,
};
use market_engine::bars::{self, Effective, bar_time, minute_of};
use market_engine::knowledge::{self, Knowledge, Recorded, Revision};
use market_engine::lifecycle::TradeStatus;

use crate::request::{Basis, Request, Resolution};
use crate::source::{Batches, Source};
use crate::{QueryError, QuoteBarRow, QuoteRow, TradeBarRow, TradeRow};

/// The versions among `ids` that count as of `revision` under `knowledge`, with their
/// availability.
fn counted<S: Source>(
    source: &mut S,
    ids: impl Iterator<Item = FileVersionId>,
    revision: Revision,
    knowledge: &Knowledge,
) -> Result<BTreeMap<FileVersionId, AvailableAt>, QueryError<S::Error>> {
    let ids: Vec<FileVersionId> = ids.collect::<BTreeSet<_>>().into_iter().collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let versions = source.versions(&ids).map_err(QueryError::Source)?;
    Ok(knowledge::counted(&versions, revision, knowledge)?)
}

/// The time a report is found by on `basis`.
fn time_on(basis: Basis, report: &TradeEvent) -> UtcNanos {
    match basis {
        Basis::Effective => bar_time(report),
        Basis::AsPublished => report.ordering_key().at,
    }
}

/// The chain (feed and transaction id) of a report that has one.
fn chain(report: &TradeEvent) -> Option<(FeedId, TransactionId)> {
    let fields = report.fields();
    fields
        .transaction_id
        .as_ref()
        .map(|id| (fields.series.feed().clone(), id.clone()))
}

/// The reports of `batches` the request finds, and every report of `batches` of their chains,
/// whatever its series and time: a correction resolves over its whole chain.
fn reports<S: Source>(
    source: &mut S,
    request: &Request,
    batches: Batches,
) -> Result<Vec<Recorded<TradeEvent>>, QueryError<S::Error>> {
    let found = source
        .reports(&request.series, request.range, request.basis, batches)
        .map_err(QueryError::Source)?;
    let chains: BTreeSet<(FeedId, TransactionId)> =
        found.iter().filter_map(|report| chain(&report.event)).collect();
    let mut reports: Vec<Recorded<TradeEvent>> = found
        .into_iter()
        .filter(|report| chain(&report.event).is_none())
        .collect();
    if !chains.is_empty() {
        let chains: Vec<(FeedId, TransactionId)> = chains.into_iter().collect();
        reports.extend(source.chains(&chains, batches).map_err(QueryError::Source)?);
    }
    Ok(reports)
}

/// The trade reports of the request as of `revision`: on [`Basis::Effective`] the effective ones by
/// execution time, on [`Basis::AsPublished`] every report by publication time with its status.
/// In time order, then the ordering key.
///
/// # Errors
/// The source could not be read.
pub fn trades<S: Source>(
    source: &mut S,
    request: &Request,
    revision: Revision,
) -> Result<Vec<TradeRow>, QueryError<S::Error>> {
    let recorded = reports(source, request, Batches::through(revision.batch))?;
    let versions = recorded
        .iter()
        .map(|report| report.event.fields().source.file_version);
    let counted = counted(source, versions, revision, &request.knowledge)?;
    let known: Vec<(&Recorded<TradeEvent>, AvailableAt)> = recorded
        .iter()
        .filter(|report| report.batch <= revision.batch)
        .filter_map(|report| {
            counted
                .get(&report.event.fields().source.file_version)
                .map(|available| (report, *available))
        })
        .collect();
    let events: Vec<&TradeEvent> = known.iter().map(|(report, _)| &report.event).collect();
    let statuses = knowledge::statuses(&events);
    let mut rows: Vec<TradeRow> = known
        .into_iter()
        .zip(statuses)
        .filter(|((report, _), status)| {
            request.series.contains(report.series)
                && request.range.contains(time_on(request.basis, &report.event))
                && (request.basis == Basis::AsPublished || *status == TradeStatus::Effective)
        })
        .map(|((report, available), status)| TradeRow {
            series: report.series,
            status,
            batch: report.batch,
            available,
            report: report.event.clone(),
        })
        .collect();
    rows.sort_by_key(|row| (time_on(request.basis, &row.report), row.report.ordering_key()));
    Ok(rows)
}

/// The quotes of the request as of `revision`, in the ordering key.
///
/// # Errors
/// The source could not be read.
pub fn quotes<S: Source>(
    source: &mut S,
    request: &Request,
    revision: Revision,
) -> Result<Vec<QuoteRow>, QueryError<S::Error>> {
    let recorded = source
        .quotes(&request.series, request.range, Batches::through(revision.batch))
        .map_err(QueryError::Source)?;
    let versions = recorded
        .iter()
        .map(|quote| quote.event.fields().source.file_version);
    let counted = counted(source, versions, revision, &request.knowledge)?;
    let mut rows: Vec<QuoteRow> = recorded
        .into_iter()
        .filter(|quote| {
            quote.batch <= revision.batch
                && request.series.contains(quote.series)
                && request.range.contains(quote.event.ordering_key().at)
        })
        .filter_map(|quote: Recorded<QuoteEvent>| {
            counted
                .get(&quote.event.fields().source.file_version)
                .map(|available| QuoteRow {
                    series: quote.series,
                    batch: quote.batch,
                    available: *available,
                    quote: quote.event,
                })
        })
        .collect();
    rows.sort_by_key(|row| row.quote.ordering_key());
    Ok(rows)
}

/// The last quote of each series among the request's as of `revision` (by the ordering key),
/// by series.
///
/// # Errors
/// The source could not be read.
pub fn latest_quotes<S: Source>(
    source: &mut S,
    request: &Request,
    revision: Revision,
) -> Result<Vec<QuoteRow>, QueryError<S::Error>> {
    let rows = quotes(source, request, revision)?;
    Ok(last_of_each_series(
        rows,
        |row| row.series,
        |row| row.quote.ordering_key(),
    ))
}

/// The effective report of each series published last (by the ordering key, as the projector
/// keeps its latest trade) among the request's trades on its basis as of `revision`, by series.
///
/// # Errors
/// The source could not be read.
pub fn latest_trades<S: Source>(
    source: &mut S,
    request: &Request,
    revision: Revision,
) -> Result<Vec<TradeRow>, QueryError<S::Error>> {
    let rows = trades(source, request, revision)?
        .into_iter()
        .filter(|row| row.status == TradeStatus::Effective)
        .collect();
    Ok(last_of_each_series(
        rows,
        |row| row.series,
        |row| row.report.ordering_key(),
    ))
}

/// The row of each series with the greatest `key`, by series.
fn last_of_each_series<R, K: Ord>(
    rows: Vec<R>,
    series: impl Fn(&R) -> SeriesId,
    key: impl Fn(&R) -> K,
) -> Vec<R> {
    let mut last: BTreeMap<SeriesId, R> = BTreeMap::new();
    for row in rows {
        match last.get(&series(&row)) {
            Some(held) if key(held) >= key(&row) => {}
            Some(_) | None => {
                last.insert(series(&row), row);
            }
        }
    }
    last.into_values().collect()
}

/// The effective trade bars of the request as of `revision`, rolled up to `resolution`, by series,
/// start and key.
///
/// # Errors
/// The request is not one for trade bars, the source could not be read, or a sum does not fit.
pub fn trade_bars<S: Source>(
    source: &mut S,
    request: &Request,
    resolution: Resolution,
    revision: Revision,
) -> Result<Vec<TradeBarRow>, QueryError<S::Error>> {
    request.check_trade_bars(resolution)?;
    let rows = trades(source, request, revision)?;
    let mut minutes: BTreeMap<(SeriesId, UtcNanos), Vec<Effective<'_>>> = BTreeMap::new();
    for row in &rows {
        minutes
            .entry((row.series, minute_of(bar_time(&row.report))))
            .or_default()
            .push(Effective {
                report: &row.report,
                available: row.available.at,
            });
    }
    let mut bars = Vec::new();
    for ((series, start), trades) in minutes {
        for (key, bar) in bars::trade_bars(start, &trades)? {
            bars.push(TradeBarRow {
                series,
                start,
                key,
                bar,
            });
        }
    }
    roll_up(bars, resolution)
}

/// Minute bars merged into bars of `resolution`, by series, start and key. Any input order.
pub(crate) fn roll_up<E>(
    mut minutes: Vec<TradeBarRow>,
    resolution: Resolution,
) -> Result<Vec<TradeBarRow>, QueryError<E>> {
    if resolution == Resolution::MINUTE {
        minutes.sort_by(|a, b| (a.series, a.start, &a.key).cmp(&(b.series, b.start, &b.key)));
        return Ok(minutes);
    }
    // Merge in time order: the earlier bar's open, the later bar's close.
    minutes.sort_by_key(|minute| minute.start);
    let mut bars: BTreeMap<(SeriesId, UtcNanos, _), market_engine::bars::TradeBar> = BTreeMap::new();
    for minute in minutes {
        let start = resolution
            .bar_of(minute.start)
            .ok_or(crate::request::RequestError::Unaligned)?;
        let slot = (minute.series, start, minute.key);
        let bar = match bars.get(&slot) {
            Some(bar) => bar.merge(&minute.bar)?,
            None => minute.bar,
        };
        bars.insert(slot, bar);
    }
    Ok(bars
        .into_iter()
        .map(|((series, start, key), bar)| TradeBarRow {
            series,
            start,
            key,
            bar,
        })
        .collect())
}

/// The quote bars of the request as of `revision`, one per series, minute and key. Quote bars are
/// minutes only: `market-engine` has no roll-up of quote bars yet.
///
/// # Errors
/// The range is not on minutes, the source could not be read, or a sum does not fit.
pub fn quote_bars<S: Source>(
    source: &mut S,
    request: &Request,
    revision: Revision,
) -> Result<Vec<QuoteBarRow>, QueryError<S::Error>> {
    request.check_aligned(Resolution::MINUTE)?;
    let rows = quotes(source, request, revision)?;
    let mut minutes: BTreeMap<(SeriesId, UtcNanos), Vec<&QuoteEvent>> = BTreeMap::new();
    for row in &rows {
        minutes
            .entry((row.series, minute_of(row.quote.ordering_key().at)))
            .or_default()
            .push(&row.quote);
    }
    let mut bars = Vec::new();
    for ((series, start), quotes) in minutes {
        for (key, bar) in bars::quote_bars(start, &quotes)? {
            bars.push(QuoteBarRow {
                series,
                start,
                key,
                bar,
            });
        }
    }
    Ok(bars)
}
