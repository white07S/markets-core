//! The uploader's loop: a round of `market_originals::upload_pending` every collector round,
//! until stopped. A round goes through every original whose upload is not verified, so one
//! that failed is tried again in the next; the store's errors end a round, and its session is
//! opened again for the next.

use std::time::Duration;

use market_collector::{Stop, SystemClock};
use market_ingest::{Clock, Landing};
use market_originals::{BucketError, S3};
use market_store::originals::UploadsError;
use postgres::Client;

use crate::database::Database;
use crate::settings::S3Settings;

/// How long one request to the bucket may take, the upload of a file's bytes included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The bucket `settings` describe.
///
/// # Errors
/// [`BucketError::Endpoint`] when the endpoint is not one the client can use.
pub(crate) fn bucket(settings: &S3Settings) -> Result<S3, BucketError> {
    S3::new(
        &settings.endpoint,
        &settings.bucket,
        &settings.region,
        (settings.access_key_id.clone(), settings.secret_access_key.clone()),
        REQUEST_TIMEOUT,
    )
}

/// Uploads until `stop`, a round every `pause`; the original in progress is finished first.
pub(crate) fn run(database: &Database, landing: &Landing, mut bucket: S3, pause: Duration, stop: &Stop) {
    let mut client: Option<Client> = None;
    loop {
        let session = match client.as_mut() {
            Some(session) if !session.is_closed() => Some(session),
            Some(_) | None => match database.connect() {
                Ok(session) => Some(client.insert(session)),
                Err(error) => {
                    tracing::warn!(error = %error, "uploader: connecting");
                    None
                }
            },
        };
        if let Some(session) = session {
            let round = market_originals::upload_pending(
                session,
                landing,
                &mut bucket,
                || SystemClock.now(),
                || stop.wait(Duration::ZERO),
            );
            match round {
                Ok(round) => {
                    for (pending, failure) in &round.failures {
                        tracing::warn!(
                            feed = %pending.feed,
                            file = %pending.name,
                            file_version = pending.id.get(),
                            error = %crate::describe(failure),
                            "original not uploaded"
                        );
                    }
                    if round.uploaded > 0 || !round.failures.is_empty() || round.cut_short {
                        tracing::info!(
                            uploaded = round.uploaded,
                            failed = round.failures.len(),
                            claimed_elsewhere = round.claimed_elsewhere,
                            cut_short = round.cut_short,
                            "upload round"
                        );
                    }
                }
                Err(error) => {
                    if matches!(error, UploadsError::Database(_)) {
                        client = None;
                    }
                    tracing::error!(error = %crate::describe(&error), "uploader: round ended");
                }
            }
        }
        if stop.wait(pause) {
            break;
        }
    }
}
