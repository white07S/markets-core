//! The scheduler against an in-memory feed, a scripted ledger and a fixed clock, on a temporary
//! landing area. A "crash" is the end of a run whose ledger failed: the queue and the retry list
//! are dropped with the scheduler, and only the landing area and the ledger's records remain,
//! which is all a killed process leaves. No test sleeps or touches the network.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test helpers outside #[test] functions; a failed unwrap or index is a failed test, and counts are small"
)]

use std::collections::BTreeMap;
use std::fs;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::{Condvar, Mutex};

use market_core::{FeedId, FileName, FileVersionId, FileVersionKey, ReceivedAt, UtcNanos};
use market_ingest::{
    Clock, Commit, Discovery, FeedAdapter, FileDate, FileError, Landing, Ledger, Limits, Listing, Opened,
    Outcome, ParsedFile, Report, Scheduler, Source, Stage, Version, dmd_feed, parse,
};

const NOW: i64 = 1_767_608_000_000_000_000;

/// A minute file of the `lse-pre` feed with one quote, all files the same length.
fn file(minute: u32) -> (Listing, Vec<u8>) {
    let name = format!("XLON-pre-2026-01-05T10_{minute:02}.csv");
    let csv = format!(
        "distributionTime;sourceVenue;instrumentId;instrumentIdentificationCode;bidLimitPrice;bidLimitSize;offerLimitPrice;offerLimitSize\n\
         2026-01-05T10:{minute:02}:01Z;1;101;ZZ0000000016;10;5;11;5\n"
    );
    let listing = Listing {
        name: FileName::parse(&name).unwrap(),
        date: FileDate::parse("2026-01-05").unwrap(),
        key: name,
    };
    (listing, csv.into_bytes())
}

/// A feed held in memory. Its catalogue can be emptied (files expire upstream); it counts
/// fetches and can be waited on until a number of them happened.
struct Feed {
    files: Mutex<Vec<(Listing, Vec<u8>)>>,
    fetches: Mutex<usize>,
    /// Fetches to fail before the next one succeeds.
    failing: Mutex<usize>,
    fetched: Condvar,
    feed: market_ingest::Feed,
    /// Archives the catalogue lists besides the files.
    archives: u64,
}

impl Feed {
    fn new(minutes: impl IntoIterator<Item = u32>) -> Self {
        Self {
            files: Mutex::new(minutes.into_iter().map(file).collect()),
            fetches: Mutex::new(0),
            failing: Mutex::new(0),
            fetched: Condvar::new(),
            feed: dmd_feed("lse-pre").unwrap().feed().unwrap(),
            archives: 0,
        }
    }

    fn fetches(&self) -> usize {
        *self.fetches.lock().unwrap()
    }

    fn wait_for_fetches(&self, n: usize) {
        let mut fetches = self.fetches.lock().unwrap();
        while *fetches < n {
            fetches = self.fetched.wait(fetches).unwrap();
        }
    }
}

#[derive(Debug)]
struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not listed")
    }
}

impl std::error::Error for Gone {}

impl FeedAdapter for &Feed {
    type Error = Gone;

    fn discover(&self) -> Result<Discovery, Gone> {
        Ok(Discovery {
            listings: self
                .files
                .lock()
                .unwrap()
                .iter()
                .map(|(l, _)| l.clone())
                .collect(),
            archives: self.archives,
        })
    }

    fn fetch(&self, listing: &Listing) -> Result<Vec<u8>, Gone> {
        *self.fetches.lock().unwrap() += 1;
        self.fetched.notify_all();
        let mut failing = self.failing.lock().unwrap();
        if *failing > 0 {
            *failing -= 1;
            return Err(Gone);
        }
        drop(failing);
        let files = self.files.lock().unwrap();
        files
            .iter()
            .find(|(l, _)| l == listing)
            .map(|(_, b)| b.clone())
            .ok_or(Gone)
    }

    fn parse(&self, _name: &FileName, version: FileVersionId, bytes: &[u8]) -> Result<ParsedFile, FileError> {
        parse(&self.feed, version, bytes)
    }
}

/// How the ledger misbehaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// The database is unreachable.
    Down,
    /// `open` works, `commit` fails without applying.
    CommitFails,
    /// `commit` applies, then the reply is lost.
    ReplyLost,
    /// `commit` panics (a bug in the ledger or the store's client).
    Panics,
}

