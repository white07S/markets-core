//! The projector's loop: applies committed batches one transaction at a time until Q reaches I,
//! then waits for the next commit (or a short poll), until stopped.
//!
//! Every error is retried, after a pause that doubles up to a minute: the store keeps Q and the
//! tables as the last applied batch left them (`market_store::projector`), so a retry is safe. A
//! batch that keeps failing stops the projection there, visible as I − Q in the metrics and in
//! the log.

use std::time::Duration;

use market_collector::Stop;
use market_store::projector::{self, ProjectError, Step};
use postgres::Client;

use crate::database::Database;
use crate::health::Health;
use crate::ledger::Committed;

/// How long the projector waits for a commit before it looks again (another writer, or a review
/// of a replacement, can also give it work).
const POLL: Duration = Duration::from_secs(1);
/// The first pause after an error, doubled after each further one up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Projects until `stop`; the batch in progress is finished (or rolled back) first.
pub(crate) fn run(database: &Database, health: &Health, committed: &Committed, stop: &Stop) {
    let mut client: Option<Client> = None;
    let mut backoff = FIRST_BACKOFF;
    while !stop.wait(Duration::ZERO) {
        let session = match client.as_mut() {
            Some(session) if !session.is_closed() => session,
            Some(_) | None => match database.connect() {
                Ok(session) => client.insert(session),
                Err(error) => {
                    health.set_database(false);
                    tracing::warn!(error = %error, retry_in_seconds = backoff.as_secs(), "projector: connecting");
                    if stop.wait(backoff) {
                        break;
                    }
                    backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
                    continue;
                }
            },
        };
        // Read before the step: only a step that began after recovery proves the backlog done.
        let recovered = health.recovered();
        match projector::project_next(session) {
            Ok(Step::Projected(revision)) => {
                health.set_database(true);
                backoff = FIRST_BACKOFF;
                tracing::info!(
                    batch = revision.batch.get(),
                    reviews = revision.reviews,
                    "projected"
                );
            }
            Ok(Step::Reviewed(revision)) => {
                health.set_database(true);
                backoff = FIRST_BACKOFF;
                tracing::info!(
                    batch = revision.batch.get(),
                    reviews = revision.reviews,
                    "reviews applied"
                );
            }
            Ok(Step::UpToDate(_)) => {
                health.set_database(true);
                health.up_to_date(recovered);
                backoff = FIRST_BACKOFF;
                committed.wait(POLL);
            }
            Err(error) => {
                if matches!(error, ProjectError::Database(_)) {
                    health.set_database(false);
                    client = None;
                }
                tracing::error!(error = %crate::describe(&error), retry_in_seconds = backoff.as_secs(), "projector: batch not applied");
                if stop.wait(backoff) {
                    break;
                }
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
            }
        }
    }
}
