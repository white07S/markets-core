//! The composition root of `markets-engine`: one process that discovers, downloads and keeps a
//! feed's files (the scheduler of `market-ingest`, built by `market-collector`), commits them
//! through the batch ledger (head I) and projects them into the serving tables (head Q) of
//! `market-store`, with health and metrics over HTTP, logs as JSON lines, and a graceful stop.
//!
//! ```text
//! signals ─▶ stop ─┬─▶ collector: discover ─▶ download ─▶ keep ─▶ parse ─▶ ledger (I) ─┐ ring
//!                  └─▶ projector: project_next until Q = I, then wait for a ring ◀──────┘
//! http: /livez /readyz /metrics (heads, coverage, queue)
//! ```
//!
//! This is the one place that reads the clock (through `market_collector::SystemClock`), opens
//! sockets and starts threads; every thread is scoped and joined before [`run`] returns.

mod database;
mod health;
mod http;
mod ledger;
mod projector;
mod settings;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use market_collector::{Collector, Stop, SystemClock};
use market_ingest::{Clock, FileDate, Report};
use market_store::MigrationError;
use market_store::coverage::Reader;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

pub use database::Database;
pub use health::{Answer, Health, Phase};
pub use ledger::{Committed, StoreLedger};
pub use settings::{DEFAULT_PORT, Settings};

/// The longest pause between two attempts to reach the database at start.
const MAX_START_BACKOFF: Duration = Duration::from_secs(30);

/// Why the engine stopped other than when asked to.
#[derive(Debug)]
pub enum Failure {
    /// The TLS configuration could not be built.
    Tls(rustls::Error),
    /// The health and metrics address could not be bound.
    Listen(String),
    /// The signal handlers could not be installed.
    Signals(std::io::Error),
    /// A configured feed is not valid.
    Feed(market_core::IdError),
    /// The store's schema is not the one this build writes: not migrated, newer or changed.
    Schema(MigrationError),
    /// A worker panicked; the others were stopped.
    Worker(&'static str),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tls(error) => write!(f, "TLS: {error}"),
            Self::Listen(detail) => write!(f, "engine.host, engine.port: {detail}"),
            Self::Signals(error) => write!(f, "installing the signal handlers: {error}"),
            Self::Feed(error) => write!(f, "collector.feeds: {error}"),
            Self::Schema(error) => write!(f, "{error}; run `markets-engine migrate` with this build"),
            Self::Worker(name) => write!(f, "the {name} failed"),
        }
    }
}

impl std::error::Error for Failure {}

/// Brings the store's schema forward (`market_store::migrate`), as the database's owner.
///
/// # Errors
/// The database cannot be reached, or refuses the migration.
pub fn migrate(settings: &Settings) -> Result<(), Box<dyn std::error::Error>> {
    let database = Database::new(settings.database.clone())?;
    let mut client = database.connect()?;
    market_store::migrate(&mut client)?;
    Ok(())
}

/// Runs the engine until SIGTERM or SIGINT, or until a worker fails: [`run_until`] with a stop
/// that the first of those signals sets.
///
/// # Errors
/// [`Failure`]: the engine could not start, or a worker failed.
pub fn run(settings: &Settings) -> Result<(), Failure> {
    let stop = Stop::default();
    let mut signals = Signals::new([SIGTERM, SIGINT]).map_err(Failure::Signals)?;
    let handle = signals.handle();
    thread::scope(|scope| {
        scope.spawn(|| {
            if let Some(signal) = signals.forever().next() {
                tracing::info!(signal, "stopping on a signal");
                stop.stop();
            }
        });
        let result = run_until(settings, &stop);
        handle.close();
        result
    })
}

/// Runs the engine until `stop` is set, or until a worker fails.
///
/// At start it waits for the database (not ready meanwhile) and refuses a schema that is not
/// this build's. Once stopped it is no longer ready; the collector finishes its round (the files
/// it kept are committed) and the projector its batch, then the HTTP endpoints close. Anything
/// cut short by a harder stop is taken up again at the next start: the landing area and the
/// ledger hold everything that was kept.
///
/// # Errors
/// [`Failure`]: the engine could not start, or a worker failed.
pub fn run_until(settings: &Settings, stop: &Stop) -> Result<(), Failure> {
    let database = Database::new(settings.database.clone()).map_err(Failure::Tls)?;
    let server = tiny_http::Server::http(settings.listen)
        .map_err(|error| Failure::Listen(format!("cannot listen on {}: {error}", settings.listen)))?;
    let collector = Collector::new(&settings.collector).map_err(Failure::Feed)?;
    let committed = Committed::default();
    let store_ledger = StoreLedger::new(&database, &committed);
    let scheduler = collector.scheduler(&store_ledger);
    let health = Health::default();
    let http_stop = AtomicBool::new(false);
    tracing::info!(listen = %settings.listen, feeds = settings.collector.feeds.len(), "starting");

    thread::scope(|scope| {
        // Not ready from the moment a stop is asked for, and the projector need not finish its
        // wait for a commit.
        scope.spawn(|| {
            while !stop.wait(Duration::from_secs(3600)) {}
            health.set_phase(Phase::Stopping);
            committed.ring();
        });
        let http = scope.spawn(|| {
            http::serve(&server, &http_stop, &health, || {
                scrape(&database, &health, &scheduler.feed_usage())
            });
        });

        let result = match wait_for_store(&database, &health, stop) {
            Ok(true) => {
                health.set_phase(Phase::Running);
                tracing::info!("running");
                let workers = [
                    scope.spawn(|| {
                        let _guard = StopOnExit::new("collector", &health, stop, &committed);
                        let report = collector.run(&scheduler, stop, log_round);
                        tracing::info!(
                            committed = report.committed,
                            landed = report.landed,
                            "collector stopped"
                        );
                    }),
                    scope.spawn(|| {
                        let _guard = StopOnExit::new("projector", &health, stop, &committed);
                        projector::run(&database, &health, &committed, stop);
                        tracing::info!("projector stopped");
                    }),
                ];
                let mut result = Ok(());
                for (name, worker) in ["collector", "projector"].into_iter().zip(workers) {
                    if worker.join().is_err() {
                        result = Err(Failure::Worker(name));
                    }
                }
                result
            }
            Ok(false) => Ok(()),
            Err(error) => {
                health.set_phase(Phase::Failed);
                Err(Failure::Schema(error))
            }
        };
        // Ends the watcher above when the engine stops on its own (a failure).
        stop.stop();
        http_stop.store(true, Ordering::SeqCst);
        if http.join().is_err() {
            tracing::error!("the HTTP endpoints failed");
        }
        result
    })
}

