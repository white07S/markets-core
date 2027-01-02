//! Fundamentals of listed companies: which companies a universe holds, what they filed, and
//! quarterly and annual figures that can be compared and traced to the filing that states them.
//!
//! ```text
//! screener + ticker map ─▶ universe (ref: company, instrument, listing)
//! company facts + submissions ─▶ facts as filed ─▶ normalize ─▶ figures
//! ```
//!
//! The readers ([`screener`], [`sec`]) and the rules ([`metrics`], [`normalize`], [`splits`]) are pure: bytes
//! or rows in, values out; [`fetch`] and [`store`] reach the network and PostgreSQL. A source for
//! another market adds a reader and its tags.

pub mod accounts;
pub mod documents;
pub mod fetch;
pub mod metrics;
pub mod normalize;
pub mod releases;
pub mod screener;
pub mod sec;
pub mod splits;
pub mod store;
