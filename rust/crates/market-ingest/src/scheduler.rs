//! The scheduler: discover, download and land each new file, then parse it and hand it to the
//! ledger, with bounded concurrency and back-pressure, and recovery from the landing area.
//!
//! ```text
//! discover ─▶ download ×N ─▶ keep bytes ─▶ queue (files, bytes) ─▶ parse ×M ─▶ ledger
//!                                │                                    ▲
//!                                └──────── recovery at start ─────────┘
//! ```
//!
//! **Durability.** A file is in the queue only after its bytes are kept ([`Landing::keep`]), so
//! the queue holds nothing that the landing area does not. A crash loses the queue and nothing
//! else: at start, [`Scheduler::run`] queues every file of its feeds in the landing area again
//! before it downloads anything new, and the [`Ledger`] says which of them are committed.
//!
//! **No duplicates.** A version is identified by its [`FileVersionKey`] (feed, name, SHA-256),
//! chosen before the first attempt and reused for every attempt. The ledger opens each key once,
//! commits each version at most once, and answers [`Opened::Committed`] for a committed one, so
//! a file queued twice (by recovery, a retry, or a commit whose reply was lost) is committed once.
//!
//! **Bounds.** `downloads` files are fetched at once, each fully in memory; the queue holds at
//! most `queue_files` files and `queue_bytes` bytes, counting the files being parsed. When it is
//! full, downloads wait, and the next round does not start until every download of this one has
//! queued its file: a slow ledger slows downloading instead of filling memory. Downloads and
//! parse workers are threads owned by [`Scheduler::run`] and joined before it returns.
//!
//! **Waiting for the ledger.** While the ledger is unreachable, kept files wait in the landing
//! area and are offered again each round. Once the files this run holds uncommitted (queued, or
//! waiting after a failed commit) reach `waiting_bytes`, no new file is downloaded: the feed's
//! catalogue keeps it, and a later round takes it once commits have made room. The landing area
//! so grows by at most `waiting_bytes` plus one file per download while the database is away.
//!
//! **Failures.** A failed discovery or download is retried at the next round, since the file is
//! not kept yet. A ledger failure leaves the file kept and queues it again, from the landing
//! area, at the start of the next round. A kept file whose bytes no longer match its digest is
//! refused: reported ([`Stage::Corrupt`]), left where it is for review, and not offered again in
//! this run. Every failure is in the [`Report`].
//!
//! Time comes from a [`Clock`]; this module reads no clock and starts no runtime.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::UNIX_EPOCH;

use market_core::{FeedId, FileName, FileVersionId, FileVersionKey, ReceivedAt, UtcNanos};

use crate::adapter::{FeedAdapter, Listing};
use crate::landing::{FileDate, Found, Landing, LandingError};
use crate::parse::{FileError, ParsedFile};
use crate::queue::{Bounds, ByteQueue, QueueUsage};

/// The time of successful discovery and receipt of a file's bytes.
pub trait Clock: Sync {
    /// Now.
    fn now(&self) -> UtcNanos;
}

/// What the ledger knows of a file version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// Not committed yet: parse it as this version.
    Pending(FileVersionId),
    /// Already committed; nothing to do.
    Committed,
}

/// What became of a version's bytes: its events and rejections, or the reason the whole file
/// is refused (it is then quarantined).
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    /// The file was read.
    Parsed(&'a ParsedFile),
    /// The file as a whole was refused.
    Refused(&'a FileError),
}

/// What a commit did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Commit {
    /// It committed the version.
    Applied,
    /// The version was already committed; nothing changed.
    AlreadyCommitted,
}

