//! The landing area: the original bytes of every file taken in, kept on disk before anything is
//! parsed. The layout and the atomicity are those of `python/src/markets_core/originals.py`, so
//! both collectors can share one directory.
//!
//! A file lands at `<root>/<feed>/<date>/<name>`. Its bytes are written to a temporary file in
//! the same directory (`.<name>.<unique>.part`) and flushed to disk, then hard-linked to the
//! final name, which fails if that name exists: a version, once there, is never replaced, even
//! by a writer racing this one. The directory is then flushed, so the name survives a power
//! loss. A resent identical file is a no-op; one whose bytes differ is kept beside the first as
//! `<name>.<sha256>`.
//!
//! The three parts of the path come from the feed's catalogue, so each is checked: the feed id
//! and the file name are one plain path component each, the date is `YYYY-MM-DD`, and the
//! folder must lie under the root. A symbolic link where a kept file should be is refused.
//!
//! **Digest records.** An alternate version carries its digest in its name; a first version
//! does not, and until the ledger has committed it nothing else holds that digest. So each first
//! version kept here gets a record of its digest at `<root>/.sha256/<feed>/<date>/<name>`
//! (hexadecimal, one line), written durably before the file's link, so no first version is ever
//! visible without it, in a tree of its own so the day folders hold only files. [`Landing::read`] refuses a
//! first version whose bytes do not match its record, or whose record is damaged. A first
//! version without a record (kept by a version of either collector from before records) is read
//! as it is. A record that cannot be read for now is an I/O error, tried again; only one that
//! holds no digest is damage.
//!
//! **Listing records.** The first time a collector sees a file listed in its feed's catalogue,
//! it records that time at `<root>/.listed/<feed>/<date>/<name>` (nanoseconds since the Unix
//! epoch, decimal, ended by a newline; [`Landing::first_listed`]). The first record written
//! stays, so a file downloaded only after a restart, or kept and committed only after one, keeps
//! the time it was first seen listed rather than a later run's. A record is written whole and
//! then linked, so one that is not a whole time with its newline was damaged since: it is
//! [`LandingError::Damaged`], left in place and never trusted.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use market_core::{FeedId, FileName, Sha256, UtcNanos};
use sha2::Digest;

/// Why a file could not be kept, found or read back.
#[derive(Debug)]
pub enum LandingError {
    /// A feed id, date or file name would not make a plain path under the root.
    Unsafe(String),
    /// A kept file's bytes do not match the digest its name or its record gives, or it is a
    /// symbolic link.
    Mismatch(PathBuf),
    /// A listing record (`.listed/...`) holds no whole time: written only by a durable link
    /// of a complete record, so it was damaged since. Left in place, and not trusted.
    Damaged(PathBuf),
    /// The file system refused an operation.
    Io {
        /// The path operated on.
        path: PathBuf,
        /// What the file system said.
        error: io::Error,
    },
}

impl fmt::Display for LandingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsafe(detail) => write!(f, "unsafe path: {detail}"),
            Self::Mismatch(path) => write!(f, "{}: existing file does not match its digest", path.display()),
            Self::Damaged(path) => write!(f, "{}: damaged listing record, left in place", path.display()),
            Self::Io { path, error } => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for LandingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::Unsafe(_) | Self::Mismatch(_) | Self::Damaged(_) => None,
        }
    }
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> LandingError + '_ {
    move |error| LandingError::Io {
        path: path.to_path_buf(),
        error,
    }
}

/// The day a feed files a file under (the catalogue's date), `YYYY-MM-DD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileDate(jiff::civil::Date);

impl FileDate {
    /// Reads `YYYY-MM-DD`, a real calendar date written with exactly those digits.
    ///
    /// # Errors
    /// [`LandingError::Unsafe`] for any other text.
    pub fn parse(text: &str) -> Result<Self, LandingError> {
        let shape = "dddd-dd-dd";
        let shaped = text.len() == shape.len()
            && text.bytes().zip(shape.bytes()).all(|(b, s)| match s {
                b'd' => b.is_ascii_digit(),
                other => b == other,
            });
        let date = shaped
            .then(|| text.parse::<jiff::civil::Date>().ok())
            .flatten()
            .filter(|date| date.to_string() == text);
        date.map(Self)
            .ok_or_else(|| LandingError::Unsafe(format!("date {text:?} is not YYYY-MM-DD")))
    }
}

