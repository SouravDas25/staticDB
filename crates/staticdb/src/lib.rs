//! StaticDB: a key-value store that never loses a confirmed commit.
//!
//! So far this is one store on one disk. See `docs/rust-engine-design.md` for the design
//! and the order of work.

mod compaction;
mod disk;
mod error;
mod format;
mod levels;
mod log;
mod manifest;
mod memtable;
mod object;
mod pages;
mod shard;
mod slots;
mod store;
mod table;
mod wal;
mod worker;

pub use error::Error;
pub use object::{Changes, CommitNo, DataType, Label, Object};
pub use wal::Recovery;
pub use worker::Store;

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
