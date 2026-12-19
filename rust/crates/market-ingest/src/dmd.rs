//! LSEG Delayed Market Data (DMD): its eight feeds, its minute-file names, and its API.
//!
//! The API (the `collector.dmd_url` of `markets.toml`) answers two requests:
//! `GET <api>/files`, every file of the last two days per market title, and
//! `GET <api>/download?fileName=<key>`, a short-lived signed link to one file. HTTP itself is a
//! port ([`HttpGet`]), so this module holds the source's rules and no network client.

use std::fmt;
use std::time::Duration;

use market_core::{
    AvailableAt, DmdMinute, FeedId, FileName, FileVersionId, IdError, ReceivedAt, SeriesKeyRule, UtcNanos,
};
use serde::Deserialize;

use crate::adapter::{Discovery, FeedAdapter, Listing};
use crate::landing::FileDate;
use crate::layout::Kind;
use crate::parse::{self, Feed, FileError, ParsedFile};

/// One DMD feed: its id, the market title the API lists it under, what it publishes, and the
/// series key it declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmdFeed {
    /// The feed's id, as in `markets.toml`.
    pub id: &'static str,
    /// The market title the API uses, verbatim.
    pub title: &'static str,
    /// Pre-trade or post-trade.
    pub kind: Kind,
    /// The series key: the venue's book id where the feed's layout gives one (pre-trade, and the
    /// UK post-trade layout of LSE and Turquoise UK), otherwise the instrument, the MIC of
    /// execution and the currency (Turquoise Europe post-trade, whose EU layout has no book id,
    /// and the TRADEcho reports).
    pub key: SeriesKeyRule,
}

impl DmdFeed {
    /// What the parser needs to know of this feed.
    ///
    /// # Errors
    /// Never for the feeds of [`FEEDS`]; an [`IdError`] for an invalid id.
    pub fn feed(&self) -> Result<Feed, IdError> {
        Ok(Feed {
            id: FeedId::parse(self.id)?,
            kind: self.kind,
            key: self.key,
        })
    }
}

const fn feed(id: &'static str, title: &'static str, kind: Kind, key: SeriesKeyRule) -> DmdFeed {
    DmdFeed { id, title, kind, key }
}

/// The eight DMD feeds, as in `python/src/markets_core/feeds.py`.
pub const FEEDS: [DmdFeed; 8] = [
    feed(
        "trq-uk-pre",
        "Turquoise UK Pre-Trade Documents",
        Kind::PreTrade,
        SeriesKeyRule::VenueBook,
    ),
    feed(
        "trq-uk-post",
        "Turquoise UK Post-Trade Documents",
        Kind::PostTrade,
        SeriesKeyRule::VenueBook,
    ),
    feed(
        "trq-eu-pre",
        "Turquoise Europe Pre-Trade Documents",
        Kind::PreTrade,
        SeriesKeyRule::VenueBook,
    ),
    feed(
        "trq-eu-post",
        "Turquoise Europe Post-Trade Documents",
        Kind::PostTrade,
        SeriesKeyRule::InstrumentMicCurrency,
    ),
    feed(
        "lse-pre",
        "LSE Pre-Trade Documents",
        Kind::PreTrade,
        SeriesKeyRule::VenueBook,
    ),
    feed(
        "lse-post",
        "LSE Post-Trade Documents",
        Kind::PostTrade,
        SeriesKeyRule::VenueBook,
    ),
    feed(
        "echo-uk-post",
        "TRADEcho UK Post-Trade Documents",
        Kind::PostTrade,
        SeriesKeyRule::InstrumentMicCurrency,
    ),
    feed(
        "echo-eu-post",
        "TRADEcho EU Post-Trade Documents",
        Kind::PostTrade,
        SeriesKeyRule::InstrumentMicCurrency,
    ),
];

/// The DMD feed with this id.
#[must_use]
pub fn dmd_feed(id: &str) -> Option<DmdFeed> {
    FEEDS.into_iter().find(|feed| feed.id == id)
}

/// How long after a minute DMD publishes its file: "about 15 minutes" (`docs/DESIGN.md`,
/// section 2), the delay of the rule `dmd-minute-plus-delay` v1.
pub const DMD_DELAY: Duration = Duration::from_secs(15 * 60);

/// When the rows of the DMD file `name` became available (`docs/DESIGN.md`, section 3, Clocks):
/// observed at `listed`, the time of a catalogue response that listed it, when one was seen;
/// otherwise estimated from its minute by `dmd-minute-plus-delay` v1. A file that is neither (not
/// a minute file, and not seen listed) is given `received`, observed: its bytes were held then,
/// so it was listed by then.
#[must_use]
pub fn dmd_availability(name: &FileName, listed: Option<UtcNanos>, received: ReceivedAt) -> AvailableAt {
    if let Some(listed) = listed {
        return AvailableAt::observed(listed);
    }
    MinuteFile::parse(name.as_str())
        .and_then(|file| DmdMinute::new(file.start, DMD_DELAY).ok())
        .map_or_else(|| AvailableAt::observed(received.utc()), DmdMinute::estimate)
}