#[derive(Default)]
struct Records {
    versions: BTreeMap<FileVersionKey, (FileVersionId, ReceivedAt)>,
    /// Applied commits per version; more than one would be a duplicate.
    applied: BTreeMap<FileVersionId, (usize, usize)>,
    /// The listing time each applied commit was given, in commit order.
    listed: Vec<Option<UtcNanos>>,
    commits_in_progress: usize,
}

/// A ledger keeping the trait's contract in memory, with scripted faults and an optional gate
/// that holds every commit until opened (a slow database).
struct FakeLedger {
    records: Mutex<Records>,
    fault: Mutex<Fault>,
    gate: Mutex<bool>,
    gate_changed: Condvar,
}

#[derive(Debug)]
struct Unreachable;

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("database unreachable")
    }
}

impl std::error::Error for Unreachable {}

impl FakeLedger {
    fn new(fault: Fault) -> Self {
        Self {
            records: Mutex::new(Records::default()),
            fault: Mutex::new(fault),
            gate: Mutex::new(true),
            gate_changed: Condvar::new(),
        }
    }

    fn set_fault(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }

    fn set_gate(&self, open: bool) {
        *self.gate.lock().unwrap() = open;
        self.gate_changed.notify_all();
    }

    /// The committed versions: key → (events committed, times applied).
    fn committed(&self) -> BTreeMap<String, (usize, usize)> {
        let records = self.records.lock().unwrap();
        records
            .versions
            .iter()
            .filter_map(|(key, (id, _))| {
                records
                    .applied
                    .get(id)
                    .map(|a| (key.name.as_str().to_owned(), *a))
            })
            .collect()
    }

    fn listed(&self) -> Vec<Option<UtcNanos>> {
        self.records.lock().unwrap().listed.clone()
    }

    fn received(&self) -> Vec<ReceivedAt> {
        self.records
            .lock()
            .unwrap()
            .versions
            .values()
            .map(|(_, r)| *r)
            .collect()
    }
}

impl Ledger for FakeLedger {
    type Error = Unreachable;

    fn open(&self, key: &FileVersionKey, received: ReceivedAt) -> Result<Opened, Unreachable> {
        if *self.fault.lock().unwrap() == Fault::Down {
            return Err(Unreachable);
        }
        let mut records = self.records.lock().unwrap();
        let next = FileVersionId::new(i64::try_from(records.versions.len()).unwrap() + 1).unwrap();
        let (id, _) = *records.versions.entry(key.clone()).or_insert((next, received));
        Ok(if records.applied.contains_key(&id) {
            Opened::Committed
        } else {
            Opened::Pending(id)
        })
    }

    fn commit(&self, version: &Version<'_>, outcome: Outcome<'_>) -> Result<Commit, Unreachable> {
        assert_eq!(
            Some(version.id),
            self.records
                .lock()
                .unwrap()
                .versions
                .get(version.key)
                .map(|(id, _)| *id),
            "commits the version it opened"
        );
        assert!(!version.bytes.is_empty(), "with the bytes it parsed");
        assert!(
            *self.fault.lock().unwrap() != Fault::Panics,
            "the ledger panicked"
        );
        let mut gate = self.gate.lock().unwrap();
        self.records.lock().unwrap().commits_in_progress += 1;
        while !*gate {
            gate = self.gate_changed.wait(gate).unwrap();
        }
        drop(gate);
        let fault = *self.fault.lock().unwrap();
        let mut records = self.records.lock().unwrap();
        records.commits_in_progress -= 1;
        if matches!(fault, Fault::Down | Fault::CommitFails) {
            return Err(Unreachable);
        }
        let events = match outcome {
            Outcome::Parsed(file) => file.events.len(),
            Outcome::Refused(_) => 0,
        };
        let applied = records.applied.entry(version.id).or_insert((events, 0));
        applied.1 += 1;
        let result = if applied.1 == 1 {
            records.listed.push(version.listed);
            Commit::Applied
        } else {
            Commit::AlreadyCommitted
        };
        // A real ledger never applies twice; count it, so a test sees a duplicate if one came.
        if fault == Fault::ReplyLost {
            return Err(Unreachable);
        }
        Ok(result)
    }
}

struct Fixed(UtcNanos);