impl FileDate {
    /// The UTC day of `at`.
    #[must_use]
    pub fn utc(at: UtcNanos) -> Self {
        let at = jiff::Timestamp::from_nanosecond(i128::from(at.nanos())).unwrap_or(jiff::Timestamp::MAX);
        Self(jiff::tz::Offset::UTC.to_datetime(at).date())
    }
}

impl fmt::Display for FileDate {
    /// `YYYY-MM-DD`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Where a version was kept, and its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// The kept file: `<name>`, or `<name>.<sha256>` for a version that differs from the first.
    pub path: PathBuf,
    /// The SHA-256 of its bytes.
    pub sha256: Sha256,
}

/// A file found in the landing area by [`Landing::scan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The day folder it is in.
    pub date: FileDate,
    /// The file's logical name (without the digest of an alternate version).
    pub name: FileName,
    /// Where it is.
    pub path: PathBuf,
    /// For an alternate version, the digest its name gives; [`Landing::read`] checks it.
    pub expected: Option<Sha256>,
}

/// What [`Landing::scan`] found under one feed.
#[derive(Debug, Default)]
pub struct Scan {
    /// The kept files, by date then name.
    pub found: Vec<Found>,
    /// Entries that are not a kept file of this layout (not a date folder, not a valid name, not
    /// a regular file); left alone, and reported so they are not silently ignored.
    pub strays: Vec<PathBuf>,
}

/// The landing area under one root directory.
#[derive(Debug, Clone)]
pub struct Landing {
    root: PathBuf,
}

/// The folder under the root that holds the digest records of first versions.
const RECORDS: &str = ".sha256";
/// The folder under the root that holds the times files were first seen listed.
const LISTINGS: &str = ".listed";

/// Makes temporary names unique within the process; the process id makes them unique between
/// processes, and `create_new` catches anything else.
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

impl Landing {
    /// The landing area at `root`, which is created on the first file kept.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Keeps `bytes` as the file `name` of `feed`, dated `date`, durably: when this returns, the
    /// bytes and their name survive a crash or a power loss.
    ///
    /// # Errors
    /// An unsafe path, a kept file that does not match its digest, or a file system failure. On
    /// any error, no name is left pointing at partial bytes.
    pub fn keep(
        &self,
        feed: &FeedId,
        date: FileDate,
        name: &FileName,
        bytes: &[u8],
    ) -> Result<Kept, LandingError> {
        let digest = Sha256::from_bytes(sha2::Sha256::digest(bytes).into());
        let folder = self.folder(feed, date, name, true)?;
        let path = folder.join(name.as_str());
        let alternate = folder.join(format!("{name}.{digest}"));
        // A routine recheck should never write even a temporary copy. A previous attempt might
        // have stopped between the link and the directory sync, hence the sync.
        if regular_file(&path)? && sha256_of(&path)? == digest {
            sync_up(&folder)?;
            if !exists(&self.record_folder(feed, date)?.join(name.as_str()))? {
                self.write_record(feed, date, name, digest)?;
            }
            return Ok(Kept { path, sha256: digest });
        }
        if exists(&alternate)? {
            verify(&alternate, digest)?;
            sync_up(&folder)?;
            return Ok(Kept {
                path: alternate,
                sha256: digest,
            });
        }
        // The record comes first: a first version is never visible without one. If this keep
        // stops before its link, the record waits for a file that never came, and the next keep
        // of the name replaces it.
        if !exists(&path)? {
            self.write_record(feed, date, name, digest)?;
        }
        let (temporary, file) = temporary_file(&folder, name)?;
        let linked = write_and_link(file, &temporary, bytes, &path, &alternate, digest);
        let removed = fs::remove_file(&temporary).map_err(io_error(&temporary));
        let kept = linked?;
        removed?;
        sync_up(&folder)?;
        if kept != path {
            // Another writer linked a first version of other bytes in the meantime, after
            // writing its own record, which the one above may have replaced: record its digest.
            let first = sha256_of(&path)?;
            if recorded_at(&self.record_folder(feed, date)?.join(name.as_str()), &path)? != Some(first) {
                self.write_record(feed, date, name, first)?;
            }
        }
        Ok(Kept {
            path: kept,
            sha256: digest,
        })
    }