/// A DMD minute file's name, `<MIC>-<pre|post>-<YYYY-MM-DD>T<HH>_<MM>.csv`, read: which kind of
/// file it is and the start of the UTC minute it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MinuteFile {
    /// Pre-trade or post-trade.
    pub kind: Kind,
    /// The start of the minute the file covers.
    pub start: UtcNanos,
}

impl MinuteFile {
    /// Reads a minute file's name; `None` for any other name (a daily archive included).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let (kind, stamp) = split_name(name.strip_suffix(".csv")?)?;
        if !has_shape(stamp, "dddd-dd-ddTdd_dd") {
            return None;
        }
        let (date, time) = stamp.split_once('T')?;
        let (hour, minute) = time.split_once('_')?;
        let at: jiff::Timestamp = format!("{date}T{hour}:{minute}:00Z").parse().ok()?;
        let start = UtcNanos::from_nanos(i64::try_from(at.as_nanosecond()).ok()?);
        Some(Self { kind, start })
    }
}

/// Whether `name` is a feed's archive of one day, `<MIC>-<pre|post>-<YYYY-MM-DD>.csv.gz`: that
/// day's minute files again. Any other compressed name is not one.
#[must_use]
fn is_daily_archive(name: &str) -> bool {
    name.strip_suffix(".csv.gz")
        .and_then(split_name)
        .is_some_and(|(_, day)| has_shape(day, "dddd-dd-dd") && day.parse::<jiff::civil::Date>().is_ok())
}

/// `<MIC>-<pre|post>-<rest>` into the kind and the rest; `None` for any other shape.
fn split_name(name: &str) -> Option<(Kind, &str)> {
    let (mic, rest) = name.split_once('-')?;
    if mic.len() != 4 || !mic.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let (kind, rest) = rest.split_once('-')?;
    let kind = match kind {
        "pre" => Kind::PreTrade,
        "post" => Kind::PostTrade,
        _ => return None,
    };
    Some((kind, rest))
}

/// Whether `text` has `shape`'s length, with an ASCII digit wherever `shape` has `d` and the
/// same byte elsewhere.
fn has_shape(text: &str, shape: &str) -> bool {
    text.len() == shape.len()
        && text.bytes().zip(shape.bytes()).all(|(b, s)| match s {
            b'd' => b.is_ascii_digit(),
            other => b == other,
        })
}

/// An HTTP GET, as the DMD adapter needs it. The implementation follows redirects, sets its own
/// user agent and time-outs, and refuses a body shorter than its announced length.
pub trait HttpGet {
    /// The body of a successful (2xx) response to `GET url`.
    ///
    /// # Errors
    /// Any failure, described without the URL's query string, which for a signed link is a
    /// credential.
    fn get(&self, url: &str) -> Result<Vec<u8>, HttpError>;
}

/// Why an HTTP request failed. Never holds a query string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError(pub String);

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HttpError {}

/// Why the DMD API could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmdError {
    /// The request failed.
    Http(HttpError),
    /// A response is not the JSON the API answers with.
    Response(String),
    /// The catalogue lists a file name that is not a valid file name.
    Name(String),
    /// The catalogue gives a file a date that is not `YYYY-MM-DD`.
    Date(String),
    /// A download's body is empty.
    Empty(FileName),
}

impl fmt::Display for DmdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(error) => write!(f, "request failed: {error}"),
            Self::Response(detail) => write!(f, "unexpected response: {detail}"),
            Self::Name(name) => write!(f, "invalid file name in the catalogue: {name:?}"),
            Self::Date(date) => write!(f, "invalid file date in the catalogue: {date:?}"),
            Self::Empty(name) => write!(f, "{name}: empty body"),
        }
    }
}

