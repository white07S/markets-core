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

mod common;

use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use common::{
    DAY, Feed, LOGIN, ObjectStore, OpenFigi, POST, PRE, Scratch, eventually, free_port, get, settings,
    test_server,
};
use market_collector::Stop;
use market_service::{Failure, run_until};
use postgres::NoTls;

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

/// A login the server refuses (a wrong password, a database that does not exist) stops the
/// start at once, naming the options, rather than being retried as an unreachable server is.
#[test]
fn a_login_the_server_refuses_stops_the_start() {
    let Some(server_config) = test_server() else {
        return;
    };
    let originals = tempfile::tempdir().unwrap();
    let mut wrong_password = server_config.clone();
    wrong_password.password("not-the-password");
    let mut no_database = server_config;
    no_database.dbname("markets_engine_test_no_such_database");
    for (config, says) in [
        (wrong_password, "password authentication failed"),
        (no_database, "does not exist"),
    ] {
        let settings = settings(
            "http://127.0.0.1:9/api/web",
            originals.path(),
            free_port(),
            config,
        );
        let stop = Stop::default();
        let (done, outcome) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| done.send(run_until(&settings, &stop)).unwrap());
            let result = outcome.recv_timeout(Duration::from_secs(20));
            stop.stop();
            let error = result.expect("still retrying after 20 s").unwrap_err();
            assert!(matches!(error, Failure::Connection(_)), "{error:?}");
            let text = error.to_string();
            assert!(
                text.starts_with("database.url, database.password_env: "),
                "{text}"
            );
            assert!(text.contains(says), "{text}");
        });
    }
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
    let stand_in = Feed::new([PRE, POST]);
    let feed = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let feed_url = format!("http://{}/api/web", feed.server_addr().to_ip().unwrap());
    let port = free_port();
    let bucket = ObjectStore::default();
    let bucket_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mut settings = settings(&feed_url, originals.path(), port, scratch.config.clone());
    settings.s3 = Some(ObjectStore::settings(&bucket_server));
    let openfigi = OpenFigi::default();
    let openfigi_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    settings.names.url = format!(
        "http://{}/v3/mapping",
        openfigi_server.server_addr().to_ip().unwrap()
    );

    // Not migrated: refused at start, naming the remedy.
    let error = run_until(&settings, &Stop::default()).unwrap_err();
    assert!(matches!(error, Failure::Schema(_)), "{error:?}");
    assert!(error.to_string().contains("markets-engine migrate"), "{error}");

    market_service::migrate(&settings).unwrap();
    market_service::migrate(&settings).unwrap();
    let mut client = scratch.config.connect(NoTls).unwrap();
    scratch.create_login(LOGIN, "example-password", "markets_ingest");
    let mut settings = settings;
    settings.database = scratch.as_login(LOGIN, "example-password");
    let stop = Stop::default();
    let feed_stop = Stop::default();
    thread::scope(|scope| {
        scope.spawn(|| stand_in.serve(&feed, &feed_stop));
        scope.spawn(|| bucket.serve(&bucket_server, &feed_stop));
        scope.spawn(|| openfigi.serve(&openfigi_server, &feed_stop));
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

        // Each original has a verified copy in the bucket, at its path in the landing area,
        // recorded in the store; the landing area keeps its own.
        let uploaded = eventually(60, "both originals uploaded", || {
            let row = client
                .query_one(
                    "SELECT count(*) FILTER (WHERE uploaded_ns IS NOT NULL), count(*)
                       FROM ingestion.original_uploads",
                    &[],
                )
                .ok()?;
            let counts: (i64, i64) = (row.get(0), row.get(1));
            (counts == (2, 2)).then_some(counts)
        });
        assert_eq!(uploaded, (2, 2));
        for (feed, (name, text)) in [("lse-pre", PRE), ("lse-post", POST)] {
            let key = format!("originals/{feed}/{DAY}/{name}");
            assert_eq!(bucket.object(&key).as_deref(), Some(text.as_bytes()), "{key}");
            let recorded: Option<String> = client
                .query_one(
                    "SELECT u.object_key FROM ingestion.original_uploads u
                       JOIN ingestion.file_versions f USING (file_version_id)
                      WHERE f.logical_name = $1",
                    &[&name],
                )
                .unwrap()
                .get(0);
            assert_eq!(recorded, Some(key));
            assert!(originals.path().join(feed).join(DAY).join(name).is_file());
        }
        assert_eq!(bucket.keys().len(), 2);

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
        for line in [
            "markets_originals_pending{feed=\"lse-pre\"} 0",
            "markets_originals_oldest_pending_seconds{feed=\"lse-post\"} 0",
        ] {
            assert!(metrics.contains(line), "{line}: {metrics}");
        }

        // Every ISIN of the feed is named, under the engine's ingestion login, as a reader of the
        // store sees names: a new instrument each, with the ISIN, the name and the rule's decision.
        let named = eventually(60, "the feed's ISINs are named", || {
            let row = client
                .query_one(
                    "SELECT array_agg(isin ORDER BY isin), bool_and(next_attempt IS NULL) FROM ingestion.name_queue",
                    &[],
                )
                .ok()?;
            let (isins, done): (Option<Vec<String>>, Option<bool>) = (row.get(0), row.get(1));
            (done == Some(true)).then_some(isins?)
        });
        assert_eq!(named, ["ZZ0000000016", "ZZ0000000024", "ZZ0000000099"]);
        let names: Vec<(String, String)> = client
            .query(
                "SELECT n.isin, n.name FROM ref.isin_names_as_of(current_date, now()) n
                   JOIN ref.instrument i USING (instrument_id)
                   JOIN ref.resolution r ON r.resolution_id = n.resolution_id
                  WHERE i.class = 'share_class' AND r.rule_name = 'openfigi-isin-name'
                  ORDER BY n.isin",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let expected: Vec<(String, String)> = named
            .iter()
            .map(|isin| (isin.clone(), format!("EXAMPLE {isin}")))
            .collect();
        assert_eq!(names, expected);
        // Without a key: no key header, and at most ten ISINs a request.
        let requests = openfigi.requests.lock().unwrap().clone();
        assert!(!requests.is_empty());
        assert!(
            requests
                .iter()
                .all(|(isins, key)| isins.len() <= 10 && key.is_none()),
            "{requests:?}"
        );

        // Stopping: no longer ready, then closed; the next start finds everything committed.
        stop.stop();
        assert!(engine.join().unwrap().is_ok());
        feed_stop.stop();
    });
    assert!(get(port, "/readyz").is_none());
}