    /// Whether a file named `name` of `feed`, dated `date`, is kept (in any version).
    ///
    /// # Errors
    /// An unsafe path or a file system failure.
    pub fn contains(&self, feed: &FeedId, date: FileDate, name: &FileName) -> Result<bool, LandingError> {
        let folder = self.folder(feed, date, name, false)?;
        exists(&folder.join(name.as_str()))
    }

    /// The first version of `name` of `feed`, dated `date`, if one is kept.
    ///
    /// # Errors
    /// An unsafe path or a file system failure.
    pub fn first_version(
        &self,
        feed: &FeedId,
        date: FileDate,
        name: &FileName,
    ) -> Result<Option<Found>, LandingError> {
        let folder = self.folder(feed, date, name, false)?;
        let path = folder.join(name.as_str());
        Ok(exists(&path)?.then(|| Found {
            date,
            name: name.clone(),
            path,
            expected: None,
        }))
    }

    /// The kept file with this digest, whichever version landed first.
    ///
    /// # Errors
    /// An unsafe path, no such file, or a file whose bytes do not match.
    pub fn locate(
        &self,
        feed: &FeedId,
        date: FileDate,
        name: &FileName,
        digest: Sha256,
    ) -> Result<PathBuf, LandingError> {
        let folder = self.folder(feed, date, name, false)?;
        let alternate = folder.join(format!("{name}.{digest}"));
        let path = if exists(&alternate)? {
            alternate
        } else {
            folder.join(name.as_str())
        };
        verify(&path, digest)?;
        Ok(path)
    }

    /// The kept file that holds the version of `name` of `feed`, dated `date`, whose digest is
    /// `digest`: its alternate `<name>.<digest>` if there is one, else the first version
    /// `<name>`; `None` when neither is kept. [`Landing::read`] reads it and checks the digest.
    ///
    /// # Errors
    /// An unsafe path or a file system failure.
    pub fn version(
        &self,
        feed: &FeedId,
        date: FileDate,
        name: &FileName,
        digest: Sha256,
    ) -> Result<Option<Found>, LandingError> {
        let folder = self.folder(feed, date, name, false)?;
        let alternate = folder.join(format!("{name}.{digest}"));
        let path = if exists(&alternate)? {
            alternate
        } else {
            folder.join(name.as_str())
        };
        Ok(exists(&path)?.then(|| Found {
            date,
            name: name.clone(),
            path,
            expected: Some(digest),
        }))
    }

