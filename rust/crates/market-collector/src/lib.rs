//! The collector's composition root: reads `markets.toml`, builds the HTTP client, the clock,
//! the DMD adapters and the landing area, and runs the scheduler of `market-ingest` with a
//! ledger the caller supplies.
//!
//! Every port here is blocking (HTTP, the file system, the PostgreSQL client), so the scheduler
//! runs on threads it owns and joins; no async runtime is started.

mod http;
mod settings;

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use market_core::{IdError, UtcNanos};
use market_ingest::{Clock, Dmd, Landing, Ledger, Report, Scheduler, Source};

pub use http::{Http, HttpLimits};
pub use settings::{DEFAULT_DMD_URL, DEFAULT_USER_AGENT, Settings, SettingsError};

/// The system's clock: the one place the collector reads the time.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "the clock adapter of the composition root"
    )]
    fn now(&self) -> UtcNanos {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        UtcNanos::from_nanos(i64::try_from(since.as_nanos()).unwrap_or(i64::MAX))
    }
}

/// A stop signal: set once (on SIGTERM, say), seen by the wait between rounds.
#[derive(Debug, Default)]
pub struct Stop {
    stopped: Mutex<bool>,
    changed: Condvar,
}

impl Stop {
    /// Asks the collector to stop after the current round.
    pub fn stop(&self) {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    /// Waits up to `pause`; true if stopped.
    #[must_use]
    pub fn wait(&self, pause: Duration) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        let (stopped, _) = self
            .changed
            .wait_timeout_while(stopped, pause, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner);
        *stopped
    }
}

/// Collects the configured feeds into `ledger` until `stop`: recovery from the landing area,
/// then a round every `collector.round_seconds`, each round's report given to `on_round`. On
/// stop, the files already kept are committed before this returns.
///
/// # Errors
/// A feed id that is not valid (never for the built-in feeds).
pub fn collect<L: Ledger>(
    settings: &Settings,
    ledger: &L,
    stop: &Stop,
    mut on_round: impl FnMut(&Report),
) -> Result<Report, IdError> {
    let http = Http::new(&settings.user_agent, HttpLimits::default());
    let sources = settings
        .feeds
        .iter()
        .map(|feed| {
            Ok(Source {
                feed: feed.feed()?.id,
                adapter: Dmd::new(&settings.dmd_url, feed, http.clone())?,
            })
        })
        .collect::<Result<Vec<_>, IdError>>()?;
    let landing = Landing::new(&settings.originals_dir);
    let clock = SystemClock;
    let scheduler = Scheduler::new(&sources, &landing, ledger, &clock, settings.limits);
    Ok(scheduler.run(|report| {
        on_round(report);
        !stop.wait(settings.round)
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::Stop;

    #[test]
    fn a_stop_ends_the_wait_between_rounds() {
        let stop = Stop::default();
        assert!(!stop.wait(Duration::ZERO));
        stop.stop();
        assert!(
            stop.wait(Duration::from_secs(3600)),
            "returns at once once stopped"
        );
    }
}