impl Clock for Fixed {
    fn now(&self) -> UtcNanos {
        self.0
    }
}

fn clock() -> Fixed {
    Fixed(UtcNanos::from_nanos(NOW))
}

fn limits(downloads: usize, workers: usize, files: usize, bytes: u64) -> Limits {
    Limits {
        downloads: NonZeroUsize::new(downloads).unwrap(),
        parse_workers: NonZeroUsize::new(workers).unwrap(),
        queue_files: NonZeroUsize::new(files).unwrap(),
        queue_bytes: NonZeroU64::new(bytes).unwrap(),
        waiting_bytes: Limits::default().waiting_bytes,
    }
}

fn run(feed: &Feed, landing: &Landing, ledger: &FakeLedger, rounds: u64) -> Report {
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: feed,
    }];
    let clock = clock();
    let scheduler = Scheduler::new(&sources, landing, ledger, &clock, Limits::default());
    scheduler.run(|report| report.rounds < rounds)
}

fn names(minutes: impl IntoIterator<Item = u32>) -> Vec<String> {
    minutes
        .into_iter()
        .map(|m| file(m).0.name.as_str().to_owned())
        .collect()
}

fn assert_each_committed_once(ledger: &FakeLedger, minutes: impl IntoIterator<Item = u32> + Clone) {
    let committed = ledger.committed();
    assert_eq!(committed.keys().cloned().collect::<Vec<_>>(), names(minutes));
    for (name, (events, applied)) in committed {
        assert_eq!((events, applied), (1, 1), "{name}");
    }
}

#[test]
fn the_archives_a_feed_lists_are_reported_per_round_and_not_taken_in() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed {
        archives: 2,
        ..Feed::new(0..3)
    };
    let ledger = FakeLedger::new(Fault::None);
    let report = run(&feed, &landing, &ledger, 2);
    assert_eq!(report.archives_listed, 2, "the latest round's count, not a total");
    assert_eq!(feed.fetches(), 3);
    assert_each_committed_once(&ledger, 0..3);
}

#[test]
fn every_listed_file_is_landed_parsed_and_committed_once_at_the_clocks_time() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..6);
    let ledger = FakeLedger::new(Fault::None);
    let report = run(&feed, &landing, &ledger, 1);
    assert_eq!((report.landed, report.committed, report.recovered), (6, 6, 0));
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_each_committed_once(&ledger, 0..6);
    assert!(ledger.received().iter().all(|r| r.utc().nanos() == NOW));
    // Each was listed in the catalogue response read at the clock's time.
    assert_eq!(ledger.listed(), vec![Some(UtcNanos::from_nanos(NOW)); 6]);

    // The next run finds everything kept and committed: no download, no second commit.
    let fetches = feed.fetches();
    let report = run(&feed, &landing, &ledger, 1);
    assert_eq!(
        (report.recovered, report.already_committed, report.committed),
        (6, 6, 0)
    );
    assert_eq!(feed.fetches(), fetches, "a kept file is not downloaded again");
    assert_each_committed_once(&ledger, 0..6);
}

/// A clock moved by the test.
struct Stepped(Mutex<i64>);

impl Clock for Stepped {
    fn now(&self) -> UtcNanos {
        UtcNanos::from_nanos(*self.0.lock().unwrap())
    }
}

#[test]
fn a_download_retried_keeps_the_time_the_file_was_first_listed() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    *feed.failing.lock().unwrap() = 1;
    let ledger = FakeLedger::new(Fault::None);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = Stepped(Mutex::new(NOW));
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, Limits::default());
    // Five minutes between rounds: the first round lists the file and fails to download it.
    let report = scheduler.run(|report| {
        *clock.0.lock().unwrap() += 300_000_000_000;
        report.rounds < 2
    });
    assert_eq!((report.landed, report.committed), (1, 1), "{report:?}");
    assert_eq!(
        ledger.listed(),
        vec![Some(UtcNanos::from_nanos(NOW))],
        "listed at the first round's catalogue read, not the retry's"
    );
}

