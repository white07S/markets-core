//! Feed adapters: discovery, download and parsing of a feed's files into `market-core` events,
//! with every refused row counted and explained.
//!
//! - [`FeedAdapter`]: discover, fetch, parse; [`Dmd`] implements it for LSEG Delayed Market Data
//!   over an [`HttpGet`] port.
//! - [`parse`]: one file version's bytes into [`Event`]s and [`Rejection`]s, with the column
//!   mapping read from the file's own header.
//!
//! The contract is in the crate's README and in `docs/DESIGN.md` at the root of the repository.

mod adapter;
mod dmd;
mod landing;
mod layout;
mod openfigi;
mod parse;
mod queue;
mod scheduler;
mod text;

pub use adapter::{Discovery, FeedAdapter, Listing};
pub use dmd::{
    DMD_DELAY, Dmd, DmdError, DmdFeed, FEEDS, HttpError, HttpGet, MinuteFile, dmd_availability, dmd_feed,
};
pub use landing::{FileDate, Found, Kept, Landing, LandingError, Scan};
pub use layout::{Column, HeaderError, Kind};
pub use market_core::Event;
pub use openfigi::{OPENFIGI_URL, OpenFigi, OpenFigiError, OpenFigiLimits};
pub use parse::{Feed, FileError, ParsedFile, Rejection, RowError, lines, parse, trade_line_digest};
pub use queue::QueueUsage;
pub use scheduler::{
    Clock, Commit, Failure, FeedUsage, Ledger, Limits, Opened, Outcome, Report, Scheduler, Source, Stage,
    Version,
};
