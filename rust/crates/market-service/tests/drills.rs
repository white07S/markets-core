//! Failure drills (`docs/DRILLS.md`): the engine against the TimescaleDB of
//! `MARKETS_TEST_DATABASE_URL` and a stand-in feed on the loopback interface, each drill breaking
//! one thing and checking the outcome `docs/DESIGN.md` (section 12) promises.
//!
//! They are slow and run apart from the other tests, one CI job each:
//!
//! ```text
//! cargo test -p market-service --test drills -- --ignored --exact database_unavailable
//! ```
//!
//! Each creates and drops the database `markets_engine_test` and the `markets_*` roles, and
//! refuses a cluster where they exist; they take turns when run together. Without
//! `MARKETS_TEST_DATABASE_URL` a drill fails: it was asked for by name. `archive_unavailable`
//! and `eviction_interrupted` also need `MARKETS_DRILL_ARCHIVE`, the path of the
//! `markets-archive` program, with the DuckDB extensions installed
//! (`markets-archive --install-extensions`); `eviction_interrupted` needs `MARKETS_DRILL_EVICT`,
//! the path of `markets-evict`, as well.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::too_many_lines,
    reason = "drills: a failure is a failed drill, and each reads as one scenario"
)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use common::{
    DAY, Feed, LOGIN, POST, PRE, READER, SCRATCH, Scratch, eventually, free_port, get, heads, pre_minute,
    rows, settings,
};
use market_collector::Stop;
use market_core::{SeriesId, UtcNanos};
use market_engine::lifecycle::TradeStatus;
use market_query::{Basis, Knowledge, Request, SeriesSet, Store, TimeRange, Version};
use market_service::run_until;
use postgres::{Client, NoTls};
use sha2::Digest;

const PASSWORD: &str = "example-password";

/// Sets every stop when dropped, so a drill that fails ends its engine and its feed instead of
/// waiting for them for ever.
struct StopAll<'a>(&'a [&'a Stop]);

impl Drop for StopAll<'_> {
    fn drop(&mut self) {
        for stop in self.0 {
            stop.stop();
        }
    }
}

/// The drills share the cluster's roles, so they take turns.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The test server; a drill asked for by name does not pass without one.
fn server() -> postgres::Config {
    common::test_server().expect("the drills need MARKETS_TEST_DATABASE_URL")
}

/// A migrated scratch store with the engine's login and a reader's.
fn store() -> Scratch {
    let mut scratch = Scratch::create(server()).unwrap();
    let originals = tempfile::tempdir().unwrap();
    let owner = settings(
        "http://127.0.0.1:9/api/web",
        originals.path(),
        free_port(),
        scratch.config.clone(),
    );
    market_service::migrate(&owner).unwrap();
    scratch.create_login(LOGIN, PASSWORD, "markets_ingest");
    scratch.create_login(READER, PASSWORD, "markets_read");
    scratch
}

/// The SHA-256 of `bytes`, hex.
fn sha256(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The day folder of a feed in the landing area.
fn day_folder(originals: &Path, feed: &str) -> PathBuf {
    originals.join(feed).join(DAY)
}

/// The kept files of a day folder (temporary files left out), by name.
fn kept(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let Ok(entries) = fs::read_dir(folder) else {
        return BTreeMap::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.file_name().unwrap().to_str().unwrap().starts_with('.'))
        .map(|path| {
            (
                path.file_name().unwrap().to_str().unwrap().to_owned(),
                fs::read(&path).unwrap(),
            )
        })
        .collect()
}

/// A committed file version as the ledger recorded it.
#[derive(Debug, Clone)]
struct Recorded {
    name: String,
    /// SHA-256, hex.
    sha256: String,
    /// Its batch, if it has one (a refused file has none).
    batch: Option<i64>,
    /// Why it does not count, if it does not (`held` until a review).
    uncounted: Option<String>,
    /// Why it was refused, if it was.
    refused: Option<String>,
}

/// Every committed version, by name then batch.
fn versions(client: &mut Client) -> Vec<Recorded> {
    client
        .query(
            "SELECT f.logical_name, encode(f.sha256, 'hex'), b.batch_id, u.reason, e.reason
               FROM ingestion.file_versions f
               LEFT JOIN ingestion.batches b ON b.file_version_id = f.file_version_id
               LEFT JOIN market.uncounted_versions u ON u.file_version_id = f.file_version_id
               LEFT JOIN ingestion.processing_errors e ON e.file_version_id = f.file_version_id
              ORDER BY f.logical_name, b.batch_id NULLS LAST",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| Recorded {
            name: row.get(0),
            sha256: row.get(1),
            batch: row.get(2),
            uncounted: row.get(3),
            refused: row.get(4),
        })
        .collect()
}

/// Event rows, and rows that repeat a source row (file version and line).
fn event_rows(client: &mut Client) -> (i64, i64, i64) {
    let row = client
        .query_one(
            "SELECT (SELECT count(*) FROM market.quote_events),
                    (SELECT count(*) FROM market.trade_reports),
                    (SELECT count(*) FROM (
                        SELECT 1 FROM (
                            SELECT file_version_id, line FROM market.quote_events
                            UNION ALL SELECT file_version_id, line FROM market.trade_reports) r
                         GROUP BY file_version_id, line HAVING count(*) > 1) repeated)",
            &[],
        )
        .unwrap();
    (row.get(0), row.get(1), row.get(2))
}

/// Every series of the stand-in feed's day, at the latest knowledge, as of the visible head.
fn day_request(reader: &mut Client) -> Request {
    let ids: Vec<SeriesId> = reader
        .query("SELECT series_id FROM ref.event_series ORDER BY series_id", &[])
        .unwrap()
        .iter()
        .map(|row| SeriesId::new(row.get(0)).unwrap())
        .collect();
    // DAY, 00:00 UTC, and the next day.
    let start = 1_767_571_200_000_000_000;
    let day = TimeRange::new(
        UtcNanos::from_nanos(start),
        UtcNanos::from_nanos(start + 86_400_000_000_000),
    );
    Request {
        series: SeriesSet::new(ids).unwrap(),
        range: day.unwrap(),
        basis: Basis::Effective,
        knowledge: Knowledge::Latest,
        version: Version::Visible,
    }
}

/// What a reader sees of the stand-in feed's day through the query layer (the warm read): every
/// quote and every effective trade of every series, as of the visible head, with the latest
/// knowledge.
fn warm_read(scratch: &Scratch) -> (Vec<market_query::QuoteRow>, Vec<market_query::TradeRow>) {
    let mut reader = scratch.as_login(READER, PASSWORD).connect(NoTls).unwrap();
    let request = day_request(&mut reader);
    let mut store = Store::new(&mut reader);
    let quotes = store.quotes(&request).unwrap().data;
    let trades = store.trades(&request).unwrap().data;
    (quotes, trades)
}

/// The transaction ids of [`POST`]'s five reports, every one a new trade.
const POST_TRADES: [&str; 5] = ["T-0001", "T-0002", "T-0003", "T-0004", "T-0005"];

/// The effective trades a warm read answered, by transaction id.
fn trade_ids(trades: &[market_query::TradeRow]) -> Vec<String> {
    assert!(
        trades.iter().all(|t| t.status == TradeStatus::Effective),
        "{trades:?}"
    );
    let mut ids: Vec<String> = trades
        .iter()
        .map(|t| {
            t.report
                .fields()
                .transaction_id
                .as_ref()
                .unwrap()
                .as_str()
                .to_owned()
        })
        .collect();
    ids.sort();
    ids
}

