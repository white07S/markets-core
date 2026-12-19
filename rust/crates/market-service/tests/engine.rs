//! The engine as a whole, on the loopback interface: its endpoints and its stop without a
//! database, and, against the disposable TimescaleDB of `MARKETS_TEST_DATABASE_URL`, a stand-in
//! DMD feed taken in end to end: files kept, committed (head I), projected (head Q), and the
//! metrics read back.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test helpers outside #[test] functions; a failure is a failed test"
)]

use std::env;
use std::net::TcpListener;
use std::path::Path;
use std::thread;
use std::time::Duration;

use market_collector::Stop;
use market_service::{Failure, Settings, run_until};
use postgres::{Client, NoTls};

/// The stand-in feed's files: the Compose smoke test's.
const PRE: (&str, &str) = (
    "XLON-pre-2026-01-05T10_00.csv",
    include_str!("../../../../ci/smoke/feed/XLON-pre-2026-01-05T10_00.csv"),
);
const POST: (&str, &str) = (
    "XLON-post-2026-01-05T10_01.csv",
    include_str!("../../../../ci/smoke/feed/XLON-post-2026-01-05T10_01.csv"),
);

/// The roles the store's migration creates, cluster-wide.
const ROLES: [&str; 4] = [
    "markets_ingest",
    "markets_read",
    "markets_publish",
    "markets_evict",
];

/// A port nothing listens on (just now).
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn settings(feed: &str, originals: &Path, port: u16, database: postgres::Config) -> Settings {
    let text = format!(
        "[database]\nurl = \"postgresql://127.0.0.1/markets\"\n\
         [collector]\nfeeds = [\"lse-pre\", \"lse-post\"]\nround_seconds = 1\ndmd_url = \"{feed}\"\n\
         [originals]\ndir = \"{}\"\n\
         [engine]\nport = {port}\n",
        originals.display()
    );
    let mut settings = Settings::parse(&text, Path::new("/"), None, |_| None).unwrap();
    settings.database = database;
    settings
}

/// `GET` on the engine: the status and the body.
fn get(port: u16, path: &str) -> Option<(u16, String)> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    let mut response = agent.get(format!("http://127.0.0.1:{port}{path}")).call().ok()?;
    let status = response.status().as_u16();
    Some((status, response.body_mut().read_to_string().ok()?))
}

/// Polls `check` every 100 ms for up to `seconds`.
fn eventually<T>(seconds: u64, what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..seconds * 10 {
        if let Some(value) = check() {
            return value;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("{what}: not within {seconds} s");
}

#[test]
fn without_a_database_it_is_live_not_ready_and_stops_when_asked() {
    let originals = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut database = postgres::Config::new();
    database
        .host("127.0.0.1")
        .port(free_port())
        .user("markets")
        .dbname("markets")
        .connect_timeout(Duration::from_secs(1));
    let mut settings = settings("http://127.0.0.1:9/api/web", originals.path(), port, database);
    settings.listen = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let stop = Stop::default();
    thread::scope(|scope| {
        let engine = scope.spawn(|| run_until(&settings, &stop));
        let live = eventually(10, "/livez answers", || get(port, "/livez"));
        assert_eq!(live, (200, "live\n".to_owned()));
        assert_eq!(get(port, "/readyz").unwrap(), (503, "starting\n".to_owned()));
        assert_eq!(get(port, "/metrics").unwrap(), (503, "starting\n".to_owned()));
        assert_eq!(get(port, "/nothing").unwrap().0, 404);
        // `markets-engine ready`, Compose's probe, asks where the configuration says it listens
        // (here every interface, on a port of its own) and reports why it is not ready.
        let probed = market_service::probe_ready(&settings).unwrap_err();
        assert_eq!(probed, "/readyz: 503 starting");
        stop.stop();
        let result = engine.join().unwrap();
        assert!(result.is_ok(), "{result:?}");
    });
    assert!(get(port, "/livez").is_none(), "the endpoints are closed");
    let probed = market_service::probe_ready(&settings).unwrap_err();
    // Listening on every interface, it was asked on the loopback interface, at its own port.
    let expected = format!("/readyz on 127.0.0.1:{port}: ");
    assert!(probed.starts_with(&expected), "{probed}");
}

#[test]
fn a_connection_the_client_refuses_as_configured_stops_the_start() {
    let originals = tempfile::tempdir().unwrap();
    let port = free_port();
    // No host: the client refuses it whatever the server does; no retry can change that.
    let mut database = postgres::Config::new();
    database.dbname("markets");
    let settings = settings("http://127.0.0.1:9/api/web", originals.path(), port, database);
    let stop = Stop::default();
    let (done, outcome) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| done.send(run_until(&settings, &stop)).unwrap());
        let result = outcome.recv_timeout(Duration::from_secs(20));
        stop.stop();
        let error = result.expect("still retrying after 20 s").unwrap_err();
        assert!(matches!(error, Failure::Connection(_)), "{error:?}");
        assert!(
            error
                .to_string()
                .starts_with("database.url, database.password_env: invalid configuration: "),
            "{error}"
        );
    });
}