    /// The days under which `feed` keeps a file named `name`, in date order: for a version
    /// whose day was not recorded, to find it by [`Landing::version`]. A feed folder that is a
    /// link or lies outside the root is refused, as [`Landing::scan`] refuses it; an entry that
    /// is not a day folder is passed over.
    ///
    /// # Errors
    /// An unsafe feed id or file name, or a failure to list the feed's folder.
    pub fn days_with(&self, feed: &FeedId, name: &FileName) -> Result<Vec<FileDate>, LandingError> {
        plain_component("file name", name.as_str())?;
        let Some(base) = self.feed_folder(feed)? else {
            return Ok(Vec::new());
        };
        let mut days = Vec::new();
        for day in sorted_entries(&base)? {
            let date = day
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|text| FileDate::parse(text).ok());
            let folder = fs::symlink_metadata(&day).is_ok_and(|meta| meta.is_dir());
            if let (Some(date), true) = (date, folder)
                && exists(&day.join(name.as_str()))?
            {
                days.push(date);
            }
        }
        Ok(days)
    }

    /// When `name` of `feed`, dated `date`, was first seen listed: the recorded time, or else
    /// `now`, recorded durably first. Of two writers recording at once, the first record stays
    /// and both get its time.
    ///
    /// # Errors
    /// An unsafe path, a file system failure, or a record that holds no time (left in place).
    pub fn first_listed(
        &self,
        feed: &FeedId,
        date: FileDate,
        name: &FileName,
        now: UtcNanos,
    ) -> Result<UtcNanos, LandingError> {
        plain_component("file name", name.as_str())?;
        let folder = self.records_folder(LISTINGS, feed, date)?;
        let record = folder.join(name.as_str());
        if let Some(listed) = listed_at(&record)? {
            return Ok(listed);
        }
        create_dirs(&folder)?;
        let folder = self.records_folder(LISTINGS, feed, date)?;
        let (temporary, mut file) = temporary_file(&folder, name)?;
        let written = file
            .write_all(format!("{}\n", now.nanos()).as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(io_error(&temporary))
            .and_then(|()| link(&temporary, &record));
        let _ = fs::remove_file(&temporary);
        if !written? {
            // Another writer recorded it first.
            return listed_at(&record)?.ok_or_else(|| io_error(&record)(io::ErrorKind::NotFound.into()));
        }
        sync_up(&folder)?;
        Ok(now)
    }

    /// When the file `found` was first seen listed, if that was recorded
    /// ([`Landing::first_listed`]). `None` for an alternate version: its bytes were published
    /// after the name was first listed.
    ///
    /// # Errors
    /// An unsafe path, a file system failure, or a record that holds no time.
    pub fn listed(&self, feed: &FeedId, found: &Found) -> Result<Option<UtcNanos>, LandingError> {
        if found.expected.is_some() {
            return Ok(None);
        }
        plain_component("file name", found.name.as_str())?;
        let folder = self.records_folder(LISTINGS, feed, found.date)?;
        listed_at(&folder.join(found.name.as_str()))
    }

    /// Every file kept for `feed`, for recovery after a restart. Temporary files (`.*`) are
    /// skipped: they are either being written now or the remains of a crash, never a kept file.
    ///
    /// # Errors
    /// An unsafe feed id, a feed folder that is a link or lies outside the root, or a failure to
    /// list it. An entry beneath it that is not a kept file is a stray, never an error.
    pub fn scan(&self, feed: &FeedId) -> Result<Scan, LandingError> {
        let mut scan = Scan::default();
        let Some(base) = self.feed_folder(feed)? else {
            return Ok(scan);
        };
        for day in sorted_entries(&base)? {
            let date = day
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|text| FileDate::parse(text).ok());
            let folder = fs::symlink_metadata(&day).is_ok_and(|meta| meta.is_dir());
            match date {
                // One unreadable day is a stray, not the end of the feed's recovery.
                Some(date) if folder => {
                    if Self::scan_day(&day, date, &mut scan).is_err() {
                        scan.strays.push(day);
                    }
                }
                Some(_) | None => scan.strays.push(day),
            }
        }
        Ok(scan)
    }

    /// The folder of `feed`, if there is one: a real folder under the root, or nothing of it is
    /// read (a link elsewhere would hand another tree's files in under this feed's name).
    fn feed_folder(&self, feed: &FeedId) -> Result<Option<PathBuf>, LandingError> {
        plain_component("feed", feed.as_str())?;
        let base = self.root.join(feed.as_str());
        if !exists(&base)? {
            return Ok(None);
        }
        let real = fs::symlink_metadata(&base).map_err(io_error(&base))?.is_dir();
        let root = self.root.canonicalize().map_err(io_error(&self.root))?;
        let inside = base.canonicalize().map_err(io_error(&base))?.starts_with(&root);
        if !real || !inside {
            return Err(LandingError::Unsafe(format!(
                "{} is not a folder under {}",
                base.display(),
                root.display()
            )));
        }
        Ok(Some(base))
    }

    fn scan_day(day: &Path, date: FileDate, scan: &mut Scan) -> Result<(), LandingError> {
        for path in sorted_entries(day)? {
            let Some(file) = path.file_name().and_then(OsStr::to_str) else {
                scan.strays.push(path);
                continue;
            };
            if file.starts_with('.') {
                continue;
            }
            // A link, a folder or an entry that cannot be read is a stray; the rest of the day
            // is still scanned.
            match regular_file(&path) {
                Ok(true) => {}
                Ok(false) => continue, // gone since the folder was listed
                Err(_) => {
                    scan.strays.push(path);
                    continue;
                }
            }
            // `<name>.<sha256>` is an alternate version only beside a first version `<name>`.
            let alternate = file.rsplit_once('.').and_then(|(stem, hex)| {
                let digest = Sha256::parse_hex(hex).ok()?;
                day.join(stem).is_file().then_some((stem, digest))
            });
            let (name, expected) = match alternate {
                Some((stem, digest)) => (stem, Some(digest)),
                None => (file, None),
            };
            match FileName::parse(name) {
                Ok(name) if plain_component("file name", name.as_str()).is_ok() => scan.found.push(Found {
                    date,
                    name,
                    path,
                    expected,
                }),
                Ok(_) | Err(_) => scan.strays.push(path),
            }
        }
        Ok(())
    }

    /// The bytes of a found file and their digest, checked against the digest an alternate's
    /// name gives.
    ///
    /// # Errors
    /// A file system failure, or bytes that do not match.
    ///
    /// The file's folders are flushed first: a keep whose last flush failed leaves a name that
    /// may not survive a power loss, and nothing read here may be committed before it would.
    pub fn read(found: &Found) -> Result<(Vec<u8>, Sha256), LandingError> {
        if !regular_file(&found.path)? {
            return Err(LandingError::Mismatch(found.path.clone()));
        }
        if let Some(day) = found.path.parent() {
            sync_up(day)?;
        }
        let bytes = fs::read(&found.path).map_err(io_error(&found.path))?;
        let digest = Sha256::from_bytes(sha2::Sha256::digest(&bytes).into());
        let recorded = recorded_digest(found)?;
        let differs = |expected: Option<Sha256>| expected.is_some_and(|expected| expected != digest);
        if differs(found.expected) || differs(recorded) {
            return Err(LandingError::Mismatch(found.path.clone()));
        }
        Ok((bytes, digest))
    }

    /// The folder of the digest records of `feed` on `date`. Its parts are checked as a kept
    /// file's are, and none of its folders may be a link.
    fn record_folder(&self, feed: &FeedId, date: FileDate) -> Result<PathBuf, LandingError> {
        self.records_folder(RECORDS, feed, date)
    }

    /// The folder of `feed` on `date` in the record tree `tree` under the root. Its parts are
    /// checked as a kept file's are, and none of its folders may be a link.
    fn records_folder(&self, tree: &str, feed: &FeedId, date: FileDate) -> Result<PathBuf, LandingError> {
        plain_component("feed", feed.as_str())?;
        let records = self.root.join(tree);
        let feed_folder = records.join(feed.as_str());
        let folder = feed_folder.join(date.to_string());
        for part in [&records, &feed_folder, &folder] {
            real_folder(part)?;
        }
        Ok(folder)
    }

    /// Records `digest` as that of the first version of `name`, durably, replacing any record.
    fn write_record(
        &self,
        feed: &FeedId,
        date: FileDate,
        name: &FileName,
        digest: Sha256,
    ) -> Result<(), LandingError> {
        let folder = self.record_folder(feed, date)?;
        create_dirs(&folder)?;
        let folder = self.record_folder(feed, date)?;
        let (temporary, mut file) = temporary_file(&folder, name)?;
        let target = folder.join(name.as_str());
        let written = file
            .write_all(format!("{digest}\n").as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&temporary, &target))
            .map_err(io_error(&temporary));
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written?;
        sync_up(&folder)
    }

    /// The folder of `<feed>/<date>`, checked to lie under the root; created if `create`.
    fn folder(
        &self,
        feed: &FeedId,
        date: FileDate,
        name: &FileName,
        create: bool,
    ) -> Result<PathBuf, LandingError> {
        plain_component("feed", feed.as_str())?;
        plain_component("file name", name.as_str())?;
        let feed_folder = self.root.join(feed.as_str());
        let folder = feed_folder.join(date.to_string());
        if create {
            create_dirs(&folder)?;
        }
        // The feed's and the day's folders are real folders: a link, even to another feed's
        // folder under the root, would file one feed's originals under another's name.
        if !real_folder(&feed_folder)? || !real_folder(&folder)? {
            return Ok(folder);
        }
        // A symbolic link on the way (the feed or date folder) must not lead outside the root.
        let base = self.root.canonicalize().map_err(io_error(&self.root))?;
        let resolved = folder.canonicalize().map_err(io_error(&folder))?;
        if !resolved.starts_with(&base) {
            return Err(LandingError::Unsafe(format!(
                "{feed}/{date}/{name} would land outside {}",
                base.display()
            )));
        }
        Ok(folder)
    }
}