/// The serving tables hold what the events say: the latest quote and trade of each series are
/// those the query layer finds among the events, and each series' minute counts and effective
/// trade minutes are the events' own. A projection that moved Q without writing its rows fails
/// here, though the heads and the events are right.
fn assert_serving_matches_events(scratch: &Scratch, admin: &mut Client) {
    let mut reader = scratch.as_login(READER, PASSWORD).connect(NoTls).unwrap();
    let request = day_request(&mut reader);
    let mut store = Store::new(&mut reader);
    let source = |source: market_core::SourceRow| (source.file_version.get(), i64::from(source.line.get()));
    let latest_quotes: BTreeMap<i64, (i64, i64)> = store
        .latest_quotes(&request)
        .unwrap()
        .data
        .iter()
        .map(|row| (row.series.get(), source(row.quote.fields().source)))
        .collect();
    let latest_trades: BTreeMap<i64, (i64, i64)> = store
        .latest_trades(&request)
        .unwrap()
        .data
        .iter()
        .map(|row| (row.series.get(), source(row.report.fields().source)))
        .collect();
    let served = |admin: &mut Client, table: &str| -> BTreeMap<i64, (i64, i64)> {
        admin
            .query(
                &format!("SELECT series_id, file_version_id, line::bigint FROM serving_v2.{table}"),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), (row.get(1), row.get(2))))
            .collect()
    };
    assert!(!latest_quotes.is_empty() && !latest_trades.is_empty());
    assert_eq!(
        served(admin, "latest_quote"),
        latest_quotes,
        "serving_v2.latest_quote"
    );
    assert_eq!(
        served(admin, "latest_trade"),
        latest_trades,
        "serving_v2.latest_trade"
    );

    // Rows the events give and the table lacks, rows the table has and the events do not, and
    // the table's rows.
    let differences = |admin: &mut Client, expected: &str, served: &str| -> (i64, i64, i64) {
        let row = admin
            .query_one(
                &format!(
                    "WITH expected AS ({expected}), served AS ({served})
                     SELECT (SELECT count(*) FROM (SELECT * FROM expected EXCEPT SELECT * FROM served) a),
                            (SELECT count(*) FROM (SELECT * FROM served EXCEPT SELECT * FROM expected) b),
                            (SELECT count(*) FROM served)"
                ),
                &[],
            )
            .unwrap();
        (row.get(0), row.get(1), row.get(2))
    };
    let minute = |ns: &str| format!("to_timestamp(div({ns}, 60000000000) * 60)");
    let (missing, extra, rows) = differences(
        admin,
        &format!(
            "WITH q AS (SELECT series_id, date_trunc('minute', chunk_time) AS minute, count(*) AS n
                          FROM market.quote_events GROUP BY 1, 2),
                  r AS (SELECT series_id, {} AS minute, count(*) AS n FROM market.trade_lifecycle
                         WHERE status NOT IN ('replaced', 'held') GROUP BY 1, 2)
             SELECT coalesce(q.series_id, r.series_id), coalesce(q.minute, r.minute),
                    coalesce(q.n, 0), coalesce(r.n, 0)
               FROM q FULL JOIN r ON q.series_id = r.series_id AND q.minute = r.minute",
            minute("at_ns")
        ),
        "SELECT series_id, minute, quotes, reports FROM serving_v2.series_minute",
    );
    assert_eq!((missing, extra), (0, 0), "serving_v2.series_minute ({rows} rows)");
    assert!(rows > 0);
    let (missing, extra, rows) = differences(
        admin,
        &format!(
            "SELECT series_id, {} AS minute, count(*)::numeric FROM market.trade_lifecycle
              WHERE status = 'effective' GROUP BY 1, 2",
            minute("bar_ns")
        ),
        "SELECT series_id, minute, sum(reports) FROM serving_v2.trade_minute GROUP BY 1, 2",
    );
    assert_eq!((missing, extra), (0, 0), "serving_v2.trade_minute ({rows} rows)");
    assert!(rows > 0);
}

/// An S3 endpoint that takes every upload and never answers it until released, as a store that
/// hangs; anything else, and every upload once released, gets `503`. It records each request's
/// first line.
struct HangingS3 {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    released: Arc<AtomicBool>,
    held: Arc<Mutex<Vec<TcpStream>>>,
}

impl HangingS3 {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (requests, released, held) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(Vec::new())),
        );
        let (seen, gone, holding) = (Arc::clone(&requests), Arc::clone(&released), Arc::clone(&held));
        // Ends with the drill's process.
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (seen, gone, holding) = (Arc::clone(&seen), Arc::clone(&gone), Arc::clone(&holding));
                thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                    let mut head = Vec::new();
                    let mut byte = [0_u8; 1];
                    while !head.ends_with(b"\r\n\r\n") && head.len() < 16_384 {
                        match io::Read::read(&mut stream, &mut byte) {
                            Ok(1) => head.push(byte[0]),
                            _ => break,
                        }
                    }
                    let text = String::from_utf8_lossy(&head);
                    let line = text.lines().next().unwrap_or_default().to_owned();
                    seen.lock().unwrap().push(line.clone());
                    if line.starts_with("PUT ") && !gone.load(Ordering::SeqCst) {
                        holding.lock().unwrap().push(stream);
                        return;
                    }
                    let _ = io::Write::write_all(
                        &mut stream,
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                });
            }
        });
        Self {
            port,
            requests,
            released,
            held,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// Drops every upload held, and answers `503` from now on.
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        for stream in self.held.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// The engine's backends waiting for a lock.
fn engine_waiting_for_a_lock(admin: &mut Client) -> i64 {
    admin
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = $1 AND application_name = 'markets-engine' AND wait_event_type = 'Lock'",
            &[&SCRATCH],
        )
        .unwrap()
        .get(0)
}

/// Whether the projector waits for a lock on `serving_v2.series_minute`.
fn projector_waiting(admin: &mut Client) -> bool {
    admin
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = $1 AND application_name = 'markets-engine' AND wait_event_type = 'Lock'
                AND query LIKE '%serving_v2.series_minute%'",
            &[&SCRATCH],
        )
        .unwrap()
        .get::<_, i64>(0)
        > 0
}

/// The engine's settings for a drill: through `database`, one download at a time.
fn drill_settings(
    feed: &tiny_http::Server,
    originals: &Path,
    port: u16,
    database: postgres::Config,
) -> market_service::Settings {
    let url = format!("http://{}/api/web", feed.server_addr().to_ip().unwrap());
    let mut settings = settings(&url, originals, port, database);
    settings.collector.limits.downloads = NonZeroUsize::MIN;
    settings
}

/// A TCP proxy to the database that can be cut: while down, it closes every session it carries
/// and every new connection at once, as a database that went away does.
struct Proxy {
    port: u16,
    up: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl Proxy {
    fn to(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let up = Arc::new(AtomicBool::new(true));
        let open = Arc::new(Mutex::new(Vec::new()));
        let (accept_up, accept_open) = (Arc::clone(&up), Arc::clone(&open));
        // Ends with the drill's process.
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { continue };
                if !accept_up.load(Ordering::SeqCst) {
                    continue; // dropped: closed at once
                }
                let Ok(database) = TcpStream::connect(target) else {
                    continue;
                };
                let mut sessions = accept_open.lock().unwrap();
                sessions.push(client.try_clone().unwrap());
                sessions.push(database.try_clone().unwrap());
                drop(sessions);
                for (mut from, mut to) in [
                    (client.try_clone().unwrap(), database.try_clone().unwrap()),
                    (database, client),
                ] {
                    thread::spawn(move || {
                        let _ = io::copy(&mut from, &mut to);
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                }
            }
        });
        Self { port, up, open }
    }

    fn cut(&self) {
        self.up.store(false, Ordering::SeqCst);
        for session in self.open.lock().unwrap().drain(..) {
            let _ = session.shutdown(std::net::Shutdown::Both);
        }
    }

    fn restore(&self) {
        self.up.store(true, Ordering::SeqCst);
    }
}

