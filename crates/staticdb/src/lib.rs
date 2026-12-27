//! StaticDB: a key-value store that never loses a confirmed commit.
//!
//! So far this is one store on one disk, and its data has to fit in memory. See
//! `docs/rust-engine-design.md` for the design and the order of work.

mod disk;
mod error;
mod format;
mod memtable;
mod object;
mod shard;
mod store;
mod wal;
mod worker;

pub use error::Error;
pub use object::{Changes, CommitNo, DataType, Label, Object};
pub use wal::Recovery;
pub use worker::Store;

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