/// A version on its way to the ledger: what the ledger records besides the outcome of parsing.
#[derive(Debug, Clone, Copy)]
pub struct Version<'a> {
    /// The id [`Ledger::open`] gave it.
    pub id: FileVersionId,
    /// What identifies it.
    pub key: &'a FileVersionKey,
    /// The landing area's day folder its bytes are kept in.
    pub date: FileDate,
    /// When this system first held its bytes.
    pub received: ReceivedAt,
    /// When the first catalogue response that listed the file was read, if one was seen before
    /// the file was taken on, by this run or by an earlier one that recorded it in the landing
    /// area: an upper bound on the moment it was listed. `None` for a file whose listing was
    /// never recorded (one kept before listing records, or an alternate version).
    pub listed: Option<UtcNanos>,
    /// The bytes as kept, which the outcome was parsed from.
    pub bytes: &'a [u8],
}

/// Where parsed files go: the batch ledger and the store behind it.
///
/// The contract every implementation keeps:
/// - `open` is idempotent per key: the first call registers the version with its received
///   time, every call returns the same id, and [`Opened::Committed`] once a commit of that id
///   was applied.
/// - `commit` applies a version at most once, all or nothing; a repeat returns
///   [`Commit::AlreadyCommitted`] and changes nothing.
/// - An error may leave the outcome unknown (a commit applied whose reply was lost). The
///   scheduler never assumes either way: it asks `open` again with the same key.
pub trait Ledger: Sync {
    /// Why the ledger could not be read or written.
    type Error: std::error::Error;

    /// Registers `key` if new, and says whether it is committed.
    ///
    /// # Errors
    /// The ledger could not be reached or refused the request.
    fn open(&self, key: &FileVersionKey, received: ReceivedAt) -> Result<Opened, Self::Error>;

    /// Commits the outcome of parsing `version`, once.
    ///
    /// # Errors
    /// The ledger could not be reached or refused the request; the commit may have been applied.
    fn commit(&self, version: &Version<'_>, outcome: Outcome<'_>) -> Result<Commit, Self::Error>;
}

/// The scheduler's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Files downloaded at the same time.
    pub downloads: NonZeroUsize,
    /// Files parsed and committed at the same time.
    pub parse_workers: NonZeroUsize,
    /// Files queued or being parsed, at most.
    pub queue_files: NonZeroUsize,
    /// Bytes queued or being parsed, at most (one larger file passes alone).
    pub queue_bytes: NonZeroU64,
    /// Bytes of kept files this run holds uncommitted (queued, or waiting for the ledger after a
    /// failed commit) at which it stops downloading new files.
    pub waiting_bytes: NonZeroU64,
}

impl Default for Limits {
    /// Four downloads, two parse workers, 64 files and 256 MiB in the queue, 4 GiB waiting.
    fn default() -> Self {
        Self {
            downloads: NonZeroUsize::MIN.saturating_add(3),
            parse_workers: NonZeroUsize::MIN.saturating_add(1),
            queue_files: NonZeroUsize::MIN.saturating_add(63),
            queue_bytes: NonZeroU64::MIN.saturating_add((256 << 20) - 1),
            waiting_bytes: NonZeroU64::MIN.saturating_add((4 << 30) - 1),
        }
    }
}

/// One feed to collect: its id (the landing area's folder) and its adapter.
#[derive(Debug, Clone)]
pub struct Source<A> {
    /// The feed's id.
    pub feed: FeedId,
    /// Its adapter.
    pub adapter: A,
}

/// The step that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Listing the feed's files.
    Discover,
    /// Fetching a file.
    Download,
    /// Keeping a file's bytes, or reading them back.
    Land,
    /// Reading the landing area at start.
    Recover,
    /// Opening or committing a version in the ledger.
    Ledger,
    /// A kept file's bytes do not match its digest (or it is not a regular file): refused, left
    /// in place for review, and not offered again in this run.
    Corrupt,
}

/// One failure, described.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The feed.
    pub feed: FeedId,
    /// The file, when the failure is about one.
    pub name: Option<FileName>,
    /// The step.
    pub stage: Stage,
    /// What went wrong.
    pub message: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ", self.feed)?;
        if let Some(name) = &self.name {
            write!(f, "{name} ")?;
        }
        write!(f, "({:?}): {}", self.stage, self.message)
    }
}