#[test]
fn a_crash_between_landing_and_parsing_loses_nothing_after_the_feed_forgot_the_files() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..6);
    let ledger = FakeLedger::new(Fault::Down);
    let report = run(&feed, &landing, &ledger, 1);
    assert_eq!((report.landed, report.committed), (6, 0));
    assert!(report.failures.iter().all(|f| f.stage == Stage::Ledger));
    assert!(ledger.committed().is_empty());

    // The process is gone; the catalogue no longer lists the files; the database is back.
    feed.files.lock().unwrap().clear();
    ledger.set_fault(Fault::None);
    let report = run(&feed, &landing, &ledger, 1);
    assert_eq!((report.recovered, report.committed), (6, 6));
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_each_committed_once(&ledger, 0..6);
    // A recovered file's received time is when it was kept, not the restart's clock; its listing
    // time is the one the first run recorded.
    assert!(ledger.received().iter().all(|r| r.utc().nanos() != NOW));
    assert_eq!(ledger.listed(), vec![Some(UtcNanos::from_nanos(NOW)); 6]);
}

#[test]
fn a_file_downloaded_only_after_a_restart_keeps_the_time_it_was_first_listed() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    let ledger = FakeLedger::new(Fault::None);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    // The first run lists the file, fails to download it, and stops.
    *feed.failing.lock().unwrap() = 1;
    let first = Stepped(Mutex::new(NOW));
    let report = Scheduler::new(&sources, &landing, &ledger, &first, Limits::default()).run(|_| false);
    assert_eq!(report.landed, 0, "{report:?}");
    // Restarted an hour later, it downloads and commits it.
    let later = Stepped(Mutex::new(NOW + 3_600_000_000_000));
    let report = Scheduler::new(&sources, &landing, &ledger, &later, Limits::default()).run(|_| false);
    assert_eq!((report.landed, report.committed), (1, 1), "{report:?}");
    assert_eq!(
        ledger.listed(),
        vec![Some(UtcNanos::from_nanos(NOW))],
        "listed at the first run's catalogue read, not the restart's"
    );
}

#[test]
fn a_crash_between_registering_and_committing_commits_the_same_versions_once() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..4);
    let ledger = FakeLedger::new(Fault::CommitFails);
    run(&feed, &landing, &ledger, 1);
    assert!(ledger.committed().is_empty());
    let registered = ledger.records.lock().unwrap().versions.clone();
    assert_eq!(registered.len(), 4);

    ledger.set_fault(Fault::None);
    let report = run(&feed, &landing, &ledger, 1);
    assert_eq!(report.committed, 4);
    assert_each_committed_once(&ledger, 0..4);
    assert_eq!(
        ledger.records.lock().unwrap().versions,
        registered,
        "same ids, same received times"
    );
}

#[test]
fn a_commit_whose_reply_was_lost_is_not_committed_again() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..4);
    let ledger = FakeLedger::new(Fault::ReplyLost);
    let report = run(&feed, &landing, &ledger, 1);
    assert_eq!((report.landed, report.committed), (4, 0));
    assert_eq!(
        ledger.committed().len(),
        4,
        "applied, though the replies were lost"
    );

    ledger.set_fault(Fault::None);
    let report = run(&feed, &landing, &ledger, 1);
    assert_eq!(
        (report.recovered, report.already_committed, report.committed),
        (4, 4, 0)
    );
    assert_each_committed_once(&ledger, 0..4);
}

#[test]
fn a_ledger_failure_is_retried_from_the_landing_area_at_the_next_round() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..3);
    let ledger = FakeLedger::new(Fault::Down);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, limits(1, 1, 64, 1 << 20));
    let mut failures = Vec::new();
    // Rounds follow each other without a pause; the database comes back once each file failed.
    let report = scheduler.run(|report| {
        failures.extend(report.failures.iter().map(|f| f.stage));
        if failures.len() >= 3 {
            ledger.set_fault(Fault::None);
        }
        report.committed < 3
    });
    assert!(
        failures.len() >= 3 && failures.iter().all(|&stage| stage == Stage::Ledger),
        "{failures:?}"
    );
    assert_eq!((report.landed, report.committed), (3, 3));
    assert_eq!(feed.fetches(), 3, "the retry reads the kept bytes, not the feed");
    assert_each_committed_once(&ledger, 0..3);
    assert!(ledger.received().iter().all(|r| r.utc().nanos() == NOW));
}