/// The address of the test server's first host.
fn server_address(config: &postgres::Config) -> SocketAddr {
    let host = match &config.get_hosts()[0] {
        postgres::config::Host::Tcp(host) => host.clone(),
        postgres::config::Host::Unix(_) => {
            panic!("the drills need a TCP address in MARKETS_TEST_DATABASE_URL")
        }
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    (host.as_str(), port).to_socket_addrs().unwrap().next().unwrap()
}

/// Database unavailable: verified bytes wait in the landing area up to its limit, then are
/// committed once each when the database is back.
#[test]
#[ignore = "a failure drill: run it with --ignored (docs/DRILLS.md)"]
fn database_unavailable() {
    let _turn = one_at_a_time();
    let scratch = store();
    let mut admin = scratch.admin();
    let proxy = Proxy::to(server_address(&scratch.config));
    let originals = tempfile::tempdir().unwrap();
    let feed = Feed::new([PRE, POST]);
    let feed_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = free_port();
    // A configuration of its own: `host` and `port` add to a configuration's addresses.
    let mut database = postgres::Config::new();
    database
        .host("127.0.0.1")
        .port(proxy.port)
        .user(LOGIN)
        .password(PASSWORD)
        .dbname(SCRATCH)
        .ssl_mode(postgres::config::SslMode::Disable)
        .application_name("markets-engine")
        .connect_timeout(Duration::from_secs(2));
    let mut settings = drill_settings(&feed_server, originals.path(), port, database);
    // Two and a half files of the drill's size may wait: three are kept, the rest stay upstream.
    let size = u64::try_from(pre_minute(2).1.len()).unwrap();
    settings.collector.limits.waiting_bytes = NonZeroU64::new(size * 5 / 2).unwrap();
    let new_files: Vec<(String, String)> = (2..8).map(pre_minute).collect();

    let (stop, feed_stop) = (Stop::default(), Stop::default());
    thread::scope(|scope| {
        let stops = [&stop, &feed_stop];
        let _stop_all = StopAll(&stops);
        scope.spawn(|| feed.serve(&feed_server, &feed_stop));
        let engine = scope.spawn(|| run_until(&settings, &stop));
        eventually(60, "/readyz is 200", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });
        eventually(60, "I = Q = 2", || {
            (heads(&mut admin) == (Some(2), Some(2))).then_some(())
        });

        // The database goes away; the feed publishes six more files.
        proxy.cut();
        for (name, text) in &new_files {
            feed.publish(name, text.as_bytes());
        }
        let (_, why) = eventually(30, "/readyz says the database is unavailable", || {
            get(port, "/readyz")
                .filter(|(status, body)| *status == 503 && body.contains("database unavailable"))
        });
        assert_eq!(why, "database unavailable\n");
        // The landing area settles: nothing more is kept for five rounds.
        let pre = day_folder(originals.path(), "lse-pre");
        let mut last = (0, 0);
        let waiting = eventually(60, "the landing area settles", || {
            let now = kept(&pre).len();
            if now == last.0 && now > 1 {
                last.1 += 1;
            } else {
                last = (now, 0);
            }
            thread::sleep(Duration::from_millis(900));
            (last.1 >= 5).then(|| kept(&pre))
        });
        let new: Vec<&String> = waiting.keys().filter(|name| name.as_str() != PRE.0).collect();
        let bytes: u64 = new
            .iter()
            .map(|name| u64::try_from(waiting[*name].len()).unwrap())
            .sum();
        assert!(
            !new.is_empty() && new.len() < new_files.len(),
            "some files wait, the rest stay upstream: {new:?}"
        );
        // Up to the limit, plus at most the one file a download had started.
        assert!(
            bytes <= settings.collector.limits.waiting_bytes.get() + size,
            "{bytes} bytes wait"
        );
        for name in &new {
            assert_eq!(
                sha256(&waiting[*name]),
                sha256(&feed.bytes(name)),
                "{name} kept as delivered"
            );
        }
        assert_eq!(get(port, "/livez").unwrap().0, 200, "live throughout");
        assert_eq!(
            heads(&mut admin),
            (Some(2), Some(2)),
            "nothing committed meanwhile"
        );

        // The database is back: what waited is committed, then the rest is downloaded.
        proxy.restore();
        eventually(120, "I = Q = 8", || {
            (heads(&mut admin) == (Some(8), Some(8))).then_some(())
        });
        eventually(60, "/readyz is 200 again", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });
        let committed = versions(&mut admin);
        assert_eq!(committed.len(), 8, "{committed:?}");
        let names: std::collections::BTreeSet<&String> = committed.iter().map(|v| &v.name).collect();
        assert_eq!(names.len(), 8, "each file once: {committed:?}");
        assert!(
            committed
                .iter()
                .all(|v| v.batch.is_some() && v.uncounted.is_none() && v.refused.is_none())
        );
        let (quotes, trades, repeated) = event_rows(&mut admin);
        assert_eq!((quotes, trades, repeated), (rows(PRE.1) * 7, rows(POST.1), 0));
        assert_eq!(kept(&pre).len(), 7);

        stop.stop();
        assert!(engine.join().unwrap().is_ok());
        feed_stop.stop();
    });
}

/// A `markets-engine` process, killed when dropped (a failed drill leaves none behind).
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `markets-engine` run as a process, its log in `log`.
fn spawn_engine(config: &Path, log: &Path) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_markets-engine"))
            .env("MARKETS_CONFIG", config)
            .env("DRILL_DATABASE_PASSWORD", PASSWORD)
            .stdout(Stdio::null())
            .stderr(fs::File::create(log).unwrap())
            .spawn()
            .unwrap(),
    )
}

/// SIGTERM: the engine's own stop.
fn terminate(engine: &Process) {
    let status = Command::new("kill")
        .args(["-TERM", &engine.0.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

/// SIGKILL: nothing of the process's own stop runs.
fn kill(mut engine: Process) {
    engine.0.kill().unwrap();
    engine.0.wait().unwrap();
}

/// A restart mid-batch: killed while a commit and then a projection are half done, the engine
/// loses nothing and duplicates nothing, and reports freshness only once it has recovered.
#[test]
#[ignore = "a failure drill: run it with --ignored (docs/DRILLS.md)"]
fn restart_mid_batch() {
    let _turn = one_at_a_time();
    let scratch = store();
    let mut admin = scratch.admin();
    let mut blocker = scratch.admin();
    let originals = tempfile::tempdir().unwrap();
    let feed = Feed::new([PRE, POST]);
    let feed_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = free_port();
    let address = server_address(&scratch.config);
    let work = tempfile::tempdir().unwrap();
    let config = work.path().join("markets.toml");
    fs::write(
        &config,
        format!(
            "[database]\nurl = \"postgresql://{LOGIN}@{}:{}/{SCRATCH}?sslmode=disable\"\n\
             password_env = \"DRILL_DATABASE_PASSWORD\"\n\
             [collector]\nfeeds = [\"lse-pre\", \"lse-post\"]\nround_seconds = 1\nconcurrency = 1\n\
             dmd_url = \"http://{}/api/web\"\n\
             [originals]\ndir = \"{}\"\n\
             [engine]\nport = {port}\n",
            address.ip(),
            address.port(),
            feed_server.server_addr().to_ip().unwrap(),
            originals.path().display()
        ),
    )
    .unwrap();
    let log = |n: u32| work.path().join(format!("engine-{n}.log"));
    let print_logs = || {
        for n in 1..=4 {
            if let Ok(text) = fs::read_to_string(log(n)) {
                eprintln!("--- engine run {n} ---\n{text}");
            }
        }
    };

    let feed_stop = Stop::default();
    thread::scope(|scope| {
        let stops = [&feed_stop];
        let _stop_all = StopAll(&stops);
        scope.spawn(|| feed.serve(&feed_server, &feed_stop));
        let drill = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // 1. Killed mid-commit: the writer lock is held elsewhere, so the commit waits with its
            //    rows staged.
            let mut held = blocker.transaction().unwrap();
            held.query("SELECT ingested FROM ingestion.heads FOR UPDATE", &[])
                .unwrap();
            let engine = spawn_engine(&config, &log(1));
            eventually(60, "a commit waits for the writer lock", || {
                (engine_waiting_for_a_lock(&mut admin) > 0).then_some(())
            });
            assert_eq!(
                kept(&day_folder(originals.path(), "lse-pre")).len(),
                1,
                "kept before the commit"
            );
            kill(engine);
            held.rollback().unwrap();
            assert_eq!(heads(&mut admin), (None, None), "the killed commit left nothing");
            assert!(versions(&mut admin).is_empty());

            // 2. Restarted while the lock is held again: recovering, so no freshness is reported,
            //    not even once asked to stop: the engine stops after its round, whose commits
            //    wait, and serves its endpoints meanwhile.
            let mut held = blocker.transaction().unwrap();
            held.query("SELECT ingested FROM ingestion.heads FOR UPDATE", &[])
                .unwrap();
            let engine = spawn_engine(&config, &log(2));
            eventually(60, "/readyz says recovering", || {
                get(port, "/readyz").filter(|(_, body)| body == "recovering\n")
            });
            assert_eq!(get(port, "/metrics").unwrap(), (503, "recovering\n".to_owned()));
            terminate(&engine);
            eventually(30, "/readyz says stopping", || {
                get(port, "/readyz").filter(|(_, body)| body == "stopping\n")
            });
            for _ in 0..20 {
                assert_eq!(
                    get(port, "/metrics").unwrap(),
                    (503, "recovering\n".to_owned()),
                    "no freshness while stopping before recovery"
                );
                thread::sleep(Duration::from_millis(100));
            }
            kill(engine);
            assert_eq!(heads(&mut admin), (None, None));

            // 3. Restarted once more, the lock still held, then killed mid-projection.
            let engine = spawn_engine(&config, &log(3));
            eventually(60, "/readyz says recovering again", || {
                get(port, "/readyz").filter(|(_, body)| body == "recovering\n")
            });
            // Then killed mid-projection: a commit goes through, and the projector waits for a
            // serving table with that batch half written. (A projector held there also holds
            // up the next commit, so I may be 1 or 2.)
            let mut serving = scratch.admin();
            let mut projection_held = serving.transaction().unwrap();
            projection_held
                .batch_execute("LOCK TABLE serving_v2.series_minute IN SHARE MODE")
                .unwrap();
            held.rollback().unwrap();
            eventually(60, "the projector waits with a batch half written", || {
                (projector_waiting(&mut admin) && heads(&mut admin).0.is_some()).then_some(())
            });
            let (status, why) = get(port, "/readyz").unwrap();
            assert_eq!(status, 503, "{why}");
            assert!(
                why == "recovering\n" || why == "projecting the backlog\n",
                "{why}"
            );
            assert_eq!(get(port, "/metrics").unwrap(), (503, "recovering\n".to_owned()));
            kill(engine);
            projection_held.rollback().unwrap();
            let (_, projected) = heads(&mut admin);
            assert_eq!(projected, None, "the killed projection left Q at {projected:?}");

            // 4. Restarted freely: freshness is reported only once every file is committed and
            //    projected, each once.
            let engine = spawn_engine(&config, &log(4));
            let metrics = eventually(60, "/metrics answers", || {
                get(port, "/metrics").filter(|(status, _)| *status == 200)
            });
            assert_eq!(
                heads(&mut admin),
                (Some(2), Some(2)),
                "recovered before freshness"
            );
            assert!(
                metrics.1.contains("markets_missing_minutes{feed=\"lse-pre\"}"),
                "{}",
                metrics.1
            );
            assert_eq!(get(port, "/readyz").unwrap().0, 200);
            let committed = versions(&mut admin);
            assert_eq!(committed.len(), 2, "{committed:?}");
            assert!(
                committed
                    .iter()
                    .all(|v| v.batch.is_some() && v.uncounted.is_none() && v.refused.is_none())
            );
            assert_eq!(event_rows(&mut admin), (rows(PRE.1), rows(POST.1), 0));
            let (quotes, trades) = warm_read(&scratch);
            assert_eq!(
                i64::try_from(quotes.len()).unwrap(),
                rows(PRE.1),
                "the query layer answers each quote once"
            );
            assert_eq!(trade_ids(&trades), POST_TRADES);
            // The interrupted projection was redone: the serving tables are the events'.
            assert_serving_matches_events(&scratch, &mut admin);
            kill(engine);
        }));
        feed_stop.stop();
        if let Err(panic) = drill {
            print_logs();
            std::panic::resume_unwind(panic);
        }
    });
}