impl std::error::Error for DmdError {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogueBody {
    result: CatalogueResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogueResult {
    initial_payload_response: CataloguePayload,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CataloguePayload {
    file_details: std::collections::BTreeMap<String, Vec<CatalogueFile>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogueFile {
    file_name: String,
    file_key: String,
    file_date: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadBody {
    result: DownloadResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadResult {
    pre_signed_url: String,
}

/// Describes a response that is not the JSON expected, without quoting any of it: serde's own
/// message can quote a value, and a download response holds a signed link, which is a
/// credential.
fn json_error(what: &str, error: &serde_json::Error) -> String {
    let kind = match error.classify() {
        serde_json::error::Category::Io => "unreadable",
        serde_json::error::Category::Syntax => "not JSON",
        serde_json::error::Category::Data => "not the expected shape",
        serde_json::error::Category::Eof => "cut short",
    };
    format!(
        "{what}: {kind} (line {}, column {})",
        error.line(),
        error.column()
    )
}

/// One DMD feed, read through its API.
#[derive(Debug, Clone)]
pub struct Dmd<H> {
    api: String,
    title: &'static str,
    feed: Feed,
    http: H,
}

impl<H: HttpGet> Dmd<H> {
    /// The feed `feed` at the API `api` (for example `https://dmd.example.com/api/web`).
    ///
    /// # Errors
    /// An [`IdError`] for an invalid feed id.
    pub fn new(api: &str, feed: &DmdFeed, http: H) -> Result<Self, IdError> {
        Ok(Self {
            api: api.trim_end_matches('/').to_owned(),
            title: feed.title,
            feed: feed.feed()?,
            http,
        })
    }

    fn get(&self, url: &str) -> Result<Vec<u8>, DmdError> {
        self.http.get(url).map_err(DmdError::Http)
    }
}

impl<H: HttpGet> FeedAdapter for Dmd<H> {
    type Error = DmdError;

    /// The feed's files in the catalogue, in the catalogue's order. A file the catalogue lists
    /// twice is listed once. A daily archive (`<prefix>-<day>.csv.gz`, the day's minute files
    /// again, [`is_daily_archive`]) is only counted: [`parse`](Self::parse) would refuse it. Any
    /// other name is listed, so that one the parser refuses is reported.
    fn discover(&self) -> Result<Discovery, DmdError> {
        let body = self.get(&format!("{}/files", self.api))?;
        let body: CatalogueBody = serde_json::from_slice(&body)
            .map_err(|error| DmdError::Response(json_error("catalogue", &error)))?;
        let files = body
            .result
            .initial_payload_response
            .file_details
            .into_iter()
            .find(|(title, _)| title == self.title)
            .map(|(_, files)| files)
            .unwrap_or_default();
        let mut listings: Vec<Listing> = Vec::with_capacity(files.len());
        let mut archives: u64 = 0;
        for file in files {
            if is_daily_archive(&file.file_name) {
                archives = archives.saturating_add(1);
                continue;
            }
            let name =
                FileName::parse(&file.file_name).map_err(|_| DmdError::Name(file.file_name.clone()))?;
            let date =
                FileDate::parse(&file.file_date).map_err(|_| DmdError::Date(file.file_date.clone()))?;
            let listing = Listing {
                name,
                date,
                key: file.file_key,
            };
            if !listings.contains(&listing) {
                listings.push(listing);
            }
        }
        Ok(Discovery { listings, archives })
    }

    fn fetch(&self, listing: &Listing) -> Result<Vec<u8>, DmdError> {
        // The catalogue gives keys with `=` escaped as `%3D`; the download wants the key itself.
        let key = listing.key.replace("%3D", "=");
        let query: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("fileName", &key)
            .finish();
        let link = self.get(&format!("{}/download?{query}", self.api))?;
        let link: DownloadBody = serde_json::from_slice(&link)
            .map_err(|error| DmdError::Response(json_error("download link", &error)))?;
        let body = self.get(&link.result.pre_signed_url)?;
        if body.is_empty() {
            return Err(DmdError::Empty(listing.name.clone()));
        }
        Ok(body)
    }

    /// Parses a minute file; any other name (a daily archive included), or a minute file of the
    /// other kind, is refused as the Python parser refuses it.
    fn parse(&self, name: &FileName, version: FileVersionId, bytes: &[u8]) -> Result<ParsedFile, FileError> {
        match MinuteFile::parse(name.as_str()) {
            Some(minute) if minute.kind == self.feed.kind => parse::parse(&self.feed, version, bytes),
            Some(_) | None => Err(FileError::Name(name.as_str().to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FEEDS, MinuteFile, dmd_feed, is_daily_archive};
    use crate::layout::Kind;

    #[test]
    fn minute_file_names() {
        let file = MinuteFile::parse("XLON-pre-2026-01-05T10_01.csv").unwrap();
        assert_eq!(file.kind, Kind::PreTrade);
        assert_eq!(file.start.nanos(), 1_767_607_260_000_000_000);
        for name in [
            "XLON-pre-2026-01-05T10_01.csv.gz",
            "XLON-pre-2026-13-05T10_01.csv",
            "XLON-pre-2026-01-05T24_00.csv",
            "XLON-mid-2026-01-05T10_01.csv",
            "xlon-pre-2026-01-05T10_01.csv",
            "XLON-pre-2026-1-05T10_01.csv",
            "XLON-pre-2026-01-05T10:01.csv",
        ] {
            assert_eq!(MinuteFile::parse(name), None, "{name}");
        }
    }

    #[test]
    fn daily_archive_names() {
        assert!(is_daily_archive("XLON-pre-2026-01-05.csv.gz"));
        assert!(is_daily_archive("TRQX-post-2026-12-31.csv.gz"));
        for name in [
            "XLON-pre-2026-01-05T10_01.csv.gz",
            "XLON-pre-2026-01-05.csv",
            "XLON-pre-2026-02-30.csv.gz",
            "XLON-mid-2026-01-05.csv.gz",
            "xlon-pre-2026-01-05.csv.gz",
            "XLON-pre-2026-1-05.csv.gz",
            "notes.gz",
        ] {
            assert!(!is_daily_archive(name), "{name}");
        }
    }

    #[test]
    fn every_feed_id_is_valid_and_unique() {
        for feed in FEEDS {
            assert!(feed.feed().is_ok(), "{}", feed.id);
            assert_eq!(dmd_feed(feed.id), Some(feed));
        }
    }
}