/// What a run did. Counts are totals since the run started; `failures` are those since the
/// previous report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Rounds completed.
    pub rounds: u64,
    /// Files queued again from the landing area at start.
    pub recovered: u64,
    /// Files downloaded and kept.
    pub landed: u64,
    /// Versions committed with their events.
    pub committed: u64,
    /// Versions committed as refused (quarantined).
    pub quarantined: u64,
    /// Versions skipped because the ledger had them committed already.
    pub already_committed: u64,
    /// Archives the feeds listed in the latest round, left out of what is taken in. Unlike the
    /// counts above, the latest round's figure, not a total.
    pub archives_listed: u64,
    /// The queue: what it holds, held at most, and how often a download waited for room.
    pub queue: QueueUsage,
    /// Failures since the previous report.
    pub failures: Vec<Failure>,
}

/// A feed's live contribution to a scrape, reset at the start of each run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeedUsage {
    /// Last successful catalogue read, even if it returned no files.
    pub discovered_at: Option<UtcNanos>,
    /// Bytes waiting or being parsed and committed.
    pub queue_bytes: u64,
}

/// A kept file on its way to the ledger.
struct Item {
    source: usize,
    key: FileVersionKey,
    date: FileDate,
    path: std::path::PathBuf,
    received: ReceivedAt,
    listed: Option<UtcNanos>,
    bytes: Vec<u8>,
    /// What it counts against `waiting_bytes` until it is done with.
    counted: u64,
}

/// When a kept file to queue again was first listed.
#[derive(Clone, Copy)]
enum Listed {
    /// Known to this run (`None`: never recorded, the availability is estimated).
    Known(Option<UtcNanos>),
    /// To read from the landing area's listing record before the file is queued: a record
    /// that cannot be read for now holds the file back, as one that cannot be read does.
    FromRecord,
}

/// A kept file to queue again from the landing area.
struct Again {
    source: usize,
    found: Found,
    received: Option<ReceivedAt>,
    listed: Listed,
    /// What it counts against `waiting_bytes` until it is done with.
    bytes: u64,
}

/// Runs discovery, downloads, parsing and commits for a set of feeds.
pub struct Scheduler<'a, A, L, C> {
    sources: &'a [Source<A>],
    landing: &'a Landing,
    ledger: &'a L,
    clock: &'a C,
    limits: Limits,
    queue: ByteQueue<Item>,
    discovered: Mutex<BTreeMap<FeedId, UtcNanos>>,
    /// When each listed file was first seen in a catalogue response, so a download retried at a
    /// later round keeps the first time: read from the landing area's listing record (which a
    /// restart keeps) at its first listing in this run, then held here. Forgotten with the
    /// catalogue's own entry, so it stays the size of the catalogue.
    first_listed: Mutex<HashMap<(usize, FileDate, FileName), UtcNanos>>,
    /// Held for the length of a run: one run at a time.
    running: Mutex<()>,
    /// Bytes of the kept files this run has taken on and not done with (committed, quarantined,
    /// found committed, or refused as corrupt), wherever each is meanwhile: queued, being
    /// handled, or waiting to be offered again. One counter, so a file moving from one place to
    /// another is never missed by a check.
    waiting: AtomicU64,
}

/// Locks a mutex whose holders never panic while holding it (each critical section here only
/// moves values), so a poisoned one holds consistent data.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Closes the queue when dropped, so the parse workers end even if the round loop unwinds.
struct CloseOnDrop<'q, T>(&'q ByteQueue<T>);

impl<T> Drop for CloseOnDrop<'_, T> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Closes the queue if its parse worker unwinds: the file it held never releases its room, so
/// without this a download would wait for that room for ever, and the round with it. The run
/// then stops after the current round and the panic reaches the caller of [`Scheduler::run`].
struct CloseOnPanic<'q, T>(&'q ByteQueue<T>);

impl<T> Drop for CloseOnPanic<'_, T> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.close();
        }
    }
}

/// The first versions this run has queued, per source: discovery reads a kept file that is not
/// among them from the landing area (another writer kept it, or this run's keep failed after
/// its link), instead of taking its name as proof that it was handled.
type Queued = Mutex<HashSet<(usize, FileDate, FileName)>>;