/// A corrupted landing file: refused and kept for review. Four kinds, met at a restart:
///
/// - a committed file whose bytes changed on disk;
/// - a file kept while the database was away, never committed, whose bytes changed on disk
///   (nothing but the landing area's digest record knows what it was);
/// - a second version whose bytes no longer match the digest in its name;
/// - a file the feed delivers as garbage, kept as delivered.
///
/// The first three are refused before the ledger; the last is committed as refused, with its
/// reason and without a batch. No figure moves, the engine becomes ready, and every damaged
/// file stays as it was found.
#[test]
#[ignore = "a failure drill: run it with --ignored (docs/DRILLS.md)"]
fn corrupted_landing_file() {
    let _turn = one_at_a_time();
    let scratch = store();
    let mut admin = scratch.admin();
    let originals = tempfile::tempdir().unwrap();
    let feed = Feed::new([PRE, POST]);
    let feed_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = free_port();
    let settings = drill_settings(
        &feed_server,
        originals.path(),
        port,
        scratch.as_login(LOGIN, PASSWORD),
    );
    let (feed_stop, first, second) = (Stop::default(), Stop::default(), Stop::default());
    thread::scope(|scope| {
        let stops = [&first, &second, &feed_stop];
        let _stop_all = StopAll(&stops);
        scope.spawn(|| feed.serve(&feed_server, &feed_stop));
        let engine = scope.spawn(|| run_until(&settings, &first));
        eventually(60, "/readyz is 200", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });
        eventually(60, "I = Q = 2", || {
            (heads(&mut admin) == (Some(2), Some(2))).then_some(())
        });
        let before = warm_read(&scratch);
        assert!(!before.0.is_empty() && !before.1.is_empty());
        first.stop();
        assert!(engine.join().unwrap().is_ok());

        // A committed file damaged: one price changed.
        let pre_day = day_folder(originals.path(), "lse-pre");
        let pre = pre_day.join(PRE.0);
        let changed = PRE.1.replace("100.00", "100.01").into_bytes();
        assert_ne!(changed, PRE.1.as_bytes());
        fs::write(&pre, &changed).unwrap();
        // A file kept, as the engine keeps it, while the database was away; the feed lists it;
        // then damaged the same way before any commit.
        let (unseen, unseen_text) = pre_minute(3);
        feed.publish(&unseen, unseen_text.as_bytes());
        market_ingest::Landing::new(originals.path())
            .keep(
                &market_core::FeedId::parse("lse-pre").unwrap(),
                market_ingest::FileDate::parse(DAY).unwrap(),
                &market_core::FileName::parse(&unseen).unwrap(),
                unseen_text.as_bytes(),
            )
            .unwrap();
        let unseen_path = pre_day.join(&unseen);
        let unseen_changed = unseen_text.replace("100.00", "999.00").into_bytes();
        assert_ne!(unseen_changed, unseen_text.as_bytes());
        fs::write(&unseen_path, &unseen_changed).unwrap();
        // A second version that does not match the digest in its name.
        let claimed = "07".repeat(32);
        let mismatched = pre_day.join(format!("{}.{claimed}", PRE.0));
        let mismatched_bytes = b"neither what was kept nor what the name says\n".to_vec();
        fs::write(&mismatched, &mismatched_bytes).unwrap();
        // Garbage from the feed.
        let garbled = POST.0.replace("T10_01", "T10_02");
        let garbage = b"\x00\xffthis is not a feed file\n".to_vec();
        feed.publish(&garbled, &garbage);

        let engine = scope.spawn(|| run_until(&settings, &second));
        eventually(60, "/readyz is 200 after the restart", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });
        eventually(60, "the garbage is committed as refused", || {
            versions(&mut admin)
                .iter()
                .any(|v| v.name == garbled)
                .then_some(())
        });
        second.stop();
        assert!(engine.join().unwrap().is_ok());
        feed_stop.stop();

        assert_eq!(
            heads(&mut admin),
            (Some(2), Some(2)),
            "no batch came of the damage"
        );
        let committed = versions(&mut admin);
        let of = |name: &str| {
            committed
                .iter()
                .filter(|v| v.name == name)
                .cloned()
                .collect::<Vec<_>>()
        };
        // The changed and the mismatched files never reached the ledger: one version, the
        // original, counted.
        let pre_versions = of(PRE.0);
        assert_eq!(pre_versions.len(), 1, "{committed:?}");
        assert_eq!(pre_versions[0].sha256, sha256(PRE.1.as_bytes()));
        assert_eq!(
            (
                pre_versions[0].uncounted.as_deref(),
                pre_versions[0].refused.as_deref()
            ),
            (None, None)
        );
        // The file damaged before its commit: never committed, so its price never shows.
        assert!(of(&unseen).is_empty(), "{committed:?}");
        // The garbage: a version refused with its reason, without a batch.
        let garbled_versions = of(&garbled);
        assert_eq!(garbled_versions.len(), 1, "{committed:?}");
        assert_eq!(garbled_versions[0].sha256, sha256(&garbage));
        assert_eq!(garbled_versions[0].batch, None);
        assert!(
            garbled_versions[0]
                .refused
                .as_deref()
                .is_some_and(|why| !why.is_empty()),
            "{garbled_versions:?}"
        );
        assert_eq!(committed.len(), 3, "{committed:?}");

        // The figures are what they were; every damaged file is where it was, as it was.
        assert_eq!(warm_read(&scratch), before, "the damage changes no answer");
        assert_eq!(fs::read(&pre).unwrap(), changed);
        assert_eq!(fs::read(&unseen_path).unwrap(), unseen_changed);
        assert_eq!(fs::read(&mismatched).unwrap(), mismatched_bytes);
        assert_eq!(
            fs::read(day_folder(originals.path(), "lse-post").join(&garbled)).unwrap(),
            garbage
        );
    });
}