/// The digest recorded for a first version when it was kept, if there is a record: at
/// `<root>/.sha256/<feed>/<date>/<name>` for a file at `<root>/<feed>/<date>/<name>`. An
/// alternate version has none (its name carries its digest). A record that is not a regular
/// file holding one digest refuses the file: [`LandingError::Mismatch`].
fn recorded_digest(found: &Found) -> Result<Option<Sha256>, LandingError> {
    let is_first = found.path.file_name().and_then(OsStr::to_str) == Some(found.name.as_str());
    let day = found.path.parent();
    let feed = day.and_then(Path::parent);
    let (Some(day), Some(feed), Some(root), true) = (day, feed, feed.and_then(Path::parent), is_first) else {
        return Ok(None);
    };
    let (Some(day), Some(feed)) = (day.file_name(), feed.file_name()) else {
        return Ok(None);
    };
    let record = root.join(RECORDS).join(feed).join(day).join(found.name.as_str());
    recorded_at(&record, &found.path)
}

/// The digest the record at `record` holds for the file at `file`; `None` without a record. A
/// record that is not a regular file holding one digest is damage ([`LandingError::Mismatch`]
/// for `file`); one that cannot be read now is an I/O error, to try again.
fn recorded_at(record: &Path, file: &Path) -> Result<Option<Sha256>, LandingError> {
    let damaged = || LandingError::Mismatch(file.to_path_buf());
    match fs::symlink_metadata(record) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Err(damaged()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(record)(error)),
    }
    let bytes = fs::read(record).map_err(io_error(record))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| damaged())?;
    let line = text.strip_suffix('\n').unwrap_or(text);
    Sha256::parse_hex(line).map(Some).map_err(|_| damaged())
}

