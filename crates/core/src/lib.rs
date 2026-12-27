//! The RustySeek index: a compact in-memory table of every file name, the query language, the
//! search engine and the on-disk format. This crate knows nothing about Windows or NTFS.
#![forbid(unsafe_code)]

pub mod index;
pub mod name;
pub mod query;
pub mod search;
pub mod similar;
mod skip;
pub mod store;
pub mod synth;
pub mod time;

pub use index::{Builder, DirId, EntryId, Journal, NewEntry, Source, Unreadable, VolumeIndex, VolumeMeta, flag};
pub use query::Query;
pub use search::{Catalog, Hit, Options, Results, Sort};