/// Archive unavailable: ingestion and warm reads continue, and B (which eviction needs) stays.
/// The S3 endpoint takes `markets-archive`'s first upload and hangs; while the run is held there,
/// the engine takes in a new file and a reader reads it. Then the store fails every request, and
/// the run gives up.
#[test]
#[ignore = "a failure drill: run it with --ignored (docs/DRILLS.md)"]
fn archive_unavailable() {
    let archive = std::env::var_os("MARKETS_DRILL_ARCHIVE")
        .map(PathBuf::from)
        .expect("archive_unavailable needs MARKETS_DRILL_ARCHIVE, the path of markets-archive");
    let _turn = one_at_a_time();
    let scratch = store();
    let mut admin = scratch.admin();
    let originals = tempfile::tempdir().unwrap();
    let feed = Feed::new([PRE, POST]);
    let feed_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = free_port();
    let settings = drill_settings(
        &feed_server,
        originals.path(),
        port,
        scratch.as_login(LOGIN, PASSWORD),
    );

    // The archive's configuration: the scratch store as the server's administrator, and the
    // hanging S3 endpoint.
    let s3 = HangingS3::start();
    let address = server_address(&scratch.config);
    let user = scratch.config.get_user().unwrap();
    let password = scratch
        .config
        .get_password()
        .map(|p| String::from_utf8(p.to_vec()).unwrap());
    let work = tempfile::tempdir().unwrap();
    let config = work.path().join("markets.toml");
    fs::write(
        &config,
        format!(
            "[database]\nurl = \"postgresql://{user}@{}:{}/{SCRATCH}?sslmode=disable\"\n{}\
             [s3]\nbucket = \"example-archive\"\nendpoint = \"http://127.0.0.1:{}\"\nregion = \"us-east-1\"\n\
             access_key_id_env = \"DRILL_S3_KEY_ID\"\nsecret_access_key_env = \"DRILL_S3_SECRET\"\n\
             [archive]\nwork_dir = \"{}\"\nduckdb_threads = 1\nduckdb_memory_mib = 256\n",
            address.ip(),
            address.port(),
            if password.is_some() {
                "password_env = \"DRILL_DATABASE_PASSWORD\"\n"
            } else {
                ""
            },
            s3.port,
            work.path().join("archive-work").display()
        ),
    )
    .unwrap();

    let feed_stop = Stop::default();
    let stop = Stop::default();
    thread::scope(|scope| {
        let stops = [&stop, &feed_stop];
        let _stop_all = StopAll(&stops);
        scope.spawn(|| feed.serve(&feed_server, &feed_stop));
        let engine = scope.spawn(|| run_until(&settings, &stop));
        eventually(60, "/readyz is 200", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });
        eventually(60, "I = Q = 2", || {
            (heads(&mut admin) == (Some(2), Some(2))).then_some(())
        });
        // As if committed a day earlier, so the run has closed batches to publish.
        admin
            .execute(
                "UPDATE ingestion.batches SET committed_ns = committed_ns - 86400000000000",
                &[],
            )
            .unwrap();

        // The nightly run, held at its first upload.
        let archive_log = work.path().join("archive.log");
        let mut run = Command::new(&archive);
        run.env("MARKETS_CONFIG", &config)
            .env("DRILL_S3_KEY_ID", "example-access")
            .env("DRILL_S3_SECRET", "example-secret")
            .stdout(Stdio::null())
            .stderr(fs::File::create(&archive_log).unwrap());
        if let Some(password) = &password {
            run.env("DRILL_DATABASE_PASSWORD", password);
        }
        let mut running = Process(run.spawn().unwrap());
        let upload = "PUT /example-archive/archive/data/";
        eventually(120, "markets-archive uploads to S3", || {
            s3.requests()
                .iter()
                .any(|line| line.starts_with(upload))
                .then_some(())
        });

        // While the upload hangs: the feed publishes a file, the engine commits and projects it,
        // and a reader sees it.
        let (third, text) = pre_minute(2);
        feed.publish(&third, text.as_bytes());
        eventually(60, "I = Q = 3 while the archive is blocked", || {
            (heads(&mut admin) == (Some(3), Some(3))).then_some(())
        });
        assert_eq!(get(port, "/readyz").unwrap(), (200, "ready\n".to_owned()));
        let (quotes, trades) = warm_read(&scratch);
        assert_eq!(i64::try_from(quotes.len()).unwrap(), rows(PRE.1) * 2);
        assert_eq!(trade_ids(&trades), POST_TRADES);
        assert!(
            running.0.try_wait().unwrap().is_none(),
            "the archive run was still blocked throughout"
        );

        // The store fails every request from now on: the run gives up, B unchanged.
        s3.release();
        let outcome = eventually(180, "markets-archive gives up", || running.0.try_wait().unwrap());
        let said = fs::read_to_string(&archive_log).unwrap();
        eprintln!(
            "markets-archive: {outcome}\n{said}\nS3 requests: {:?}",
            s3.requests()
        );
        assert_eq!(outcome.code(), Some(1), "the run fails");
        assert!(said.contains("B unchanged"), "and says B is unchanged");
        assert!(
            said.contains("PutObject") || said.contains("archive/data/"),
            "naming the upload that failed"
        );

        // B did not move, so nothing can be evicted; every event row is still in the store.
        let verified: Option<i64> = admin
            .query_one("SELECT verified FROM ingestion.heads", &[])
            .unwrap()
            .get(0);
        assert_eq!(verified, None);
        assert_eq!(event_rows(&mut admin), (rows(PRE.1) * 2, rows(POST.1), 0));

        stop.stop();
        assert!(engine.join().unwrap().is_ok());
        feed_stop.stop();
    });
}

/// One object of [`MemoryS3`]: its bytes, its `x-amz-meta-*` headers and its Object Lock
/// retention (mode and end, as the PUT `?retention` gave them).
struct Stored {
    body: Vec<u8>,
    metadata: Vec<(String, String)>,
    retention: Option<(String, String)>,
}

/// The mode and the end of an Object Lock retention, from a PutObjectRetention body.
fn retention(body: &[u8]) -> (String, String) {
    let mut reader = quick_xml::Reader::from_reader(body);
    let (mut inside, mut mode, mut until) = (None, String::new(), String::new());
    let mut buf = Vec::new();
    loop {
        let event = reader.read_event_into(&mut buf).unwrap();
        if let quick_xml::events::Event::Start(start) = &event {
            inside = Some(String::from_utf8(start.local_name().as_ref().to_vec()).unwrap());
        } else if let quick_xml::events::Event::Text(text) = &event {
            let text = std::str::from_utf8(text).unwrap().to_owned();
            match inside.as_deref() {
                Some("Mode") => mode = text,
                Some("RetainUntilDate") => until = text,
                Some(_) | None => {}
            }
        } else if let quick_xml::events::Event::End(_) = &event {
            inside = None;
        } else if let quick_xml::events::Event::Eof = &event {
            break;
        }
        buf.clear();
    }
    assert!(
        !mode.is_empty() && !until.is_empty(),
        "a retention with a mode and an end"
    );
    (mode, until)
}

/// An S3-compatible bucket held in memory on the loopback interface, for `markets-archive`,
/// `markets-evict` (botocore and DuckDB) and `market_archive::S3`: PUT (with `If-None-Match`),
/// HEAD, GET with or without a range, ListObjectsV2 under a prefix, and PutObjectRetention
/// (Object Lock, stated on HEAD and GET), each object with one version (`?versionId=`), path
/// style, signatures not checked. Like a store that keeps no additional checksums, HEAD returns none: the ETag is
/// the MD5 of the bytes (as `python/tests/fake_s3.py`).
struct MemoryS3 {
    port: u16,
}

