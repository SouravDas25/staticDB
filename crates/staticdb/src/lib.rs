//! StaticDB: a key-value store that never loses a confirmed commit.
//!
//! A [`Database`] is spread over one or more folders, usually one on each SSD. See
//! `docs/rust-engine-design.md` for the design and the order of work.

/// With the allocator of Windows, tests with many threads mostly wait for each other. This
/// one makes them about eight times faster.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod compaction;
mod database;
mod disk;
mod error;
mod format;
mod handover;
mod joint;
mod large;
mod levels;
mod log;
mod manifest;
mod members;
mod memtable;
mod mover;
mod object;
mod pages;
mod queue;
mod ranges;
mod shard;
mod slots;
mod space;
mod store;
mod stream;
mod table;
mod wal;
mod worker;

pub use database::{Database, Folder, Options};
pub use error::Error;
pub use object::{Changes, DataType, Label, Object, Upload};
pub use space::Fill;
pub use stream::ValueStream;
pub use wal::Recovery;
pub use worker::Status;

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