#[test]
fn a_file_the_parser_refuses_is_committed_as_quarantined() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    let (mut listing, bytes) = file(1);
    let name = "XLON-post-2026-01-05T10_01.csv";
    listing.name = FileName::parse(name).unwrap();
    feed.files.lock().unwrap().push((listing, bytes));
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: market_ingest::Dmd::new(
            "https://dmd.example.com/api/web",
            &dmd_feed("lse-pre").unwrap(),
            Unused,
        )
        .unwrap(),
    }];
    // The DMD adapter refuses a post-trade name in a pre-trade feed; land them first through
    // the in-memory feed, then let recovery hand them to the DMD adapter's parser.
    let ledger = FakeLedger::new(Fault::Down);
    run(&feed, &landing, &ledger, 1);
    ledger.set_fault(Fault::None);
    let clock = clock();
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, Limits::default());
    let report = scheduler.run(|_| false);
    assert_eq!(scheduler.feed_usage()[&feed.feed.id].discovered_at, None);
    assert_eq!((report.committed, report.quarantined), (1, 1));
    let committed = ledger.committed();
    assert_eq!(committed[name], (0, 1));
}

/// An HTTP port for a DMD adapter that must not be asked anything.
struct Unused;

impl market_ingest::HttpGet for Unused {
    fn get(&self, _url: &str) -> Result<Vec<u8>, market_ingest::HttpError> {
        Err(market_ingest::HttpError("offline".to_owned()))
    }
}

#[test]
fn the_queue_bounds_hold_under_a_slow_ledger() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..40);
    let size = u64::try_from(file(0).1.len()).unwrap();
    let ledger = FakeLedger::new(Fault::None);
    ledger.set_gate(false);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    // Room for five files by bytes (two of them in the stalled commits), eight by count.
    let limits = limits(4, 2, 8, 5 * size);
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, limits);
    // Opens the gate however the test ends, so a failed assertion fails instead of hanging.
    struct Opens<'a>(&'a FakeLedger);
    impl Drop for Opens<'_> {
        fn drop(&mut self) {
            self.0.set_gate(true);
        }
    }
    let report = std::thread::scope(|scope| {
        let _opens = Opens(&ledger);
        let running = scope.spawn(|| scheduler.run(|_| false));
        // Five files held (two in the stalled commits) and four downloads waiting to queue
        // theirs: nine fetches, and no more until a commit finishes.
        feed.wait_for_fetches(9);
        while scheduler.queue_usage().waits < 4 {
            assert!(feed.fetches() <= 9, "downloads went on while the commits stalled");
            std::thread::yield_now();
        }
        let usage = scheduler.queue_usage();
        assert_eq!((usage.files, usage.bytes), (5, 5 * size));
        let live = scheduler.feed_usage()[&feed.feed.id];
        assert_eq!(live.queue_bytes, usage.bytes);
        assert_eq!(live.discovered_at, Some(clock.now()));
        assert_eq!(feed.fetches(), 9);
        assert_eq!(ledger.committed().len(), 0);
        ledger.set_gate(true);
        running.join().unwrap()
    });
    assert_eq!(scheduler.feed_usage()[&feed.feed.id].queue_bytes, 0);
    assert_eq!((report.landed, report.committed), (40, 40));
    assert!(report.queue.peak_bytes <= 5 * size, "{report:?}");
    assert!(report.queue.peak_files <= 5, "{report:?}");
    assert_eq!((report.queue.files, report.queue.bytes), (0, 0));
    assert_eq!(ledger.records.lock().unwrap().commits_in_progress, 0);
    assert_each_committed_once(&ledger, 0..40);
}

#[test]
fn a_file_another_writer_kept_after_the_startup_scan_is_still_committed() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..0);
    let ledger = FakeLedger::new(Fault::None);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, Limits::default());
    let report = scheduler.run(|report| {
        if report.rounds == 1 {
            // After the scan, another collector sharing the folder keeps the file the feed now
            // lists; so does a download whose keep failed after its link.
            let (listing, bytes) = file(7);
            landing
                .keep(&feed.feed.id, listing.date, &listing.name, &bytes)
                .unwrap();
            feed.files.lock().unwrap().push((listing, bytes));
        }
        report.rounds < 3
    });
    assert_eq!(
        feed.fetches(),
        0,
        "kept already: read from the landing area, not downloaded"
    );
    assert_eq!(report.committed, 1);
    assert_each_committed_once(&ledger, 7..8);
}

