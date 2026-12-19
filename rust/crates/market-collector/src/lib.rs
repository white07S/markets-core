//! The collector's part of the composition: reads `markets.toml`, builds the HTTP client, the
//! clock, the DMD adapters and the landing area, and runs the scheduler of `market-ingest` with a
//! ledger the caller supplies (`markets-engine`, in `market-service`, supplies the batch ledger).
//!
//! Every port here is blocking (HTTP, the file system, the PostgreSQL client), so the scheduler
//! runs on threads it owns and joins; no async runtime is started.

pub mod document;
mod http;
mod settings;

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use market_core::{IdError, UtcNanos};
use market_ingest::{Clock, Dmd, Landing, Ledger, Report, Scheduler, Source};

pub use http::{Http, HttpLimits};
pub use settings::{DEFAULT_DMD_URL, DEFAULT_USER_AGENT, Settings, SettingsError, http_url, local_path};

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

/// The collector's parts, built from the settings: one DMD adapter per configured feed over one
/// HTTP client, the landing area at `originals.dir`, the clock and the limits. It builds the
/// [`Scheduler`] for a ledger the caller supplies, which the caller may also sample (its queue
/// and discovery times, for metrics) while [`Collector::run`] drives it.
#[derive(Debug)]
pub struct Collector {
    sources: Vec<Source<Dmd<Http>>>,
    landing: Landing,
    clock: SystemClock,
    settings: Settings,
}

impl Collector {
    /// The collector `settings` describe.
    ///
    /// # Errors
    /// A feed id that is not valid (never for the built-in feeds).
    pub fn new(settings: &Settings) -> Result<Self, IdError> {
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
        Ok(Self {
            sources,
            landing: Landing::new(&settings.originals_dir),
            clock: SystemClock,
            settings: settings.clone(),
        })
    }

    /// The scheduler over these feeds, committing into `ledger`.
    #[must_use]
    pub fn scheduler<'a, L: Ledger>(&'a self, ledger: &'a L) -> Scheduler<'a, Dmd<Http>, L, SystemClock> {
        Scheduler::new(
            &self.sources,
            &self.landing,
            ledger,
            &self.clock,
            self.settings.limits,
        )
    }

    /// Runs `scheduler` until `stop`: recovery from the landing area, then a round every
    /// `collector.round_seconds`, each round's report given to `on_round`. On stop, the files
    /// already kept are committed before this returns.
    pub fn run<L: Ledger>(
        &self,
        scheduler: &Scheduler<'_, Dmd<Http>, L, SystemClock>,
        stop: &Stop,
        mut on_round: impl FnMut(&Report),
    ) -> Report {
        scheduler.run(|report| {
            on_round(report);
            !stop.wait(self.settings.round)
        })
    }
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
