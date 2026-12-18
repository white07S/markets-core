//! Internal ids: assigned by this system, never reused, never derived from a vendor's code.

use std::fmt;

/// Why an id was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdError {
    /// A numeric id is zero or negative; ids start at 1.
    NotPositive(i64),
    /// A feed id is empty or longer than [`MAX_FEED_ID_LEN`] bytes.
    FeedIdLength(usize),
    /// A feed id has a character other than `a`–`z`, `0`–`9` and an inner `-`, or does not
    /// start with a letter.
    FeedIdCharacter {
        /// Position of the first offending character, counted from 0.
        position: usize,
        /// The character found there.
        found: char,
    },
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPositive(value) => write!(f, "id {value} is not positive"),
            Self::FeedIdLength(len) => {
                write!(f, "feed id of {len} bytes, outside 1 to {MAX_FEED_ID_LEN}")
            }
            Self::FeedIdCharacter { position, found } => {
                write!(
                    f,
                    "feed id character {found:?} not allowed at position {position}"
                )
            }
        }
    }
}

impl std::error::Error for IdError {}

macro_rules! numeric_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(i64);

        impl $name {
            /// The id with this number, as stored (a positive `bigint`).
            ///
            /// # Errors
            /// [`IdError::NotPositive`] for zero or a negative number.
            pub const fn new(value: i64) -> Result<Self, IdError> {
                if value > 0 { Ok(Self(value)) } else { Err(IdError::NotPositive(value)) }
            }

            /// The number.
            #[must_use]
            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

numeric_id!(
    /// A legal entity.
    EntityId
);
numeric_id!(
    /// One economically distinct instrument: a share class, a bond issue, an option series.
    InstrumentId
);
numeric_id!(
    /// One instrument on one venue in one quote currency: a trading line.
    ListingId
);
numeric_id!(
    /// The stream a feed delivers, assigned to a [`SeriesKey`](crate::SeriesKey) when its first
    /// row is seen, before anything about it is resolved.
    SeriesId
);
numeric_id!(
    /// One version of a file a feed published: the bytes of one logical name with one SHA-256.
    FileVersionId
);
numeric_id!(
    /// One committed ingestion batch. Batch numbers are assigned in commit order.
    BatchId
);

/// Most bytes a [`FeedId`] may have.
pub const MAX_FEED_ID_LEN: usize = 64;

/// A feed's short name (`venue-pre`, `apa-post`): lower-case letters, digits and inner hyphens,
/// starting with a letter, at most 64 bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FeedId(String);

impl FeedId {
    /// Validates a feed name.
    ///
    /// # Errors
    /// [`IdError::FeedIdLength`] or [`IdError::FeedIdCharacter`].
    pub fn parse(text: &str) -> Result<Self, IdError> {
        if text.is_empty() || text.len() > MAX_FEED_ID_LEN {
            return Err(IdError::FeedIdLength(text.len()));
        }
        let last = text.chars().count().saturating_sub(1);
        let bad = text.chars().enumerate().find(|&(position, c)| {
            let allowed = c.is_ascii_lowercase() || (position > 0 && c.is_ascii_digit()) || {
                c == '-' && position > 0 && position < last
            };
            !allowed
        });
        if let Some((position, found)) = bad {
            return Err(IdError::FeedIdCharacter { position, found });
        }
        Ok(Self(text.to_owned()))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FeedId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

numeric_id!(
    /// One immutable source record cited as evidence.
    SourceRecordId
);
numeric_id!(
    /// One recorded reference-data decision.
    ResolutionId
);