/// The time the listing record at `record` holds; `None` without a record. One that is not a
/// regular file holding one whole time, its digits and then its newline, is
/// [`LandingError::Damaged`]: a record cut short (`1797678000` of `1797678000000000000\n`) would
/// otherwise read as another time. One that cannot be read now is an I/O error, to try again.
fn listed_at(record: &Path) -> Result<Option<UtcNanos>, LandingError> {
    let damaged = || LandingError::Damaged(record.to_path_buf());
    match fs::symlink_metadata(record) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Err(damaged()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(record)(error)),
    }
    let bytes = fs::read(record).map_err(io_error(record))?;
    let line = bytes.strip_suffix(b"\n").ok_or_else(damaged)?;
    // Digits only: `parse` alone would take a sign.
    if line.is_empty() || !line.iter().all(u8::is_ascii_digit) {
        return Err(damaged());
    }
    std::str::from_utf8(line)
        .map_err(|_| damaged())?
        .parse::<i64>()
        .map(|nanos| Some(UtcNanos::from_nanos(nanos)))
        .map_err(|_| damaged())
}

/// Whether `path` is a folder (false if absent); [`LandingError::Unsafe`] for a link or
/// anything else.
fn real_folder(path: &Path) -> Result<bool, LandingError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(LandingError::Unsafe(format!(
            "{} is not a folder",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(path)(error)),
    }
}

/// Flushes a day's folder, then the feed's and the root's, so that the file's name and each
/// folder's entry in its parent are on disk, whoever created the folders. Another writer may
/// have created one and not flushed it yet.
fn sync_up(day: &Path) -> Result<(), LandingError> {
    let mut folder = Some(day);
    for _ in 0..3 {
        let Some(current) = folder.filter(|f| !f.as_os_str().is_empty()) else {
            break;
        };
        sync_dir(current)?;
        folder = current.parent();
    }
    Ok(())
}

