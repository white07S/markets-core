//! The composition root of `markets-engine`: one process that discovers, downloads and keeps a
//! feed's files (the scheduler of `market-ingest`, built by `market-collector`), commits them
//! through the batch ledger (head I) and projects them into the serving tables (head Q) of
//! `market-store`, with health and metrics over HTTP, logs as JSON lines, and a graceful stop.
//!
//! ```text
//! signals ─▶ stop ─┬─▶ collector: discover ─▶ download ─▶ keep ─▶ parse ─▶ ledger (I) ─┐ ring
//!                  ├─▶ projector: project_next until Q = I, then wait for a ring ◀──────┘
//!                  └─▶ namer: queued ISINs ─▶ OpenFIGI ─▶ names in `ref`
//! http: /livez /readyz /metrics (heads, coverage, queue)
//! ```
//!
//! This is the one place that reads the clock (through `market_collector::SystemClock`), opens
//! sockets and starts threads; every thread is scoped and joined before [`run`] returns.

mod database;
mod health;
mod http;
mod ledger;
mod names;
mod projector;
mod settings;
mod uploader;

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use market_collector::{Collector, Stop, SystemClock};
use market_ingest::{Clock, FileDate, Landing, Report};
use market_store::MigrationError;
use market_store::coverage::Reader;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

pub use database::{ConnectError, Database};
pub use health::{Answer, Health, Phase};
pub use ledger::{Committed, StoreLedger};
pub use settings::{DEFAULT_PORT, Names, S3Settings, Settings};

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
    /// The connection was refused in a way no retry changes: by the PostgreSQL client as
    /// configured (a password the server asks for and the configuration does not give, say), or
    /// by the server (a wrong password, an unknown role or database, no right to connect).
    Connection(String),
    /// The bucket of `[s3]` could not be set up.
    Bucket(market_originals::BucketError),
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
            Self::Connection(error) => write!(f, "database.url, database.password_env: {error}"),
            Self::Bucket(error) => write!(f, "s3: {error}"),
            Self::Worker(name) => write!(f, "the {name} failed"),
        }
    }
}

impl std::error::Error for Failure {}

/// An error with every cause under it, `outer: inner: innermost`. The PostgreSQL client's own
/// text stops at its kind ("db error", "invalid configuration"), which says too little to act on;
/// none of its causes holds the password.
#[must_use]
pub fn describe(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        let more = inner.to_string();
        if !text.ends_with(&more) {
            text.push_str(": ");
            text.push_str(&more);
        }
        cause = inner.source();
    }
    text
}

/// Brings the store's schema forward (`market_store::migrate`), as the database's owner.
///
/// # Errors
/// The database cannot be reached, or refuses the migration.
pub fn migrate(settings: &Settings) -> Result<(), Box<dyn std::error::Error>> {
    let database = Database::new(settings.database.clone(), settings.database_ca.clone(), None)?;
    let mut client = database.connect()?;
    market_store::migrate(&mut client)?;
    Ok(())
}

/// Records the line digest of every trade report stored without one
/// (`market_store::digests::backfill`), under the engine's own login, while the engine runs or
/// not: `markets-engine backfill-digests`, before raw lines are dropped.
///
/// # Errors
/// The connection or the backfill failed; what was written stays, and running it again goes on.
pub fn backfill_digests(
    settings: &Settings,
) -> Result<market_store::digests::Backfilled, Box<dyn std::error::Error>> {
    let database = Database::new(settings.database.clone(), settings.database_ca.clone(), None)?;
    let mut client = database.connect()?;
    Ok(market_store::digests::backfill(&mut client)?)
}

/// Asks the engine `settings` describe whether it is ready (`GET /readyz`), where those settings
/// say it listens: `markets-engine ready`, the probe of a container's health check, so the probe
/// follows `engine.host` and `engine.port` instead of repeating them.
///
/// # Errors
/// Not ready (`/readyz: 503 starting`, say), or no answer within three seconds.
pub fn probe_ready(settings: &Settings) -> Result<(), String> {
    let address = probe_address(settings.listen);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .into();
    let mut response = agent
        .get(format!("http://{address}/readyz"))
        .call()
        .map_err(|error| format!("/readyz on {address}: {error}"))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(1024)
        .read_to_string()
        .unwrap_or_default();
    if status == 200 {
        Ok(())
    } else {
        Err(format!("/readyz: {status} {}", body.trim()))
    }
}