impl MemoryS3 {
    const BUCKET: &'static str = "example-archive";

    fn start() -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let objects: Mutex<BTreeMap<String, Stored>> = Mutex::default();
        // Ends with the drill's process.
        thread::spawn(move || {
            for request in server.incoming_requests() {
                Self::answer(request, &objects);
            }
        });
        Self { port }
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The ETag of a single PUT: the MD5 of its bytes, hex, quoted.
    fn etag(body: &[u8]) -> String {
        let hex: String = md5::Md5::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("\"{hex}\"")
    }

    /// The id of the one version of an object.
    fn version(body: &[u8]) -> String {
        format!("v{}", Self::etag(body).trim_matches('"'))
    }

    fn header(name: &str, value: &str) -> tiny_http::Header {
        tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
    }

    fn reply(request: tiny_http::Request, status: u16, body: Vec<u8>, headers: Vec<tiny_http::Header>) {
        let mut response = tiny_http::Response::from_data(body).with_status_code(status);
        for header in headers {
            response = response.with_header(header);
        }
        let _ = request.respond(response);
    }

    fn answer(mut request: tiny_http::Request, objects: &Mutex<BTreeMap<String, Stored>>) {
        let url = request.url().to_owned();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let bucket = format!("/{}", Self::BUCKET);
        let method = request.method().clone();
        // One version per key (the archive never overwrites one), named by its bytes.
        let asked = url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == "versionId")
            .map(|(_, value)| value.into_owned());
        let field = |request: &tiny_http::Request, name: &str| {
            request
                .headers()
                .iter()
                .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
                .map(|h| h.value.as_str().to_owned())
        };
        if path.trim_end_matches('/') == bucket {
            // ListObjectsV2, in one page.
            let prefix = url::form_urlencoded::parse(query.as_bytes())
                .find(|(name, _)| name == "prefix")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            let objects = objects.lock().unwrap();
            let keys: Vec<&String> = objects.keys().filter(|k| k.starts_with(&prefix)).collect();
            let contents: String = keys
                .iter()
                .map(|key| {
                    assert!(
                        !key.contains(['&', '<', '>']),
                        "a key the listing would have to escape"
                    );
                    format!(
                        "<Contents><Key>{key}</Key><Size>{}</Size></Contents>",
                        objects[*key].body.len()
                    )
                })
                .collect();
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>{}</Name><Prefix>{prefix}</Prefix>\
                 <KeyCount>{}</KeyCount><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>",
                Self::BUCKET,
                keys.len()
            );
            return Self::reply(
                request,
                200,
                body.into_bytes(),
                vec![Self::header("Content-Type", "application/xml")],
            );
        }
        let Some(key) = path.strip_prefix(&format!("{bucket}/")).map(str::to_owned) else {
            return Self::reply(
                request,
                404,
                b"<Error><Code>NoSuchBucket</Code></Error>".to_vec(),
                Vec::new(),
            );
        };
        match method {
            tiny_http::Method::Put => {
                if field(&request, "Content-Encoding").is_some_and(|v| v.contains("aws-chunked")) {
                    return Self::reply(
                        request,
                        400,
                        b"<Error><Code>NotImplemented</Code></Error>".to_vec(),
                        Vec::new(),
                    );
                }
                let mut body = Vec::new();
                io::Read::read_to_end(request.as_reader(), &mut body).unwrap();
                if url::form_urlencoded::parse(query.as_bytes()).any(|(name, _)| name == "retention") {
                    let found = objects
                        .lock()
                        .unwrap()
                        .get_mut(&key)
                        .filter(|stored| asked.as_ref().is_none_or(|v| *v == Self::version(&stored.body)))
                        .map(|stored| stored.retention = Some(retention(&body)))
                        .is_some();
                    let status = if found { 200 } else { 404 };
                    return Self::reply(request, status, Vec::new(), Vec::new());
                }
                let metadata = request
                    .headers()
                    .iter()
                    .filter_map(|h| {
                        let name = h.field.as_str().as_str().to_ascii_lowercase();
                        name.strip_prefix("x-amz-meta-")
                            .map(|name| (name.to_owned(), h.value.as_str().to_owned()))
                    })
                    .collect();
                let (etag, version) = (Self::etag(&body), Self::version(&body));
                {
                    let mut objects = objects.lock().unwrap();
                    if field(&request, "If-None-Match").as_deref() == Some("*") && objects.contains_key(&key)
                    {
                        drop(objects);
                        return Self::reply(
                            request,
                            412,
                            b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(),
                            Vec::new(),
                        );
                    }
                    objects.insert(
                        key,
                        Stored {
                            body,
                            metadata,
                            retention: None,
                        },
                    );
                }
                Self::reply(
                    request,
                    200,
                    Vec::new(),
                    vec![
                        Self::header("ETag", &etag),
                        Self::header("x-amz-version-id", &version),
                    ],
                );
            }
            tiny_http::Method::Head | tiny_http::Method::Get => {
                let range = field(&request, "Range");
                let (status, body, headers) = {
                    let objects = objects.lock().unwrap();
                    let Some(stored) = objects
                        .get(&key)
                        .filter(|stored| asked.as_ref().is_none_or(|v| *v == Self::version(&stored.body)))
                    else {
                        drop(objects);
                        return Self::reply(
                            request,
                            404,
                            b"<Error><Code>NoSuchKey</Code></Error>".to_vec(),
                            Vec::new(),
                        );
                    };
                    let length = stored.body.len();
                    let mut headers = vec![
                        Self::header("ETag", &Self::etag(&stored.body)),
                        Self::header("x-amz-version-id", &Self::version(&stored.body)),
                        Self::header("Last-Modified", "Mon, 05 Jan 2026 00:00:00 GMT"),
                        Self::header("Accept-Ranges", "bytes"),
                    ];
                    headers.extend(
                        stored
                            .metadata
                            .iter()
                            .map(|(name, value)| Self::header(&format!("x-amz-meta-{name}"), value)),
                    );
                    if let Some((mode, until)) = &stored.retention {
                        headers.push(Self::header("x-amz-object-lock-mode", mode));
                        headers.push(Self::header("x-amz-object-lock-retain-until-date", until));
                    }
                    match range.as_deref().and_then(|r| r.strip_prefix("bytes=")) {
                        Some(range) if method == tiny_http::Method::Get => {
                            let (start, end) = range.split_once('-').unwrap();
                            let first: usize = start.parse().unwrap();
                            let last = end.parse::<usize>().map_or(length - 1, |end| end.min(length - 1));
                            headers.push(Self::header(
                                "Content-Range",
                                &format!("bytes {first}-{last}/{length}"),
                            ));
                            (206, stored.body[first..=last].to_vec(), headers)
                        }
                        _ => (200, stored.body.clone(), headers),
                    }
                };
                // tiny_http sends no body for HEAD, and the whole object's length.
                Self::reply(request, status, body, headers);
            }
            tiny_http::Method::Post
            | tiny_http::Method::Delete
            | tiny_http::Method::Connect
            | tiny_http::Method::Options
            | tiny_http::Method::Trace
            | tiny_http::Method::Patch
            | tiny_http::Method::NonStandard(_) => Self::reply(request, 405, Vec::new(), Vec::new()),
        }
    }
}