/// Creates `dir` and its missing ancestors, flushing each new folder's entry into its parent:
/// otherwise a power loss could drop a new day's folder, and every file under it with it.
fn create_dirs(dir: &Path) -> Result<(), LandingError> {
    let mut missing = Vec::new();
    let mut cursor = dir;
    while !exists(cursor)? {
        missing.push(cursor);
        match cursor.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
            Some(_) | None => break,
        }
    }
    for dir in missing.into_iter().rev() {
        match fs::create_dir(dir) {
            // Another writer (the Python collector, say) made it first; it may not have
            // flushed it, so flush it here too.
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(dir)(error)),
        }
        let parent = dir.parent().filter(|parent| !parent.as_os_str().is_empty());
        sync_dir(parent.unwrap_or(Path::new(".")))?;
    }
    Ok(())
}

/// A feed id or a file name: one plain path component, as `originals.py` requires.
fn plain_component(label: &str, part: &str) -> Result<(), LandingError> {
    let mut chars = part.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if first && rest && !part.contains("..") {
        Ok(())
    } else {
        Err(LandingError::Unsafe(format!(
            "{label} {part:?} is not a plain file name"
        )))
    }
}

fn write_and_link(
    mut file: File,
    temporary: &Path,
    bytes: &[u8],
    path: &Path,
    alternate: &Path,
    digest: Sha256,
) -> Result<PathBuf, LandingError> {
    file.write_all(bytes).map_err(io_error(temporary))?;
    file.sync_all().map_err(io_error(temporary))?;
    drop(file);
    if link(temporary, path)? || sha256_of(path)? == digest {
        return Ok(path.to_path_buf());
    }
    if !link(temporary, alternate)? {
        verify(alternate, digest)?;
    }
    Ok(alternate.to_path_buf())
}

fn temporary_file(folder: &Path, name: &FileName) -> Result<(PathBuf, File), LandingError> {
    loop {
        let n = TEMPORARY.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!(".{name}.{}-{n}.part", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(&path)(error)),
        }
    }
}

/// Gives `source` the name `target` unless that name exists. True if it did.
fn link(source: &Path, target: &Path) -> Result<bool, LandingError> {
    match fs::hard_link(source, target) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(io_error(target)(error)),
    }
}

/// Whether anything (a symbolic link included) has this name.
fn exists(path: &Path) -> Result<bool, LandingError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(path)(error)),
    }
}

/// Whether `path` is a regular file; false if absent, a [`LandingError::Mismatch`] if it is
/// anything else (a symbolic link, a folder): nothing else may stand where a kept file does.
fn regular_file(path: &Path) -> Result<bool, LandingError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(LandingError::Mismatch(path.to_path_buf())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(path)(error)),
    }
}

fn verify(path: &Path, digest: Sha256) -> Result<(), LandingError> {
    if regular_file(path)? && sha256_of(path)? == digest {
        Ok(())
    } else {
        Err(LandingError::Mismatch(path.to_path_buf()))
    }
}

fn sha256_of(path: &Path) -> Result<Sha256, LandingError> {
    let mut file = File::open(path).map_err(io_error(path))?;
    let mut hasher = sha2::Sha256::new();
    let mut block = vec![0_u8; 1 << 20];
    loop {
        let read = file.read(&mut block).map_err(io_error(path))?;
        let Some(chunk) = block.get(..read).filter(|chunk| !chunk.is_empty()) else {
            break;
        };
        hasher.update(chunk);
    }
    Ok(Sha256::from_bytes(hasher.finalize().into()))
}