#[test]
fn a_panicking_parse_worker_ends_the_run_instead_of_blocking_it() {
    let root = tempfile::tempdir().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    // Detached, so a hang shows as a failed test rather than a stuck one.
    std::thread::spawn(move || {
        let landing = Landing::new(root.path());
        let feed = Feed::new(0..4);
        let ledger = FakeLedger::new(Fault::Panics);
        let sources = [Source {
            feed: feed.feed.id.clone(),
            adapter: &feed,
        }];
        let clock = clock();
        let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, limits(1, 1, 1, 1 << 20));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scheduler.run(|_| true)));
        done.send(outcome.is_err()).unwrap();
    });
    let panicked = finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the run did not end after its worker panicked");
    assert!(panicked, "the worker's panic reaches the caller");
}

#[cfg(unix)]
#[test]
fn a_kept_file_recovery_could_not_read_is_tried_again_once_it_can() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let (listing, bytes) = file(3);
    let kept = landing
        .keep(
            &FeedId::parse("lse-pre").unwrap(),
            listing.date,
            &listing.name,
            &bytes,
        )
        .unwrap();
    // Unreadable at start (a storage hiccup); the feed's catalogue has forgotten the file.
    fs::set_permissions(&kept.path, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = fs::read(&kept.path).is_err(); // false when the tests run as root
    let feed = Feed::new(0..0);
    let ledger = FakeLedger::new(Fault::None);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, Limits::default());
    let mut failed = false;
    let report = scheduler.run(|report| {
        failed |= !report.failures.is_empty();
        fs::set_permissions(&kept.path, fs::Permissions::from_mode(0o644)).unwrap();
        report.rounds < 3
    });
    assert_eq!(failed, unreadable);
    assert_eq!(report.committed, 1);
    assert_each_committed_once(&ledger, 3..4);
}

#[test]
fn a_scheduler_whose_worker_panicked_runs_again() {
    let root = tempfile::tempdir().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let landing = Landing::new(root.path());
        let feed = Feed::new(0..4);
        let ledger = FakeLedger::new(Fault::Panics);
        let sources = [Source {
            feed: feed.feed.id.clone(),
            adapter: &feed,
        }];
        let clock = clock();
        let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, limits(1, 1, 1, 1 << 20));
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scheduler.run(|_| true)));
        assert!(first.is_err());
        ledger.set_fault(Fault::None);
        let report = scheduler.run(|_| false);
        assert_each_committed_once(&ledger, 0..4);
        done.send(report.committed).unwrap();
    });
    let committed = finished
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the second run did not end");
    assert_eq!(committed, 4);
}

#[test]
fn while_the_ledger_is_down_downloads_stop_once_the_waiting_files_reach_the_limit() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..10);
    let size = file(0).1.len() as u64;
    let ledger = FakeLedger::new(Fault::Down);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    let limits = Limits {
        waiting_bytes: NonZeroU64::new(3 * size).unwrap(),
        ..limits(1, 1, 64, 1 << 20)
    };
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, limits);
    let mut held_back = 0;
    let report = scheduler.run(|report| {
        held_back += report
            .failures
            .iter()
            .filter(|f| f.stage == Stage::Download && f.message.contains("left in the catalogue"))
            .count();
        report.rounds < 6
    });
    // Three files wait, kept; the other seven stay in the catalogue.
    assert_eq!((report.landed, report.committed), (3, 0), "{report:?}");
    assert_eq!(feed.fetches(), 3);
    assert!(held_back > 0, "the rounds that held downloads back said so");
    let kept = landing.scan(&feed.feed.id).unwrap().found;
    assert_eq!(kept.len(), 3);

    // The database is back: the waiting files commit, then the rest is downloaded.
    ledger.set_fault(Fault::None);
    let report =
        scheduler.run(|report| report.committed + report.already_committed < 10 && report.rounds < 20);
    assert_eq!((report.recovered, report.landed), (3, 7), "{report:?}");
    assert_each_committed_once(&ledger, 0..10);
}