/// The configuration of `markets-archive` and `markets-evict` for the scratch store and `s3`:
/// the server's administrator publishes; eviction logs in as the same user with the role
/// `markets_evict` only, keeps one day, asks for an overlap period of one day (which
/// [`age_releases`] lets pass), and waits up to two minutes for its lock.
fn archive_config(scratch: &Scratch, s3: &MemoryS3, work: &Path) -> (PathBuf, Option<String>) {
    let address = server_address(&scratch.config);
    let user = scratch.config.get_user().unwrap();
    let password = scratch
        .config
        .get_password()
        .map(|p| String::from_utf8(p.to_vec()).unwrap());
    let password_env = if password.is_some() {
        "password_env = \"DRILL_DATABASE_PASSWORD\"\n"
    } else {
        ""
    };
    let url = format!(
        "postgresql://{user}@{}:{}/{SCRATCH}?sslmode=disable",
        address.ip(),
        address.port()
    );
    let config = work.join("markets.toml");
    fs::write(
        &config,
        format!(
            "[database]\nurl = \"{url}\"\n{password_env}\
             [s3]\nbucket = \"{}\"\nendpoint = \"{}\"\nregion = \"us-east-1\"\n\
             access_key_id_env = \"DRILL_S3_KEY_ID\"\nsecret_access_key_env = \"DRILL_S3_SECRET\"\n\
             [archive]\nwork_dir = \"{}\"\nduckdb_threads = 1\nduckdb_memory_mib = 256\nretain_days = 30\n\
             [evict]\nurl = \"{url}&options=-c%20role%3Dmarkets_evict\"\n{password_env}\
             keep_days = 1\noverlap_days = 1\nlock_timeout_seconds = 120\n",
            MemoryS3::BUCKET,
            s3.endpoint(),
            work.join("archive-work").display()
        ),
    )
    .unwrap();
    (config, password)
}

/// As if every release recorded had been verified two days ago, past the overlap period.
fn age_releases(admin: &mut Client) {
    admin
        .execute(
            "UPDATE ingestion.releases SET recorded_ns = recorded_ns - 2 * 86400000000000",
            &[],
        )
        .unwrap();
}

/// `program` (markets-archive or markets-evict) with `args`, under `config`, its standard
/// output and error in `log`.
fn python_program(
    program: &Path,
    args: &[&str],
    config: &Path,
    password: Option<&str>,
    log: &Path,
) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("MARKETS_CONFIG", config)
        .env("DRILL_S3_KEY_ID", "example-access")
        .env("DRILL_S3_SECRET", "example-secret")
        .stdout(fs::File::create(log.with_extension("out")).unwrap())
        .stderr(fs::File::create(log).unwrap());
    if let Some(password) = password {
        command.env("DRILL_DATABASE_PASSWORD", password);
    }
    command
}

/// What a reader sees of the stand-in feed's day through the query layer with the archive:
/// the batches up to B from the release, read from `s3` by `market_archive`, the rest from the
/// store. Also the release read.
fn archive_read(
    scratch: &Scratch,
    s3: &MemoryS3,
) -> (
    Vec<market_query::QuoteRow>,
    Vec<market_query::TradeRow>,
    Option<market_core::BatchId>,
) {
    let mut reader = scratch.as_login(READER, PASSWORD).connect(NoTls).unwrap();
    let manifest = scratch.as_login(READER, PASSWORD).connect(NoTls).unwrap();
    let bucket = market_archive::S3::new(
        &s3.endpoint(),
        MemoryS3::BUCKET,
        "us-east-1",
        ("example-access".to_owned(), "example-secret".to_owned()),
        Duration::from_secs(30),
    )
    .unwrap();
    let mut lake = market_archive::Lake::new(manifest, bucket);
    let request = day_request(&mut reader);
    let mut store = Store::with_archive(&mut reader, &mut lake);
    let quotes = store.quotes(&request).unwrap();
    let trades = store.trades(&request).unwrap();
    assert_eq!(quotes.released, trades.released);
    (quotes.data, trades.data, trades.released)
}

/// Eviction interrupted: `markets-evict` is killed (SIGKILL) halfway through dropping a day, after
/// its chunks are gone in its transaction and before the eviction is recorded. The day is whole
/// again; the next run evicts it; every answer through the archive is the one the store gave
/// while it held the rows, and the store alone refuses rather than answer without them.
#[test]
#[ignore = "a failure drill: run it with --ignored (docs/DRILLS.md)"]
fn eviction_interrupted() {
    let program = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| panic!("eviction_interrupted needs {name}"))
    };
    let (archive, evict) = (program("MARKETS_DRILL_ARCHIVE"), program("MARKETS_DRILL_EVICT"));
    let _turn = one_at_a_time();
    let scratch = store();
    let mut admin = scratch.admin();
    let originals = tempfile::tempdir().unwrap();
    let feed = Feed::new([PRE, POST]);
    let feed_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = free_port();
    let settings = drill_settings(
        &feed_server,
        originals.path(),
        port,
        scratch.as_login(LOGIN, PASSWORD),
    );
    let s3 = MemoryS3::start();
    let work = tempfile::tempdir().unwrap();
    let (config, password) = archive_config(&scratch, &s3, work.path());
    let run = |program: &Path, args: &[&str], log: &str| {
        let log = work.path().join(log);
        let mut command = python_program(program, args, &config, password.as_deref(), &log);
        let status = command.status().unwrap();
        let said = format!(
            "{}{}",
            fs::read_to_string(log.with_extension("out")).unwrap(),
            fs::read_to_string(&log).unwrap()
        );
        eprintln!("{}: {status}\n{said}", log.display());
        (status, said)
    };
    // Only recording the eviction waits for ingestion.evictions: the day's chunks are dropped by
    // then, in the eviction's transaction.
    let evictor_waiting = |admin: &mut Client| -> bool {
        admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity a JOIN pg_locks l ON l.pid = a.pid AND NOT l.granted
                  WHERE a.datname = $1 AND a.application_name = 'markets-evict'
                    AND l.relation = 'ingestion.evictions'::regclass",
                &[&SCRATCH],
            )
            .unwrap()
            .get::<_, i64>(0)
            > 0
    };
    let evictor_sessions = |admin: &mut Client| -> i64 {
        admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND application_name = 'markets-evict'",
                &[&SCRATCH],
            )
            .unwrap()
            .get(0)
    };
    let evictions = |admin: &mut Client| -> Vec<(i32, i64)> {
        admin
            .query(
                "SELECT day, through_batch FROM ingestion.evictions ORDER BY 1, 2",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    };

    let feed_stop = Stop::default();
    let stop = Stop::default();
    thread::scope(|scope| {
        let stops = [&stop, &feed_stop];
        let _stop_all = StopAll(&stops);
        scope.spawn(|| feed.serve(&feed_server, &feed_stop));
        let engine = scope.spawn(|| run_until(&settings, &stop));
        eventually(60, "/readyz is 200", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });
        eventually(60, "I = Q = 2", || {
            (heads(&mut admin) == (Some(2), Some(2))).then_some(())
        });
        // As if committed a day earlier, so the nightly run has closed batches to publish.
        admin
            .execute(
                "UPDATE ingestion.batches SET committed_ns = committed_ns - 86400000000000",
                &[],
            )
            .unwrap();
        let (status, _) = run(&archive, &[], "archive.log");
        assert!(status.success(), "markets-archive publishes the release");
        let verified: Option<i64> = admin
            .query_one("SELECT verified FROM ingestion.heads", &[])
            .unwrap()
            .get(0);
        assert_eq!(verified, Some(2));
        age_releases(&mut admin);

        // What the store answers while it holds every row, and the same through the archive.
        let (quotes, trades) = warm_read(&scratch);
        assert_eq!(i64::try_from(quotes.len()).unwrap(), rows(PRE.1));
        assert_eq!(trade_ids(&trades), POST_TRADES);
        let stored = event_rows(&mut admin);
        assert_eq!(stored, (rows(PRE.1), rows(POST.1), 0));
        let released = Some(market_core::BatchId::new(2).unwrap());
        assert_eq!(
            archive_read(&scratch, &s3),
            (quotes.clone(), trades.clone(), released)
        );

        // The dry run says what would go and why, and drops nothing.
        let (status, said) = run(&evict, &["--dry-run"], "evict-dry.log");
        assert!(status.success());
        assert!(said.contains(&format!("{DAY}: would evict")), "{said}");
        assert!(said.contains("safe: B is batch 2"), "{said}");
        assert_eq!(event_rows(&mut admin), stored);

        // Killed mid-eviction: recording the eviction waits for a lock the drill holds, after the
        // day's chunks are dropped in the eviction's own transaction.
        let mut holder = scratch.admin();
        let mut held = holder.transaction().unwrap();
        held.batch_execute("LOCK TABLE ingestion.evictions IN EXCLUSIVE MODE")
            .unwrap();
        let log = work.path().join("evict-killed.log");
        let mut running = Process(
            python_program(&evict, &[], &config, password.as_deref(), &log)
                .spawn()
                .unwrap(),
        );
        eventually(120, "markets-evict waits to record the eviction", || {
            evictor_waiting(&mut admin).then_some(())
        });
        running.0.kill().unwrap();
        running.0.wait().unwrap();
        held.rollback().unwrap();
        eventually(60, "the killed eviction's session has ended", || {
            (evictor_sessions(&mut admin) == 0).then_some(())
        });
        // The day is whole, nothing is recorded, B and the engine are as they were.
        assert_eq!(event_rows(&mut admin), stored);
        assert_eq!(evictions(&mut admin), []);
        assert_eq!(heads(&mut admin), (Some(2), Some(2)));
        assert_eq!(warm_read(&scratch), (quotes.clone(), trades.clone()));
        eventually(60, "/readyz is 200 after the killed eviction", || {
            get(port, "/readyz").filter(|(status, _)| *status == 200)
        });

        // The next run evicts the day.
        let (status, said) = run(&evict, &[], "evict.log");
        assert!(status.success());
        assert!(said.contains(&format!("{DAY}: evicted")), "{said}");
        assert_eq!(event_rows(&mut admin), (0, 0, 0));
        let day: i32 = 1_767_571_200 / 86_400;
        assert_eq!(evictions(&mut admin), [(day, 2)]);

        // Through the archive every answer is unchanged; the store alone says it no longer has them.
        assert_eq!(archive_read(&scratch, &s3), (quotes, trades, released));
        let mut reader = scratch.as_login(READER, PASSWORD).connect(NoTls).unwrap();
        let request = day_request(&mut reader);
        let refused = Store::new(&mut reader).trades(&request);
        assert!(
            matches!(
                refused,
                Err(market_query::QueryError::Source(market_query::RouteError::Recent(
                    market_store::recent::ReadError::Evicted(through)
                ))) if through.get() == 2
            ),
            "{refused:?}"
        );
        assert_eq!(get(port, "/readyz").unwrap(), (200, "ready\n".to_owned()));

        stop.stop();
        assert!(engine.join().unwrap().is_ok());
        feed_stop.stop();
    });
}

