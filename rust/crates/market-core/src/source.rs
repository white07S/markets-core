//! Source identity: which file version and which line a row came from.

use std::fmt;

use crate::codes::FileName;
use crate::ids::{FeedId, FileVersionId};
use crate::time::{AvailableAt, ReceivedAt};

/// Why a source reference was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceError {
    /// Line numbers start at 1.
    LineZero,
    /// A SHA-256 digest in text is exactly 64 lower-case hexadecimal digits.
    Sha256Text,
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineZero => f.write_str("line numbers start at 1"),
            Self::Sha256Text => f.write_str("a SHA-256 digest is 64 lower-case hexadecimal digits"),
        }
    }
}

impl std::error::Error for SourceError {}

/// A line of a file, counted from 1 as the file's own parser numbers its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineNumber(u32);

impl LineNumber {
    /// The line with this number.
    ///
    /// # Errors
    /// [`SourceError::LineZero`] for 0.
    pub const fn new(line: u32) -> Result<Self, SourceError> {
        if line == 0 {
            Err(SourceError::LineZero)
        } else {
            Ok(Self(line))
        }
    }

    /// The number.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A source row: (file version, line). Every event has exactly one, and it is the last part of
/// the ordering key, so no two events of one stream tie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceRow {
    /// The file version the row was read from.
    pub file_version: FileVersionId,
    /// The row's line in that file version.
    pub line: LineNumber,
}

/// A sequence number the source gives its rows, where a feed has one. It orders rows that share
/// a timestamp before the file version and line do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceSequence(u64);

impl SourceSequence {
    /// The source's number, as delivered.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A SHA-256 digest of a file's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256([u8; 32]);

impl Sha256 {
    /// The digest with these bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Reads the 64 lower-case hexadecimal digits a digest is written as.
    ///
    /// # Errors
    /// [`SourceError::Sha256Text`] for any other text.
    pub fn parse_hex(text: &str) -> Result<Self, SourceError> {
        if text.len() != 64 {
            return Err(SourceError::Sha256Text);
        }
        let mut bytes = [0_u8; 32];
        let mut nibbles = text.chars().map(|c| match c {
            '0'..='9' | 'a'..='f' => c.to_digit(16).and_then(|d| u8::try_from(d).ok()),
            _ => None,
        });
        for byte in &mut bytes {
            let (high, low) = (nibbles.next().flatten(), nibbles.next().flatten());
            let (Some(high), Some(low)) = (high, low) else {
                return Err(SourceError::Sha256Text);
            };
            *byte = high.checked_shl(4).unwrap_or(0) | low;
        }
        Ok(Self(bytes))
    }

    /// The bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Sha256 {
    /// 64 lower-case hexadecimal digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// What identifies a file version: the feed, the file's logical name and the SHA-256 of its
/// bytes. A resent identical file has the same key; a changed file has a new one. Deduplicate
/// versions by this key, never by the whole [`FileVersion`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileVersionKey {
    /// The feed that published it.
    pub feed: FeedId,
    /// Its logical name in the feed.
    pub name: FileName,
    /// The SHA-256 of its bytes.
    pub sha256: Sha256,
}

/// One version of a file a feed published: its identity, the id the ledger gave it, and the
/// times that belong to the file rather than to any one row.
///
/// It is deliberately not `Hash`: the times are what this system recorded, not identity, so sets
/// and maps of versions are keyed by [`FileVersionKey`] (or by the id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    /// The id the ledger assigned to this version.
    pub id: FileVersionId,
    /// What identifies it.
    pub key: FileVersionKey,
    /// When this system first held its bytes.
    pub received: ReceivedAt,
    /// When its rows became usable, observed or estimated.
    pub available: AvailableAt,
}

impl FileVersion {
    /// What identifies the version.
    #[must_use]
    pub const fn key(&self) -> &FileVersionKey {
        &self.key
    }
}