/// Stops every worker when one ends, and marks the engine failed if it ended by a panic: a
/// worker runs until stopped, so one that returns or unwinds alone takes the others with it.
struct StopOnExit<'a> {
    name: &'static str,
    health: &'a Health,
    stop: &'a Stop,
    committed: &'a Committed,
}

impl<'a> StopOnExit<'a> {
    const fn new(name: &'static str, health: &'a Health, stop: &'a Stop, committed: &'a Committed) -> Self {
        Self {
            name,
            health,
            stop,
            committed,
        }
    }
}

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            tracing::error!(worker = self.name, "worker panicked; stopping");
            self.health.set_phase(Phase::Failed);
        } else {
            self.health.set_phase(Phase::Stopping);
        }
        self.stop.stop();
        self.committed.ring();
    }
}

/// Waits until the database answers and its schema is this build's: `Ok(true)`, or `Ok(false)`
/// when stopped first.
fn wait_for_store(database: &Database, health: &Health, stop: &Stop) -> Result<bool, MigrationError> {
    let mut backoff = Duration::from_secs(1);
    loop {
        let problem = match database.connect() {
            Ok(mut client) => match market_store::verify(&mut client) {
                Ok(()) => {
                    health.set_database(true);
                    return Ok(true);
                }
                Err(MigrationError::Database(error)) => error.to_string(),
                Err(refused) => return Err(refused),
            },
            Err(error) => error.to_string(),
        };
        tracing::warn!(error = %problem, retry_in_seconds = backoff.as_secs(), "waiting for the database");
        if stop.wait(backoff) {
            return Ok(false);
        }
        backoff = backoff.saturating_mul(2).min(MAX_START_BACKOFF);
    }
}

/// One scrape: the heads and each feed's day under one snapshot, with the scheduler's sample.
fn scrape(
    database: &Database,
    health: &Health,
    usage: &BTreeMap<market_core::FeedId, market_ingest::FeedUsage>,
) -> Result<String, String> {
    if health.phase() == Phase::Starting {
        return Err("starting".to_owned());
    }
    // The endpoints answer one request at a time: while the projector cannot reach the store, a
    // scrape answers at once rather than wait out a connection attempt and hold up /livez.
    if !health.ready().ok && health.phase() == Phase::Running {
        return Err("database unavailable".to_owned());
    }
    let now = SystemClock.now();
    let day = FileDate::utc(now);
    let database_error = |error: postgres::Error| format!("reading the store: {error}");
    let mut client = database.connect().map_err(database_error)?;
    let mut tx = client
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(database_error)?;
    // The scrape's deadline: a store too slow to answer fails the scrape, not the engine.
    tx.batch_execute("SET LOCAL statement_timeout = '5s'")
        .map_err(database_error)?;
    let mut reader = Reader(&mut tx);
    let mut feeds = BTreeMap::new();
    for (feed, live) in usage {
        let sample = reader
            .feed_day(feed, day, *live)
            .map_err(|error| format!("reading {feed}: {error}"))?;
        feeds.insert(feed.clone(), sample);
    }
    let body = market_engine::metrics::render(&mut reader, now, &feeds).map_err(|error| error.to_string())?;
    tx.commit().map_err(database_error)?;
    Ok(body)
}

fn log_round(report: &Report) {
    for failure in &report.failures {
        tracing::warn!(
            feed = %failure.feed,
            file = failure.name.as_ref().map(ToString::to_string),
            stage = ?failure.stage,
            message = %failure.message,
            "collector"
        );
    }
    tracing::info!(
        rounds = report.rounds,
        recovered = report.recovered,
        landed = report.landed,
        committed = report.committed,
        quarantined = report.quarantined,
        already_committed = report.already_committed,
        "round"
    );
}