#[test]
fn a_kept_file_whose_bytes_do_not_match_its_digest_is_refused_once_and_left_in_place() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    let ledger = FakeLedger::new(Fault::None);
    run(&feed, &landing, &ledger, 1);
    // Beside the committed file, a second version whose name gives a digest its bytes do not
    // have: damaged on disk after it was kept.
    let (listing, _) = file(0);
    let day = root.path().join("lse-pre/2026-01-05");
    let claimed = market_core::Sha256::from_bytes([7; 32]);
    let damaged = day.join(format!("{}.{claimed}", listing.name));
    fs::write(&damaged, b"not what was kept").unwrap();

    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, Limits::default());
    let mut corrupt = Vec::new();
    let report = scheduler.run(|report| {
        corrupt.extend(
            report
                .failures
                .iter()
                .filter(|f| f.stage == Stage::Corrupt)
                .map(|f| f.message.clone()),
        );
        report.rounds < 3
    });
    assert_eq!(corrupt.len(), 1, "refused once, not offered again: {corrupt:?}");
    assert!(corrupt[0].contains("left in place for review"), "{corrupt:?}");
    assert_eq!(
        (report.recovered, report.already_committed, report.committed),
        (1, 1, 0)
    );
    assert_eq!(fs::read(&damaged).unwrap(), b"not what was kept");
    assert_each_committed_once(&ledger, 0..1);
}

#[test]
fn a_kept_file_damaged_before_its_commit_is_refused_not_committed() {
    // The database is away: the file is kept, not committed.
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    let ledger = FakeLedger::new(Fault::Down);
    run(&feed, &landing, &ledger, 1);
    assert!(ledger.committed().is_empty());
    // Its bytes change on disk (a price, say); then the engine restarts with the database back.
    let path = root
        .path()
        .join("lse-pre/2026-01-05")
        .join(file(0).0.name.as_str());
    let damaged = fs::read_to_string(&path).unwrap().replace(";10;", ";19;");
    fs::write(&path, &damaged).unwrap();
    ledger.set_fault(Fault::None);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, Limits::default());
    let mut corrupt = 0;
    let report = scheduler.run(|report| {
        corrupt += report
            .failures
            .iter()
            .filter(|f| f.stage == Stage::Corrupt)
            .count();
        report.rounds < 3
    });
    assert_eq!(corrupt, 1, "{report:?}");
    assert!(ledger.committed().is_empty(), "the damaged bytes were committed");
    assert_eq!(fs::read_to_string(&path).unwrap(), damaged, "left as found");
}

#[test]
fn a_file_moving_between_the_queue_and_the_retry_list_always_counts_against_the_limit() {
    // One file may wait: once it is kept, no round may download another, however the failing
    // commits of many workers interleave with the rounds' checks.
    for _ in 0..20 {
        let root = tempfile::tempdir().unwrap();
        let landing = Landing::new(root.path());
        let feed = Feed::new(0..3);
        let size = file(0).1.len() as u64;
        let ledger = FakeLedger::new(Fault::Down);
        let sources = [Source {
            feed: feed.feed.id.clone(),
            adapter: &feed,
        }];
        let clock = clock();
        let limits = Limits {
            waiting_bytes: NonZeroU64::new(size).unwrap(),
            ..limits(1, 8, 64, 1 << 20)
        };
        let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, limits);
        let report = scheduler.run(|report| report.rounds < 300);
        assert_eq!(report.landed, 1, "{report:?}");
    }
}

#[test]
fn while_no_digest_record_can_be_written_nothing_lands_and_nothing_escapes_the_limit() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(".sha256"), b"").unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..5);
    let ledger = FakeLedger::new(Fault::Down);
    let report = run(&feed, &landing, &ledger, 3);
    assert_eq!(report.landed, 0, "{report:?}");
    assert!(
        landing.scan(&feed.feed.id).unwrap().found.is_empty(),
        "no file kept without its digest record"
    );
}

#[cfg(unix)]
#[test]
fn a_record_unreadable_for_a_while_is_retried_in_the_same_run() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    let ledger = FakeLedger::new(Fault::Down);
    run(&feed, &landing, &ledger, 1);
    let record = root
        .path()
        .join(".sha256/lse-pre/2026-01-05")
        .join(file(0).0.name.as_str());
    fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&record).is_ok() {
        return; // every file is readable to this user; nothing to show
    }
    ledger.set_fault(Fault::None);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let clock = clock();
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, Limits::default());
    let mut stages = Vec::new();
    let report = scheduler.run(|report| {
        stages.extend(report.failures.iter().map(|f| f.stage));
        // Storage recovers after the first round.
        fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();
        report.committed < 1 && report.rounds < 5
    });
    assert!(!stages.contains(&Stage::Corrupt), "{stages:?}");
    assert!(stages.contains(&Stage::Land), "{stages:?}");
    assert_eq!(report.committed, 1, "{report:?}");
    assert_each_committed_once(&ledger, 0..1);
}

