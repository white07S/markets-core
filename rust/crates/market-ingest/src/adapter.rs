//! The interface every feed implements: what files it lists, their bytes, and their rows.

use market_core::{FileName, FileVersionId};

use crate::landing::FileDate;
use crate::parse::{FileError, ParsedFile};

/// A file a feed lists: its logical name, the day the feed files it under, and the key the
/// adapter fetches it by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Listing {
    /// The file's logical name in its feed.
    pub name: FileName,
    /// The day the feed files it under; the landing area keeps it in that day's folder.
    pub date: FileDate,
    /// What the adapter needs to fetch it; opaque to everyone else.
    pub key: String,
}

/// What one discovery found: the files to take in, and how many archives the feed also listed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// The files to take in, each at most once.
    pub listings: Vec<Listing>,
    /// Archives the feed lists besides its files (a day's files again, in one compressed file),
    /// left out of `listings` and only counted.
    pub archives: u64,
}

/// A feed: discover its files, fetch one's bytes, parse a kept version of them.
///
/// The three steps are separate so the caller keeps the bytes durably between fetching and
/// parsing (`docs/DESIGN.md`, section 4): `fetch` returns the bytes as published, and `parse`
/// reads only bytes the caller passes in, never the network.
///
/// The contract every implementation keeps:
/// - `discover` lists each file at most once, and no archive of files it lists one by one.
/// - `fetch` returns the whole file as published, or an error; never an empty or partial body.
/// - `parse` is a function of the listing's name, the version and the bytes: the same input
///   gives the same [`ParsedFile`], every event's source row is `version` and a line of the file,
///   and every non-empty data line is either an event or a rejection, once.
pub trait FeedAdapter {
    /// Why discovery or a fetch failed.
    type Error: std::error::Error;

    /// The files the feed lists now, archives counted apart.
    ///
    /// # Errors
    /// The listing could not be obtained or read.
    fn discover(&self) -> Result<Discovery, Self::Error>;

    /// The bytes of a listed file, exactly as published (an archive stays compressed).
    ///
    /// # Errors
    /// The file could not be fetched whole.
    fn fetch(&self, listing: &Listing) -> Result<Vec<u8>, Self::Error>;

    /// Parses a kept version of the file `name`.
    ///
    /// # Errors
    /// A [`FileError`] when the file as a whole is refused; it is then quarantined.
    fn parse(&self, name: &FileName, version: FileVersionId, bytes: &[u8]) -> Result<ParsedFile, FileError>;
}
