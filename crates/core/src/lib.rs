//! The RustySeek index: a compact in-memory table of every file name, the query language, the
//! search engine and the on-disk format. This crate knows nothing about drives and file systems.
#![forbid(unsafe_code)]

pub mod edit;
pub mod index;
pub mod loose;
pub mod name;
pub mod pattern;
pub mod plain;
pub mod query;
mod rows;
pub mod search;
pub mod similar;
mod skip;
pub mod store;
pub mod synth;
pub mod time;
pub mod visible;

pub use edit::{Editor, Facts, Refused, Track};
pub use index::{Builder, DirId, EntryId, Journal, NewEntry, Skip, Source, Unreadable, VolumeIndex, VolumeMeta, flag};
pub use query::Query;
pub use search::{Catalog, Hit, Listing, Options, Results, Sort};
pub use visible::Visible;