fn size(bytes: &[u8]) -> u64 {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
}

impl<'a, A, L, C> Scheduler<'a, A, L, C>
where
    A: FeedAdapter + Sync,
    L: Ledger,
    C: Clock,
{
    /// A scheduler over `sources`, keeping bytes in `landing` and committing through `ledger`.
    #[must_use]
    pub fn new(
        sources: &'a [Source<A>],
        landing: &'a Landing,
        ledger: &'a L,
        clock: &'a C,
        limits: Limits,
    ) -> Self {
        Self {
            sources,
            landing,
            ledger,
            clock,
            limits,
            queue: ByteQueue::new(Bounds {
                files: limits.queue_files.get(),
                bytes: limits.queue_bytes.get(),
            }),
            discovered: Mutex::default(),
            first_listed: Mutex::default(),
            running: Mutex::new(()),
            waiting: AtomicU64::new(0),
        }
    }

    /// The queue's usage now, for monitoring while [`Self::run`] runs on another thread.
    pub fn queue_usage(&self) -> QueueUsage {
        self.queue.usage()
    }

    /// Sample all configured feeds, including idle ones. No locks are held by the caller.
    #[must_use]
    pub fn feed_usage(&self) -> BTreeMap<FeedId, FeedUsage> {
        let bytes = self.queue.bytes_by_source();
        let discovered = lock(&self.discovered);
        let mut feeds = BTreeMap::<FeedId, FeedUsage>::new();
        for (index, source) in self.sources.iter().enumerate() {
            let usage = feeds.entry(source.feed.clone()).or_default();
            usage.discovered_at = discovered.get(&source.feed).copied();
            usage.queue_bytes = usage
                .queue_bytes
                .saturating_add(bytes.get(&index).copied().unwrap_or_default());
        }
        feeds
    }

    /// Recovers from the landing area, then runs rounds until `next_round` returns false. After
    /// each round it is given the report so far and may wait (the time between rounds is the
    /// caller's). Then the queue is drained: every kept file still queued is parsed and
    /// committed, or reported, before this returns.
    ///
    /// Runs on one scheduler wait for each other.
    pub fn run(&self, mut next_round: impl FnMut(&Report) -> bool) -> Report {
        let _running = lock(&self.running);
        let queue = &self.queue;
        lock(&self.discovered).clear();
        lock(&self.first_listed).clear();
        self.waiting.store(0, Ordering::SeqCst);
        queue.reopen();
        let report = Mutex::new(Report::default());
        let again: Mutex<Vec<Again>> = Mutex::new(Vec::new());
        let queued: Queued = Mutex::new(HashSet::new());
        thread::scope(|scope| {
            let close = CloseOnDrop(queue);
            for _ in 0..self.limits.parse_workers.get() {
                scope.spawn(|| {
                    let _close = CloseOnPanic(queue);
                    self.consume(queue, &report, &again);
                });
            }
            self.recover(queue, &report, &queued, &again);
            loop {
                self.round(queue, &report, &again, &queued);
                if queue.is_closed() {
                    // A parse worker panicked; the scope's join passes its panic on.
                    break;
                }
                let snapshot = {
                    // The queue first: a worker records a file's outcome before it releases the
                    // file, so a queue seen empty here has every outcome in the report below.
                    let usage = queue.usage();
                    let mut report = lock(&report);
                    report.rounds = report.rounds.saturating_add(1);
                    let mut snapshot = report.clone();
                    snapshot.queue = usage;
                    report.failures.clear();
                    snapshot
                };
                if !next_round(&snapshot) {
                    break;
                }
            }
            drop(close);
        });
        with_usage(report.into_inner().unwrap_or_else(PoisonError::into_inner), queue)
    }

    fn fail(
        report: &Mutex<Report>,
        feed: &FeedId,
        name: Option<&FileName>,
        stage: Stage,
        message: impl fmt::Display,
    ) {
        lock(report).failures.push(Failure {
            feed: feed.clone(),
            name: name.cloned(),
            stage,
            message: message.to_string(),
        });
    }

    /// Queues every kept file of every source again. Run before any download.
    fn recover(
        &self,
        queue: &ByteQueue<Item>,
        report: &Mutex<Report>,
        queued: &Queued,
        retry: &Mutex<Vec<Again>>,
    ) {
        for (index, source) in self.sources.iter().enumerate() {
            let scan = match self.landing.scan(&source.feed) {
                Ok(scan) => scan,
                Err(error) => {
                    Self::fail(report, &source.feed, None, Stage::Recover, error);
                    continue;
                }
            };
            for stray in scan.strays {
                let message = format!("{}: not a kept file of this layout, left alone", stray.display());
                Self::fail(report, &source.feed, None, Stage::Recover, message);
            }
            for found in scan.found {
                lock(queued).insert((index, found.date, found.name.clone()));
                // Seen listed by an earlier run, if it recorded that.
                let again = Again {
                    source: index,
                    bytes: kept_size(&found),
                    found,
                    received: None,
                    listed: Listed::FromRecord,
                };
                self.take_on(again.bytes);
                if self.requeue(again, queue, report, retry) {
                    let mut report = lock(report);
                    report.recovered = report.recovered.saturating_add(1);
                }
            }
        }
    }

    /// Reads a kept file back and queues it; true once queued. On failure it is reported and
    /// kept in `retry` for the next round: a file this run took on is never dropped because one
    /// read failed (storage that hiccups at start, say).
    fn requeue(
        &self,
        again: Again,
        queue: &ByteQueue<Item>,
        report: &Mutex<Report>,
        retry: &Mutex<Vec<Again>>,
    ) -> bool {
        let Some(source) = self.sources.get(again.source) else {
            return false;
        };
        match self.read_back(&again, &source.feed, report) {
            Ok(item) => {
                let length = size(&item.bytes);
                if queue.push(item.source, item, length).is_ok() {
                    return true;
                }
                // Closed: the run is ending; the file stays kept for the next start.
                Self::fail(
                    report,
                    &source.feed,
                    Some(&again.found.name),
                    Stage::Recover,
                    "the queue closed; the file stays kept",
                );
            }
            Err((stage, message)) => {
                Self::fail(report, &source.feed, Some(&again.found.name), stage, message);
                if stage == Stage::Corrupt {
                    // Offering it again cannot change its bytes; it waits for someone to look.
                    self.done_with(again.bytes);
                    return false;
                }
            }
        }
        lock(retry).push(again);
        false
    }

    /// The queue item for a kept file, read back from the landing area, with its listing
    /// record. A damaged record is reported and the file taken as never seen listed (its
    /// availability is estimated); one that cannot be read now is an error, tried again.
    fn read_back(
        &self,
        again: &Again,
        feed: &FeedId,
        report: &Mutex<Report>,
    ) -> Result<Item, (Stage, String)> {
        let found = &again.found;
        let listed = match again.listed {
            Listed::Known(listed) => listed,
            Listed::FromRecord => match self.landing.listed(feed, found) {
                Ok(listed) => listed,
                Err(error @ LandingError::Damaged(_)) => {
                    Self::fail(report, feed, Some(&found.name), Stage::Recover, error);
                    None
                }
                Err(error) => return Err((Stage::Recover, error.to_string())),
            },
        };
        let (bytes, sha256) = Landing::read(found).map_err(|error| match error {
            LandingError::Mismatch(_) => (
                Stage::Corrupt,
                format!("{error}; refused, and left in place for review"),
            ),
            LandingError::Unsafe(_) | LandingError::Damaged(_) | LandingError::Io { .. } => {
                (Stage::Land, error.to_string())
            }
        })?;
        // A recovered file was received when it was kept: its modification time. If the ledger
        // registered it before the crash, it keeps the time it was given then.
        let received = match again.received {
            Some(received) => received,
            None => ReceivedAt::new(modified(found).map_err(|error| (Stage::Recover, error.to_string()))?),
        };
        Ok(Item {
            source: again.source,
            key: FileVersionKey {
                feed: feed.clone(),
                name: found.name.clone(),
                sha256,
            },
            date: found.date,
            path: found.path.clone(),
            received,
            listed,
            bytes,
            counted: again.bytes,
        })
    }

    /// One round: queue the files whose ledger call failed, discover, queue what is kept but was
    /// not queued by this run, download what is not kept.
    fn round(
        &self,
        queue: &ByteQueue<Item>,
        report: &Mutex<Report>,
        again: &Mutex<Vec<Again>>,
        queued: &Queued,
    ) {
        let retry = std::mem::take(&mut *lock(again));
        for item in retry {
            self.requeue(item, queue, report, again);
        }
        let mut work: Vec<(usize, Listing, UtcNanos)> = Vec::new();
        let mut archives: u64 = 0;
        for (index, source) in self.sources.iter().enumerate() {
            let listings = match source.adapter.discover() {
                Ok(discovery) => {
                    archives = archives.saturating_add(discovery.archives);
                    discovery.listings
                }
                Err(error) => {
                    Self::fail(report, &source.feed, None, Stage::Discover, error);
                    continue;
                }
            };
            let discovered_at = self.clock.now();
            lock(&self.discovered).insert(source.feed.clone(), discovered_at);
            // Forget what the feed no longer lists, so the set stays the size of its catalogue.
            let listed: HashSet<(FileDate, &FileName)> = listings.iter().map(|l| (l.date, &l.name)).collect();
            lock(queued).retain(|(source, date, name)| *source != index || listed.contains(&(*date, name)));
            lock(&self.first_listed)
                .retain(|(source, date, name), _| *source != index || listed.contains(&(*date, name)));
            for listing in listings {
                let key = (index, listing.date, listing.name.clone());
                if lock(queued).contains(&key) {
                    continue;
                }
                match self
                    .landing
                    .first_version(&source.feed, listing.date, &listing.name)
                {
                    Ok(Some(found)) => {
                        // Kept already (by another collector sharing the landing area, say), and
                        // listed in this response.
                        let Some(first) = self.first_listed(&source.feed, &key, discovered_at, report) else {
                            continue;
                        };
                        let again_item = Again {
                            source: index,
                            bytes: kept_size(&found),
                            found,
                            received: None,
                            listed: Listed::Known(Some(first)),
                        };
                        // Taken on by this run from here: queued now, or retried each round.
                        lock(queued).insert(key);
                        self.take_on(again_item.bytes);
                        self.requeue(again_item, queue, report, again);
                    }
                    Ok(None) => {
                        // Not taken on while its record cannot be read: the next round asks again.
                        if let Some(first) = self.first_listed(&source.feed, &key, discovered_at, report) {
                            work.push((index, listing, first));
                        }
                    }
                    Err(error) => Self::fail(report, &source.feed, Some(&listing.name), Stage::Land, error),
                }
            }
        }
        lock(report).archives_listed = archives;
        // Newest first: a feed's catalogue keeps a file for a limited time, and the oldest have
        // usually been taken in by earlier rounds.
        work.sort_by(|(_, a, _), (_, b, _)| (b.date, &b.name).cmp(&(a.date, &a.name)));
        let downloaders = self.limits.downloads.get().min(work.len());
        let work = Mutex::new(work.into_iter());
        thread::scope(|scope| {
            for _ in 0..downloaders {
                scope.spawn(|| {
                    loop {
                        if self.waiting() >= self.limits.waiting_bytes.get() {
                            self.hold_back(&work, report);
                            break;
                        }
                        let next = lock(&work).next();
                        let Some((index, listing, listed)) = next else {
                            break;
                        };
                        if self.download(index, &listing, listed, queue, report, again) {
                            lock(queued).insert((index, listing.date, listing.name.clone()));
                        }
                    }
                });
            }
        });
    }

    /// Bytes of the kept files this run holds and has not done with.
    fn waiting(&self) -> u64 {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Counts a kept file this run takes on against `waiting_bytes`.
    fn take_on(&self, bytes: u64) {
        let _ = self
            .waiting
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                Some(held.saturating_add(bytes))
            });
    }

    /// Stops counting a file this run is done with.
    fn done_with(&self, bytes: u64) {
        let _ = self
            .waiting
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                Some(held.saturating_sub(bytes))
            });
    }

    /// Leaves the round's remaining downloads to the feed's catalogue, reporting each feed once.
    fn hold_back(
        &self,
        work: &Mutex<std::vec::IntoIter<(usize, Listing, UtcNanos)>>,
        report: &Mutex<Report>,
    ) {
        let held: Vec<(usize, Listing, UtcNanos)> = lock(work).by_ref().collect();
        let mut feeds: BTreeMap<usize, usize> = BTreeMap::new();
        for (index, _, _) in &held {
            let count = feeds.entry(*index).or_default();
            *count = count.saturating_add(1);
        }
        for (index, count) in feeds {
            if let Some(source) = self.sources.get(index) {
                let message = format!(
                    "{count} new files left in the catalogue: the kept files waiting to be committed \
                     reached {} bytes",
                    self.limits.waiting_bytes
                );
                Self::fail(report, &source.feed, None, Stage::Download, message);
            }
        }
    }

    /// The time `key` was first seen listed: held by this run, else recorded in the landing
    /// area by this or an earlier run, else `now`, recorded there. `None` while the record
    /// cannot be read: the file waits for a round that can, as its first listing would
    /// otherwise be lost. A damaged record is reported, left in place, and this run takes `now`
    /// (a later listing is still an upper bound on when it was listed).
    fn first_listed(
        &self,
        feed: &FeedId,
        key: &(usize, FileDate, FileName),
        now: UtcNanos,
        report: &Mutex<Report>,
    ) -> Option<UtcNanos> {
        if let Some(listed) = lock(&self.first_listed).get(key) {
            return Some(*listed);
        }
        let (_, date, name) = key;
        let listed = match self.landing.first_listed(feed, *date, name, now) {
            Ok(listed) => listed,
            Err(error @ LandingError::Damaged(_)) => {
                Self::fail(report, feed, Some(name), Stage::Discover, error);
                now
            }
            Err(error) => {
                Self::fail(report, feed, Some(name), Stage::Discover, error);
                return None;
            }
        };
        Some(*lock(&self.first_listed).entry(key.clone()).or_insert(listed))
    }

    /// Downloads, keeps and queues one file; true once it is queued.
    fn download(
        &self,
        index: usize,
        listing: &Listing,
        listed: UtcNanos,
        queue: &ByteQueue<Item>,
        report: &Mutex<Report>,
        again: &Mutex<Vec<Again>>,
    ) -> bool {
        let Some(source) = self.sources.get(index) else {
            return false;
        };
        let fail = |stage, message: &dyn fmt::Display| {
            Self::fail(report, &source.feed, Some(&listing.name), stage, message);
            false
        };
        let bytes = match source.adapter.fetch(listing) {
            Ok(bytes) => bytes,
            Err(error) => return fail(Stage::Download, &error),
        };
        let kept = match self
            .landing
            .keep(&source.feed, listing.date, &listing.name, &bytes)
        {
            Ok(kept) => kept,
            Err(error) => {
                fail(Stage::Land, &error);
                // The bytes may be on disk all the same: another writer kept them, or this keep
                // failed after its link. Such a file is taken on from the landing area, like
                // any kept file: it counts against `waiting_bytes` and is offered again.
                return match self
                    .landing
                    .first_version(&source.feed, listing.date, &listing.name)
                {
                    Ok(Some(found)) => {
                        let bytes = kept_size(&found);
                        self.take_on(bytes);
                        lock(again).push(Again {
                            source: index,
                            found,
                            received: None,
                            listed: Listed::Known(Some(listed)),
                            bytes,
                        });
                        true
                    }
                    Ok(None) | Err(_) => false,
                };
            }
        };
        let received = ReceivedAt::new(self.clock.now());
        {
            let mut report = lock(report);
            report.landed = report.landed.saturating_add(1);
        }
        let item = Item {
            source: index,
            key: FileVersionKey {
                feed: source.feed.clone(),
                name: listing.name.clone(),
                sha256: kept.sha256,
            },
            date: listing.date,
            path: kept.path,
            received,
            listed: Some(listed),
            counted: size(&bytes),
            bytes,
        };
        let length = size(&item.bytes);
        self.take_on(length);
        match queue.push(item.source, item, length) {
            Ok(()) => true,
            Err(_) => {
                self.done_with(length);
                fail(
                    Stage::Land,
                    &"the queue closed; the file stays kept and is recovered at the next start",
                )
            }
        }
    }

    /// A parse worker: takes queued files until the queue is closed and empty.
    fn consume(&self, queue: &ByteQueue<Item>, report: &Mutex<Report>, again: &Mutex<Vec<Again>>) {
        while let Some((item, length)) = queue.pop() {
            match self.handle(&item) {
                Ok(done) => {
                    self.done_with(item.counted);
                    let mut report = lock(report);
                    let count = match done {
                        Done::Committed => &mut report.committed,
                        Done::Quarantined => &mut report.quarantined,
                        Done::AlreadyCommitted => &mut report.already_committed,
                    };
                    *count = count.saturating_add(1);
                }
                Err(error) => {
                    Self::fail(report, &item.key.feed, Some(&item.key.name), Stage::Ledger, error);
                    lock(again).push(Again {
                        source: item.source,
                        found: Found {
                            date: item.date,
                            name: item.key.name.clone(),
                            path: item.path.clone(),
                            expected: Some(item.key.sha256),
                        },
                        received: Some(item.received),
                        listed: Listed::Known(item.listed),
                        bytes: item.counted,
                    });
                }
            }
            queue.release(item.source, length);
        }
    }

    fn handle(&self, item: &Item) -> Result<Done, L::Error> {
        let id = match self.ledger.open(&item.key, item.received)? {
            Opened::Committed => return Ok(Done::AlreadyCommitted),
            Opened::Pending(id) => id,
        };
        let Some(source) = self.sources.get(item.source) else {
            return Ok(Done::AlreadyCommitted);
        };
        let parsed = source.adapter.parse(&item.key.name, id, &item.bytes);
        let (outcome, done) = match &parsed {
            Ok(file) => (Outcome::Parsed(file), Done::Committed),
            Err(error) => (Outcome::Refused(error), Done::Quarantined),
        };
        let version = Version {
            id,
            key: &item.key,
            date: item.date,
            received: item.received,
            listed: item.listed,
            bytes: &item.bytes,
        };
        Ok(match self.ledger.commit(&version, outcome)? {
            Commit::Applied => done,
            Commit::AlreadyCommitted => Done::AlreadyCommitted,
        })
    }
}

enum Done {
    Committed,
    Quarantined,
    AlreadyCommitted,
}

fn with_usage(mut report: Report, queue: &ByteQueue<Item>) -> Report {
    report.queue = queue.usage();
    report
}

/// The size of a kept file, for the waiting bytes; 0 if it cannot be read (the read-back that
/// follows reports why).
fn kept_size(found: &Found) -> u64 {
    fs::symlink_metadata(&found.path).map_or(0, |meta| meta.len())
}

/// When a kept file was written, from the file system (not a clock read).
fn modified(found: &Found) -> Result<UtcNanos, LandingError> {
    let io = |error| LandingError::Io {
        path: found.path.clone(),
        error,
    };
    let at = fs::metadata(&found.path)
        .and_then(|meta| meta.modified())
        .map_err(io)?;
    let nanos = at
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .ok_or_else(|| {
            LandingError::Unsafe(format!(
                "{}: modification time out of range",
                found.path.display()
            ))
        })?;
    Ok(UtcNanos::from_nanos(nanos))
}