/// A feed whose files another writer puts in the landing area as each is fetched, so the
/// scheduler's own keep finds them there.
struct Raced<'a> {
    feed: &'a Feed,
    root: std::path::PathBuf,
}

impl FeedAdapter for Raced<'_> {
    type Error = Gone;

    fn discover(&self) -> Result<Discovery, Gone> {
        (&self.feed).discover()
    }

    fn fetch(&self, listing: &Listing) -> Result<Vec<u8>, Gone> {
        let bytes = (&self.feed).fetch(listing)?;
        let day = self.root.join("lse-pre").join(listing.date.to_string());
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join(listing.name.as_str()), &bytes).unwrap();
        Ok(bytes)
    }

    fn parse(&self, name: &FileName, version: FileVersionId, bytes: &[u8]) -> Result<ParsedFile, FileError> {
        (&self.feed).parse(name, version, bytes)
    }
}

#[test]
fn a_file_on_disk_whose_keep_failed_counts_against_the_limit() {
    // The keep fails (no record can be written) though the bytes are on disk: they wait like
    // any kept file, so the round downloads no more than the limit allows.
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(".sha256"), b"").unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..3);
    let size = file(0).1.len() as u64;
    let ledger = FakeLedger::new(Fault::Down);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: Raced {
            feed: &feed,
            root: root.path().to_path_buf(),
        },
    }];
    let clock = clock();
    let limits = Limits {
        waiting_bytes: NonZeroU64::new(size).unwrap(),
        ..limits(1, 1, 64, 1 << 20)
    };
    let scheduler = Scheduler::new(&sources, &landing, &ledger, &clock, limits);
    let report = scheduler.run(|report| report.rounds < 3);
    assert_eq!(feed.fetches(), 1, "{report:?}");
}

/// Makes the feed's listing records unreadable until dropped.
struct Unreadable(std::path::PathBuf);

impl Unreadable {
    fn records(root: &std::path::Path, feed: &Feed) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let folder = root.join(".listed").join(feed.feed.id.as_str());
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        Self(folder)
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A listing record that cannot be read for a round (storage that hiccups at a restart) holds
/// the file back until it can: committed with a later time, the first listing would be lost.
#[test]
fn a_listing_record_unreadable_for_a_while_holds_its_download_back() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    let ledger = FakeLedger::new(Fault::None);
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    *feed.failing.lock().unwrap() = 1;
    let first = Stepped(Mutex::new(NOW));
    Scheduler::new(&sources, &landing, &ledger, &first, Limits::default()).run(|_| false);
    let mut unreadable = Some(Unreadable::records(root.path(), &feed));
    let later = Stepped(Mutex::new(NOW + 3_600_000_000_000));
    let report = Scheduler::new(&sources, &landing, &ledger, &later, Limits::default()).run(|report| {
        unreadable = None;
        report.rounds < 2
    });
    assert_eq!(report.committed, 1, "{report:?}");
    assert_eq!(ledger.listed(), vec![Some(UtcNanos::from_nanos(NOW))]);
}

#[test]
fn a_listing_record_unreadable_at_recovery_holds_the_kept_file_back() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let feed = Feed::new(0..1);
    let ledger = FakeLedger::new(Fault::Down);
    run(&feed, &landing, &ledger, 1);
    assert!(ledger.committed().is_empty());
    // Restarted with the database back, the record unreadable for the first round.
    ledger.set_fault(Fault::None);
    let mut unreadable = Some(Unreadable::records(root.path(), &feed));
    let sources = [Source {
        feed: feed.feed.id.clone(),
        adapter: &feed,
    }];
    let later = Stepped(Mutex::new(NOW + 3_600_000_000_000));
    let report = Scheduler::new(&sources, &landing, &ledger, &later, Limits::default()).run(|report| {
        unreadable = None;
        report.rounds < 2
    });
    assert_eq!(report.committed, 1, "{report:?}");
    assert_eq!(ledger.listed(), vec![Some(UtcNanos::from_nanos(NOW))]);
}
