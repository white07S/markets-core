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
mod layout;
mod openfigi;
mod parse;
mod text;

pub use adapter::{FeedAdapter, Listing};
pub use dmd::{Dmd, DmdError, DmdFeed, FEEDS, HttpError, HttpGet, MinuteFile, dmd_feed};
pub use layout::{Column, HeaderError, Kind};
pub use openfigi::{OpenFigi, OpenFigiError};
pub use parse::{Event, Feed, FileError, ParsedFile, Rejection, RowError, parse};