/// Where a probe on the same host reaches a listener bound to `listen`: the loopback address of
/// its family when it listens on every interface, otherwise the address itself.
#[must_use]
pub fn probe_address(listen: SocketAddr) -> SocketAddr {
    match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => SocketAddr::from((Ipv4Addr::LOCALHOST, listen.port())),
        IpAddr::V6(ip) if ip.is_unspecified() => SocketAddr::from((Ipv6Addr::LOCALHOST, listen.port())),
        IpAddr::V4(_) | IpAddr::V6(_) => listen,
    }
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
    let database = Database::new(
        settings.database.clone(),
        settings.database_ca.clone(),
        Some(database::STATEMENT_TIMEOUT),
    )
    .map_err(Failure::Tls)?;
    let server = tiny_http::Server::http(settings.listen)
        .map_err(|error| Failure::Listen(format!("cannot listen on {}: {error}", settings.listen)))?;
    let collector = Collector::new(&settings.collector).map_err(Failure::Feed)?;
    let bucket = settings
        .s3
        .as_ref()
        .map(uploader::bucket)
        .transpose()
        .map_err(Failure::Bucket)?;
    let landing = Landing::new(settings.collector.originals_dir.clone());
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
            let scrape_database = database.clone();
            http::serve(
                &server,
                &http_stop,
                &health,
                || {
                    health.scrape()?;
                    Ok(scheduler.feed_usage())
                },
                move |usage| scrape(&scrape_database, &usage),
            );
        });

        let result = match wait_for_store(&database, &health, stop) {
            Ok(true) => {
                health.set_phase(Phase::Running);
                tracing::info!("running");
                let mut workers = vec![
                    (
                        "collector",
                        scope.spawn(|| {
                            let _guard = StopOnExit::new("collector", &health, stop, &committed);
                            let report = collector.run(&scheduler, stop, |report| {
                                log_round(report);
                                health.round_done(report);
                            });
                            tracing::info!(
                                committed = report.committed,
                                landed = report.landed,
                                "collector stopped"
                            );
                        }),
                    ),
                    (
                        "projector",
                        scope.spawn(|| {
                            let _guard = StopOnExit::new("projector", &health, stop, &committed);
                            projector::run(&database, &health, &committed, stop);
                            tracing::info!("projector stopped");
                        }),
                    ),
                    (
                        "namer",
                        scope.spawn(|| {
                            let _guard = StopOnExit::new("namer", &health, stop, &committed);
                            names::run(&database, &settings.names, &settings.collector.user_agent, stop);
                            tracing::info!("namer stopped");
                        }),
                    ),
                ];
                if let Some(bucket) = bucket {
                    let (database, landing, health, committed) = (&database, &landing, &health, &committed);
                    workers.push((
                        "uploader",
                        scope.spawn(move || {
                            let _guard = StopOnExit::new("uploader", health, stop, committed);
                            uploader::run(database, landing, bucket, settings.collector.round, stop);
                            tracing::info!("uploader stopped");
                        }),
                    ));
                } else {
                    tracing::warn!(
                        "no [s3] section: originals stay in the landing area only, without a second copy"
                    );
                }
                let mut result = Ok(());
                for (name, worker) in workers {
                    if worker.join().is_err() {
                        result = Err(Failure::Worker(name));
                    }
                }
                result
            }
            Ok(false) => Ok(()),
            Err(failure) => {
                health.set_phase(Phase::Failed);
                Err(failure)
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
/// A refusal that no retry can change (the schema, a connection the client refuses as
/// configured, or a login the server refuses) stops the start.
fn wait_for_store(database: &Database, health: &Health, stop: &Stop) -> Result<bool, Failure> {
    let mut backoff = Duration::from_secs(1);
    loop {
        let problem = match database.connect() {
            Ok(mut client) => match market_store::verify(&mut client) {
                Ok(()) => {
                    health.set_database(true);
                    return Ok(true);
                }
                Err(MigrationError::Database(error)) if database::is_refused_login(&error) => {
                    return Err(Failure::Connection(describe(&error)));
                }
                Err(MigrationError::Database(error)) => describe(&error),
                Err(refused) => return Err(Failure::Schema(refused)),
            },
            Err(error) if error.is_refusal() => return Err(Failure::Connection(error.to_string())),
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
    usage: &BTreeMap<market_core::FeedId, market_ingest::FeedUsage>,
) -> Result<String, String> {
    let now = SystemClock.now();
    let day = FileDate::utc(now);
    let database_error = |error: postgres::Error| format!("reading the store: {}", describe(&error));
    let mut client = database
        .connect()
        .map_err(|error| format!("reading the store: {error}"))?;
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
        archives_listed = report.archives_listed,
        "round"
    );
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::probe_address;

    /// An error shows its causes, as PostgreSQL's errors keep theirs out of their own text.
    #[test]
    fn an_error_is_described_with_its_causes() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("invalid configuration")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let error = Outer(std::io::Error::other("invalid number of ports"));
        assert_eq!(
            super::describe(&error),
            "invalid configuration: invalid number of ports"
        );
    }

    #[test]
    fn a_probe_reaches_every_interface_on_the_loopback_of_its_family() {
        let probe = |listen: &str| probe_address(listen.parse::<SocketAddr>().unwrap()).to_string();
        assert_eq!(probe("0.0.0.0:9100"), "127.0.0.1:9100");
        assert_eq!(probe("[::]:9100"), "[::1]:9100");
        assert_eq!(probe("10.0.0.5:8100"), "10.0.0.5:8100");
        assert_eq!(probe("[::1]:8100"), "[::1]:8100");
    }
}
