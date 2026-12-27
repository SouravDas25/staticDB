//! StaticDB: a key-value store that never loses a confirmed commit.
//!
//! A [`Database`] is spread over one or more folders, usually one on each SSD. See
//! `docs/rust-engine-design.md` for the design and the order of work.
//!
//! This crate decides which store gets what, and moves data between them. Everything about a
//! single store is in `staticdb-engine`.

/// With the allocator of Windows, tests with many threads mostly wait for each other. This
/// one makes them about eight times faster.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod database;
mod members;
mod mover;
mod opening;
mod options;
mod problems;
mod router;

pub use database::Database;
pub use options::{Folder, Options};
pub use staticdb_engine::{Changes, Fill, Recovery, Status, Upload, ValueStream};
pub use staticdb_types::{DataType, Error, Label, Object};

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
