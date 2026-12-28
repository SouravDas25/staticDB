//! The store of StaticDB: spreads a database over one or more folders, usually one on each SSD.
//!
//! It has the list of collections, turns the address of an object into a key, decides which folder
//! gets what, and moves data between them. Everything about a single one is in `staticdb-disk`, which
//! only knows keys and bytes.
//!
//! Only `staticdb` is meant for programs. This crate can change at any time.

/// With the allocator of Windows, tests with many threads mostly wait for each other. This
/// one makes them about eight times faster.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod address;
mod changes;
mod collection;
mod collections;
mod database;
mod members;
mod mover;
mod opening;
mod options;
mod partitions;
mod placement;
mod problems;
mod router;

pub use address::Address;
pub use changes::Changes;
pub use collection::Collection;
pub use collections::Keys;
pub use database::Database;
pub use options::{Folder, Options};
pub use staticdb_disk::{Fill, Recovery, Status, Upload, ValueStream};
pub use staticdb_types::{DataType, Error, Label, Object};
