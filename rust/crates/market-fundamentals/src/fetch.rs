//! The SEC's files over HTTP, no faster than a set pace, each kept as received (gzip) so that a
//! change of the rules reads them again without asking the SEC.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};

/// Why a file could not be had.
#[derive(Debug)]
pub enum FetchError {
    /// The server refuses this client (403, 429): stop asking, or it refuses for longer.
    Refused(u16),
    /// This file failed, after retries.
    Failed(String),
    /// Offline, and no answer for this file was ever kept.
    NotKept(String),
    /// The copy kept here could not be read or written.
    Kept(io::Error),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(status) => write!(f, "the server refuses requests (HTTP {status})"),
            Self::Failed(why) => f.write_str(why),
            Self::NotKept(path) => write!(f, "{path} was never fetched: load without --offline"),
            Self::Kept(error) => write!(f, "the kept copy: {error}"),
        }
    }
}

impl std::error::Error for FetchError {}

/// Where files come from and are kept.
#[derive(Debug)]
pub struct Files {
    agent: ureq::Agent,
    base: String,
    archive: String,
    dir: PathBuf,
    /// Read the kept copies only, never the network.
    offline: bool,
    interval: Duration,
    next: Mutex<Option<Instant>>,
}

/// The largest file accepted, compressed or not.
const MAX_BYTES: u64 = 512 << 20;

impl Files {
    /// Files under `base`, and those below `Archives/` under `archive`, kept in `dir`, at most
    /// `per_second` requests a second by all threads together.
    #[must_use]
    pub fn new(
        base: &str,
        archive: &str,
        dir: &Path,
        user_agent: &str,
        per_second: u32,
        offline: bool,
    ) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(user_agent)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(90)))
            .http_status_as_error(false)
            .build();
        Self {
            agent: config.into(),
            base: base.trim_end_matches('/').to_owned(),
            archive: archive.trim_end_matches('/').to_owned(),
            dir: dir.to_owned(),
            offline,
            interval: Duration::from_secs(1)
                .checked_div(per_second.max(1))
                .unwrap_or(Duration::from_secs(1)),
            next: Mutex::new(None),
        }
    }

    /// Whether only the kept copies are read.
    #[must_use]
    pub fn offline(&self) -> bool {
        self.offline
    }

    /// Waits for this request's turn.
    #[expect(clippy::disallowed_methods, reason = "pacing requests is about real time")]
    fn turn(&self) {
        let wait = {
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            let at = next.map_or(now, |at| at.max(now));
            *next = at.checked_add(self.interval);
            at.saturating_duration_since(now)
        };
        thread::sleep(wait);
    }

    /// Where the file at `path` is kept, and where it is noted that the server has no such file:
    /// without the note, offline, "no file" and "never asked" would look the same.
    fn places(&self, path: &str) -> (PathBuf, PathBuf) {
        let path = path.trim_start_matches('/');
        (
            self.dir.join(format!("{path}.gz")),
            self.dir.join(format!("{path}.404")),
        )
    }

    fn kept(&self, path: &str) -> Result<Option<Vec<u8>>, FetchError> {
        let (kept, none) = self.places(path);
        match fs::read(&kept) {
            Ok(bytes) => unpack(&bytes).map(Some).map_err(FetchError::Kept),
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(FetchError::Kept(error)),
            Err(_) if none.exists() => Ok(None),
            Err(_) => Err(FetchError::NotKept(path.to_owned())),
        }
    }

    /// As [`Files::get`], for a file that never changes: the kept copy, where there is one.
    ///
    /// # Errors
    /// As [`Files::get`].
    pub fn once(&self, path: &str) -> Result<Option<Vec<u8>>, FetchError> {
        match self.kept(path) {
            Err(FetchError::NotKept(_)) => self.get(path),
            kept => kept,
        }
    }

    /// The file at `path`, decompressed; `None` when there is none (404).
    ///
    /// # Errors
    /// As [`FetchError`] says; a server error or a broken connection is tried three times.
    pub fn get(&self, path: &str) -> Result<Option<Vec<u8>>, FetchError> {
        if self.offline {
            return self.kept(path);
        }
        let (kept, none) = self.places(path);
        let path = path.trim_start_matches('/');
        let base = if path.starts_with("Archives/") {
            &self.archive
        } else {
            &self.base
        };
        let mut last = String::new();
        for pause in [0_u64, 3, 15] {
            thread::sleep(Duration::from_secs(pause));
            self.turn();
            let url = format!("{base}/{path}");
            let answer = self
                .agent
                .get(&url)
                .header("Accept", "*/*")
                .header("Accept-Encoding", "gzip")
                // Without a language, www.sec.gov refuses (403).
                .header("Accept-Language", "en-US")
                .call();
            let mut response = match answer {
                Ok(response) => response,
                Err(error) => {
                    last = format!("GET {path}: {error}");
                    continue;
                }
            };
            match response.status().as_u16() {
                200 => {}
                404 => {
                    if let Some(dir) = none.parent() {
                        fs::create_dir_all(dir).map_err(FetchError::Kept)?;
                    }
                    fs::write(&none, []).map_err(FetchError::Kept)?;
                    return Ok(None);
                }
                status @ (403 | 429) => return Err(FetchError::Refused(status)),
                status => {
                    last = format!("GET {path}: HTTP {status}");
                    continue;
                }
            }
            match response
                .body_mut()
                .with_config()
                .limit(MAX_BYTES)
                .read_to_vec()
                .map_err(|e| e.to_string())
                .and_then(|bytes| {
                    // Unpacked before it is kept, so a cut-off body is never kept.
                    unpack(&bytes)
                        .map(|plain| (bytes, plain))
                        .map_err(|e| e.to_string())
                }) {
                Ok((bytes, plain)) => {
                    keep(&kept, &bytes).map_err(FetchError::Kept)?;
                    return Ok(Some(plain));
                }
                Err(error) => last = format!("GET {path}: {error}"),
            }
        }
        Err(FetchError::Failed(last))
    }
}

fn is_gzip(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

fn unpack(bytes: &[u8]) -> io::Result<Vec<u8>> {
    if !is_gzip(bytes) {
        return Ok(bytes.to_vec());
    }
    let mut plain = Vec::new();
    GzDecoder::new(bytes).take(MAX_BYTES).read_to_end(&mut plain)?;
    Ok(plain)
}

/// Writes the file beside its place, then moves it there: a reader never sees half of one.
fn keep(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let part = path.with_extension("part");
    if is_gzip(bytes) {
        fs::write(&part, bytes)?;
    } else {
        let mut packed = GzEncoder::new(Vec::new(), Compression::default());
        packed.write_all(bytes)?;
        fs::write(&part, packed.finish()?)?;
    }
    fs::rename(&part, path)
}