#[test]
fn a_port_in_use_is_refused_naming_the_options() {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let originals = tempfile::tempdir().unwrap();
    let settings = settings(
        "http://127.0.0.1:9/api/web",
        originals.path(),
        port,
        postgres::Config::new(),
    );
    let error = run_until(&settings, &Stop::default()).unwrap_err();
    assert!(matches!(error, Failure::Listen(_)), "{error:?}");
    assert!(
        error
            .to_string()
            .starts_with("engine.host, engine.port: cannot listen"),
        "{error}"
    );
}

/// A stand-in for the DMD API, as `ci/smoke/feed_server.py`: the catalogue, a download link per
/// file, and the files.
fn serve_feed(server: &tiny_http::Server, stop: &Stop) {
    let address = server.server_addr().to_ip().unwrap();
    while !stop.wait(Duration::ZERO) {
        let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        let url = request.url().to_owned();
        let body = if url == "/api/web/files" {
            let entry = |(name, _): (&str, &str)| {
                format!(r#"{{"fileName":"{name}","fileKey":"{name}","fileDate":"2026-01-05"}}"#)
            };
            format!(
                r#"{{"result":{{"initialPayloadResponse":{{"fileDetails":{{"LSE Pre-Trade Documents":[{}],"LSE Post-Trade Documents":[{}]}}}}}}}}"#,
                entry(PRE),
                entry(POST)
            )
        } else if let Some(name) = url.strip_prefix("/api/web/download?fileName=") {
            format!(r#"{{"result":{{"preSignedUrl":"http://{address}/blob/{name}"}}}}"#)
        } else if let Some(name) = url.strip_prefix("/blob/") {
            [PRE, POST]
                .into_iter()
                .find(|(file, _)| *file == name)
                .map(|(_, text)| text.to_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let status = if body.is_empty() { 404 } else { 200 };
        let _ = request.respond(tiny_http::Response::from_string(body).with_status_code(status));
    }
}

/// A database of its own on the test server. It drops, at the end, only what it created: the
/// database, the store's roles (which it checked were absent before migrating), and the login
/// once it has created it.
struct Scratch {
    server: Client,
    config: postgres::Config,
    login_created: bool,
}

const SCRATCH: &str = "markets_engine_test";
/// The engine's login: it holds `markets_ingest` and nothing else, as the store's README says.
const LOGIN: &str = "markets_engine_test_login";

/// The test server's URL; `None` when unset (the test is skipped).
fn test_server() -> Option<postgres::Config> {
    match env::var("MARKETS_TEST_DATABASE_URL") {
        Ok(url) => {
            assert!(!url.trim().is_empty(), "MARKETS_TEST_DATABASE_URL is empty");
            Some(url.parse().unwrap())
        }
        Err(env::VarError::NotPresent) => {
            eprintln!("Skipping the TimescaleDB test: MARKETS_TEST_DATABASE_URL is unset");
            None
        }
        Err(error) => panic!("MARKETS_TEST_DATABASE_URL: {error}"),
    }
}

impl Scratch {
    /// Refuses a cluster where any role it would create exists, before creating anything.
    fn create(server_config: postgres::Config) -> Result<Self, String> {
        let mut server = server_config.connect(NoTls).map_err(|error| error.to_string())?;
        let ours: Vec<&str> = ROLES.iter().copied().chain([LOGIN]).collect();
        let taken: i64 = server
            .query_one(
                "SELECT count(*) FROM pg_roles WHERE rolname = ANY($1)",
                &[&ours.as_slice()],
            )
            .map_err(|error| error.to_string())?
            .get(0);
        if taken > 0 {
            return Err(format!(
                "the test creates the roles {}; run it on a cluster without them",
                ours.join(", ")
            ));
        }
        server
            .batch_execute(&format!("CREATE DATABASE {SCRATCH}"))
            .map_err(|error| error.to_string())?;
        let mut config = server_config;
        config.dbname(SCRATCH);
        Ok(Self {
            server,
            config,
            login_created: false,
        })
    }

    /// Creates the engine's login, holding only `markets_ingest`.
    fn create_login(&mut self, password: &str) {
        self.server
            .batch_execute(&format!(
                "CREATE ROLE {LOGIN} LOGIN PASSWORD '{password}' IN ROLE markets_ingest"
            ))
            .unwrap();
        self.login_created = true;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let mut cleanups = vec![format!("DROP DATABASE IF EXISTS {SCRATCH} WITH (FORCE)")];
        if self.login_created {
            cleanups.push(format!("DROP ROLE IF EXISTS {LOGIN}"));
        }
        cleanups.push(format!("DROP ROLE IF EXISTS {}", ROLES.join(", ")));
        for cleanup in cleanups {
            if let Err(error) = self.server.batch_execute(&cleanup) {
                eprintln!("could not clean up: {cleanup}: {error}");
            }
        }
    }
}

#[test]
fn a_feed_is_taken_in_committed_and_projected() {
    let Some(server_config) = test_server() else {
        return;
    };
    // A login of the same name that someone else made is refused, never taken over or dropped.
    let mut server = server_config.connect(NoTls).unwrap();
    server
        .batch_execute(&format!("CREATE ROLE {LOGIN} NOLOGIN"))
        .unwrap();
    let refused = Scratch::create(server_config.clone()).err();
    server.batch_execute(&format!("DROP ROLE {LOGIN}")).unwrap();
    assert!(
        refused.is_some_and(|why| why.contains(LOGIN)),
        "a cluster with the login is refused"
    );
    let mut scratch = Scratch::create(server_config).unwrap();
    let originals = tempfile::tempdir().unwrap();
    let feed = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let feed_url = format!("http://{}/api/web", feed.server_addr().to_ip().unwrap());
    let port = free_port();
    let settings = settings(&feed_url, originals.path(), port, scratch.config.clone());

    // Not migrated: refused at start, naming the remedy.
    let error = run_until(&settings, &Stop::default()).unwrap_err();
    assert!(matches!(error, Failure::Schema(_)), "{error:?}");
    assert!(error.to_string().contains("markets-engine migrate"), "{error}");

    market_service::migrate(&settings).unwrap();
    market_service::migrate(&settings).unwrap();
    let mut client = scratch.config.connect(NoTls).unwrap();
    scratch.create_login("example-password");
    let mut settings = settings;
    settings
        .database
        .user(LOGIN)
        .password("example-password")
        .ssl_mode(postgres::config::SslMode::Disable);
    let stop = Stop::default();
    let feed_stop = Stop::default();
    thread::scope(|scope| {
        scope.spawn(|| serve_feed(&feed, &feed_stop));
        let engine = scope.spawn(|| run_until(&settings, &stop));
        let ready = eventually(60, "/readyz is 200", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });
        assert_eq!(ready.1, "ready\n");

        // Both files committed as two batches, and both projected.
        let heads = eventually(60, "Q reaches I at 2", || {
            let row = client
                .query_one("SELECT ingested, projected FROM ingestion.heads", &[])
                .ok()?;
            let heads: (Option<i64>, Option<i64>) = (row.get(0), row.get(1));
            (heads == (Some(2), Some(2))).then_some(heads)
        });
        assert_eq!(heads, (Some(2), Some(2)));
        let counts = client
            .query_one(
                "SELECT (SELECT count(*) FROM market.quote_events),
                        (SELECT count(*) FROM market.trade_reports),
                        (SELECT count(*) FROM serving_v2.latest_quote),
                        (SELECT count(*) FROM ingestion.file_versions WHERE availability = 'observed')",
                &[],
            )
            .unwrap();
        let counts: (i64, i64, i64, i64) = (counts.get(0), counts.get(1), counts.get(2), counts.get(3));
        assert!(counts.0 > 0 && counts.1 > 0 && counts.2 > 0, "{counts:?}");
        assert_eq!(counts.3, 2, "both listings were seen: availability observed");
        // The originals were kept where the Python collector keeps them.
        assert!(originals.path().join("lse-pre/2026-01-05").join(PRE.0).is_file());

        let (status, metrics) = get(port, "/metrics").unwrap();
        assert_eq!(status, 200, "{metrics}");
        assert!(
            metrics.contains("markets_projection_lag_batches{feed=\"lse-pre\"} 0"),
            "{metrics}"
        );
        assert!(
            metrics.contains("markets_queue_bytes{feed=\"lse-post\"} 0"),
            "{metrics}"
        );

        // Stopping: no longer ready, then closed; the next start finds everything committed.
        stop.stop();
        assert!(engine.join().unwrap().is_ok());
        feed_stop.stop();
    });
    assert!(get(port, "/readyz").is_none());
}