#[cfg(test)]
thread_local! {
    /// The folders this thread flushed, for the tests of what reaches the disk.
    static SYNCED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn sync_dir(folder: &Path) -> Result<(), LandingError> {
    #[cfg(test)]
    SYNCED.with(|synced| synced.borrow_mut().push(folder.to_path_buf()));
    File::open(folder)
        .and_then(|dir| dir.sync_all())
        .map_err(io_error(folder))
}

fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>, LandingError> {
    let mut paths = fs::read_dir(dir)
        .map_err(io_error(dir))?
        .map(|entry| entry.map(|entry| entry.path()).map_err(io_error(dir)))
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use market_core::{FeedId, FileName};

    use super::{FileDate, Landing, SYNCED, plain_component};

    fn flushed(root: &std::path::Path, folders: &[&str]) {
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        for folder in folders {
            let folder = root.join(folder);
            let folder = folder.to_str().unwrap().trim_end_matches('/');
            assert!(
                synced
                    .iter()
                    .any(|s| s.to_str().unwrap().trim_end_matches('/') == folder),
                "{folder} not flushed: {synced:?}"
            );
        }
    }

    #[test]
    fn a_file_in_a_folder_another_writer_made_flushes_the_folders_above_it() {
        // Another downloader made the day's folder and has not flushed it into its parent yet.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("lse-pre/2026-01-05")).unwrap();
        let landing = Landing::new(root.path());
        SYNCED.with(|synced| synced.borrow_mut().clear());
        let feed = FeedId::parse("lse-pre").unwrap();
        let name = FileName::parse("XLON-pre-2026-01-05T10_00.csv").unwrap();
        let date = FileDate::parse("2026-01-05").unwrap();
        landing.keep(&feed, date, &name, b"abc").unwrap();
        flushed(root.path(), &["", "lse-pre", "lse-pre/2026-01-05"]);
    }

    #[test]
    fn reading_a_kept_file_back_flushes_its_folders_first() {
        // A keep whose last directory flush failed leaves a visible name that may not survive a
        // power loss; it must not be committed before it would.
        let root = tempfile::tempdir().unwrap();
        let landing = Landing::new(root.path());
        let feed = FeedId::parse("lse-pre").unwrap();
        let name = FileName::parse("XLON-pre-2026-01-05T10_00.csv").unwrap();
        let date = FileDate::parse("2026-01-05").unwrap();
        landing.keep(&feed, date, &name, b"abc").unwrap();
        let found = landing.first_version(&feed, date, &name).unwrap().unwrap();
        SYNCED.with(|synced| synced.borrow_mut().clear());
        Landing::read(&found).unwrap();
        flushed(root.path(), &["", "lse-pre", "lse-pre/2026-01-05"]);
    }

    #[test]
    fn the_first_file_of_a_day_flushes_every_folder_it_created_into_its_parent() {
        let root = tempfile::tempdir().unwrap();
        let landing = Landing::new(root.path().join("originals"));
        SYNCED.with(|synced| synced.borrow_mut().clear());
        let feed = FeedId::parse("lse-pre").unwrap();
        let name = FileName::parse("XLON-pre-2026-01-05T10_00.csv").unwrap();
        let date = FileDate::parse("2026-01-05").unwrap();
        landing.keep(&feed, date, &name, b"abc").unwrap();
        let synced = SYNCED.with(|synced| synced.borrow().clone());
        // Each new folder's entry is flushed in its parent, then the file's in the day folder.
        for folder in [
            "",
            "originals",
            "originals/lse-pre",
            "originals/lse-pre/2026-01-05",
        ] {
            let folder = root.path().join(folder);
            let folder = folder.to_str().unwrap().trim_end_matches('/');
            assert!(
                synced
                    .iter()
                    .any(|s| s.to_str().unwrap().trim_end_matches('/') == folder),
                "{folder} not flushed: {synced:?}"
            );
        }
    }

    #[test]
    fn dates_are_exactly_yyyy_mm_dd() {
        assert_eq!(FileDate::parse("2026-01-05").unwrap().to_string(), "2026-01-05");
        for bad in [
            "2026-1-05",
            "2026-02-30",
            "26-01-05",
            "2026-01-05T00",
            "+2026-01-05",
            "２０26-01-05",
            "",
        ] {
            assert!(FileDate::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn components_are_plain() {
        for good in ["lse-pre", "XLON-pre-2026-01-05T10_01.csv", "a.b_c-d"] {
            assert!(plain_component("x", good).is_ok(), "{good}");
        }
        for bad in ["", ".hidden", "a/b", "..", "a..b", "-a", "a b", "a\\b", "é"] {
            assert!(plain_component("x", bad).is_err(), "{bad}");
        }
    }
}