/// A correction to an evicted day: a report published later for the day `markets-evict` has
/// dropped stops the projector there (`ProjectError::Evicted`, visible as I − Q), and nothing
/// is projected over the missing rows. `markets-evict --restore` puts the day back from the
/// release files; the projector then takes the correction, the serving tables are what the
/// events say, and the store answers as the release with the newer batch does. Once a release
/// holds the correction, the day is evicted again, and the archive answers alike.
#[test]
#[ignore = "a failure drill: run it with --ignored (docs/DRILLS.md)"]
fn eviction_restored() {
    let program = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| panic!("eviction_restored needs {name}"))
    };
    let (archive, evict) = (program("MARKETS_DRILL_ARCHIVE"), program("MARKETS_DRILL_EVICT"));
    let _turn = one_at_a_time();
    let scratch = store();
    let mut admin = scratch.admin();
    let originals = tempfile::tempdir().unwrap();
    let feed = Feed::new([PRE, POST]);
    let feed_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = free_port();
    let settings = drill_settings(
        &feed_server,
        originals.path(),
        port,
        scratch.as_login(LOGIN, PASSWORD),
    );
    let s3 = MemoryS3::start();
    let work = tempfile::tempdir().unwrap();
    let (config, password) = archive_config(&scratch, &s3, work.path());
    let run = |program: &Path, args: &[&str], log: &str| {
        let log = work.path().join(log);
        let mut command = python_program(program, args, &config, password.as_deref(), &log);
        let status = command.status().unwrap();
        let said = format!(
            "{}{}",
            fs::read_to_string(log.with_extension("out")).unwrap(),
            fs::read_to_string(&log).unwrap()
        );
        eprintln!("{}: {status}\n{said}", log.display());
        (status, said)
    };
    // The nightly run, over batches committed (as if) a day earlier.
    let publish = |admin: &mut Client, log: &str| {
        admin
            .execute(
                "UPDATE ingestion.batches SET committed_ns = committed_ns - 86400000000000",
                &[],
            )
            .unwrap();
        let (status, _) = run(&archive, &[], log);
        assert!(status.success(), "markets-archive publishes the release");
        age_releases(admin);
    };
    let evictions = |admin: &mut Client| -> Vec<(i32, i64, bool)> {
        admin
            .query(
                "SELECT day, through_batch, restored_ns IS NOT NULL FROM ingestion.evictions
                  ORDER BY eviction_id",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    };
    let day: i32 = 1_767_571_200 / 86_400;
    // A sixth report of the day, published four minutes after the others, in a file of its own.
    let late = (
        "XLON-post-2026-01-05T10_05.csv",
        POST.1
            .lines()
            .take(2)
            .map(|line| line.replace("T-0001", "T-0006").replace("T10:01:00", "T10:05:00"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    );

    let feed_stop = Stop::default();
    let stop = Stop::default();
    thread::scope(|scope| {
        let stops = [&stop, &feed_stop];
        let _stop_all = StopAll(&stops);
        scope.spawn(|| feed.serve(&feed_server, &feed_stop));
        let engine = scope.spawn(|| run_until(&settings, &stop));
        eventually(60, "I = Q = 2", || {
            (heads(&mut admin) == (Some(2), Some(2))).then_some(())
        });
        publish(&mut admin, "archive.log");
        let (status, said) = run(&evict, &[], "evict.log");
        assert!(
            status.success() && said.contains(&format!("{DAY}: evicted")),
            "{said}"
        );
        assert_eq!(event_rows(&mut admin), (0, 0, 0));
        assert_eq!(evictions(&mut admin), [(day, 2, false)]);

        // The correction is taken in, and not projected over the evicted day.
        feed.publish(late.0, late.1.as_bytes());
        eventually(120, "I = 3", || (heads(&mut admin).0 == Some(3)).then_some(()));
        thread::sleep(Duration::from_secs(5));
        assert_eq!(
            heads(&mut admin),
            (Some(3), Some(2)),
            "Q stays before the evicted day"
        );
        assert_eq!(event_rows(&mut admin), (0, 1, 0));

        // A dry run restores nothing; the restore puts the day back, and the projector goes on.
        let (status, said) = run(&evict, &["--dry-run", "--restore", DAY], "restore-dry.log");
        assert!(
            status.success() && said.contains(&format!("{DAY}: would restore")),
            "{said}"
        );
        assert_eq!(event_rows(&mut admin), (0, 1, 0));
        let (status, said) = run(&evict, &["--restore", DAY], "restore.log");
        assert!(status.success(), "{said}");
        assert!(
            said.contains(&format!("{DAY}: restored {} quote_events", rows(PRE.1))),
            "{said}"
        );
        assert_eq!(evictions(&mut admin), [(day, 2, true)]);
        eventually(120, "Q = 3 after the restore", || {
            (heads(&mut admin) == (Some(3), Some(3))).then_some(())
        });
        assert_eq!(event_rows(&mut admin), (rows(PRE.1), rows(POST.1) + 1, 0));
        assert_serving_matches_events(&scratch, &mut admin);
        let (quotes, trades) = warm_read(&scratch);
        let mut with_late: Vec<String> = POST_TRADES.iter().map(|&id| id.to_owned()).collect();
        with_late.push("T-0006".to_owned());
        assert_eq!(trade_ids(&trades), with_late);
        let released = Some(market_core::BatchId::new(2).unwrap());
        assert_eq!(
            archive_read(&scratch, &s3),
            (quotes.clone(), trades.clone(), released)
        );

        // Released, the day goes again, and the archive alone answers as the store did.
        publish(&mut admin, "archive-2.log");
        let (status, said) = run(&evict, &[], "evict-2.log");
        assert!(
            status.success() && said.contains(&format!("{DAY}: evicted")),
            "{said}"
        );
        assert_eq!(event_rows(&mut admin), (0, 0, 0));
        assert_eq!(evictions(&mut admin), [(day, 2, true), (day, 3, false)]);
        let released = Some(market_core::BatchId::new(3).unwrap());
        assert_eq!(archive_read(&scratch, &s3), (quotes, trades, released));

        stop.stop();
        assert!(engine.join().unwrap().is_ok());
        feed_stop.stop();
    });
}
