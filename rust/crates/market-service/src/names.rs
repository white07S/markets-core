//! The naming loop: asks OpenFIGI for the names of the ISINs the store has queued, a batch per
//! request at the pace its limits allow, and records each answer (`market_store::names`), until
//! stopped.
//!
//! Nothing here holds up ingestion or readiness: a request or a store that fails is logged and
//! tried again later. A batch whose request failed lapses after its minute's claim and is asked
//! again; the loop waits a minute first, which also lets a rate limit (HTTP 429) reset. An ISIN
//! OpenFIGI fails alone is asked again in an hour.

use std::time::Duration;

use market_collector::{Http, HttpLimits, Stop};
use market_core::resolution::NamingSource;
use market_ingest::{OpenFigi, OpenFigiLimits};
use market_store::names::{self, Recorded};
use postgres::Client;

use crate::database::Database;
use crate::settings::Names;

/// How long the loop waits when no ISIN is due: a new ISIN is asked about within this.
const IDLE: Duration = Duration::from_secs(5);
/// How long it waits after a failed request or a store it cannot reach.
const AFTER_FAILURE: Duration = Duration::from_secs(60);

/// The time-outs of a request: well inside the minute a claim lasts.
const LIMITS: HttpLimits = HttpLimits {
    connect: Duration::from_secs(10),
    read: Duration::from_secs(30),
    total: Duration::from_secs(40),
    max_body: 16 << 20,
};

/// Counts of one request's answers, for the log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tally {
    named: u32,
    created: u32,
    already_named: u32,
    unknown: u32,
    held: u32,
    failed: u32,
    lost: u32,
}

/// Names until `stop`; the request in progress is finished and recorded first.
pub(crate) fn run(database: &Database, settings: &Names, user_agent: &str, stop: &Stop) {
    let http = Http::new(user_agent, LIMITS);
    let key = settings.key.clone();
    let mut source = OpenFigi::new(settings.url.clone(), |url: &str, body: &[u8]| {
        let headers: Vec<(&str, &str)> = key
            .as_deref()
            .map(|key| ("X-OPENFIGI-APIKEY", key))
            .into_iter()
            .collect();
        http.post_json(url, body, &headers)
    });
    let limits = OpenFigiLimits::new(settings.key.is_some());
    let mut client: Option<Client> = None;
    while !stop.wait(Duration::ZERO) {
        let session = match client.as_mut() {
            Some(session) if !session.is_closed() => session,
            Some(_) | None => match database.connect() {
                Ok(session) => client.insert(session),
                Err(error) => {
                    tracing::warn!(error = %error, retry_in_seconds = AFTER_FAILURE.as_secs(), "names: connecting");
                    if stop.wait(AFTER_FAILURE) {
                        break;
                    }
                    continue;
                }
            },
        };
        let pause = match step(session, &mut source, limits.batch) {
            Ok(Some(tally)) => {
                tracing::info!(
                    named = tally.named,
                    instruments_created = tally.created,
                    already_named = tally.already_named,
                    unknown = tally.unknown,
                    held = tally.held,
                    failed = tally.failed,
                    lost = tally.lost,
                    "names"
                );
                limits.interval
            }
            Ok(None) => IDLE,
            Err(Failure::Source(error)) => {
                tracing::warn!(error = %error, retry_in_seconds = AFTER_FAILURE.as_secs(), "names: OpenFIGI request failed");
                AFTER_FAILURE
            }
            Err(Failure::Store(error)) => {
                if matches!(error, names::NamesError::Database(_)) {
                    client = None;
                }
                tracing::warn!(error = %crate::describe(&error), retry_in_seconds = AFTER_FAILURE.as_secs(), "names: store");
                AFTER_FAILURE
            }
        };
        if stop.wait(pause) {
            break;
        }
    }
}

enum Failure<E> {
    Source(E),
    Store(names::NamesError),
}

impl<E> From<names::NamesError> for Failure<E> {
    fn from(error: names::NamesError) -> Self {
        Self::Store(error)
    }
}

/// One request: claims a batch, asks the source and records every answer. `None` when nothing
/// is due.
fn step<S: NamingSource>(
    client: &mut Client,
    source: &mut S,
    batch: usize,
) -> Result<Option<Tally>, Failure<S::Error>> {
    let Some(claim) = names::claim(client, batch)? else {
        return Ok(None);
    };
    let mut tally = Tally::default();
    if claim.isins.is_empty() {
        // Every ISIN claimed had been named by another source meanwhile.
        return Ok(Some(tally));
    }
    let answers = source.lookup_many(&claim.isins).map_err(Failure::Source)?;
    for (isin, answer) in claim.isins.iter().zip(answers) {
        match answer {
            Ok(answer) => match names::record(client, &claim, isin, &answer) {
                Ok(Recorded::Named { created, .. }) => {
                    tally.named = tally.named.saturating_add(1);
                    if created {
                        tally.created = tally.created.saturating_add(1);
                    }
                }
                Ok(Recorded::AlreadyNamed) => tally.already_named = tally.already_named.saturating_add(1),
                Ok(Recorded::Unknown) => tally.unknown = tally.unknown.saturating_add(1),
                Ok(Recorded::Held) => tally.held = tally.held.saturating_add(1),
                Ok(Recorded::Lost) => tally.lost = tally.lost.saturating_add(1),
                // The store refused this answer (a guard of the reference schema, say): the
                // others are still recorded, and this ISIN waits an hour rather than holding up
                // every batch it lands in.
                Err(error) if !client.is_closed() => {
                    tracing::warn!(isin = %isin, error = %crate::describe(&error), "names: the store refused the answer; asking again in an hour");
                    names::failed(client, &claim, isin)?;
                    tally.failed = tally.failed.saturating_add(1);
                }
                Err(error) => return Err(Failure::Store(error)),
            },
            Err(error) => {
                tracing::warn!(isin = %isin, error = %error, "names: OpenFIGI failed the lookup; asking again in an hour");
                names::failed(client, &claim, isin)?;
                tally.failed = tally.failed.saturating_add(1);
            }
        }
    }
    Ok(Some(tally))
}
