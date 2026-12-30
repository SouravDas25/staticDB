//! The store of StaticDB: spreads a database over one or more folders, usually one on each SSD.
//!
//! It has the list of collections, turns the address of an object into a key, and knows which folder
//! has what. That is decided when a database is made, and never changes. Everything about a single
//! folder is in `staticdb-disk`, which only knows keys and bytes.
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
mod config;
mod database;
mod listing;
mod members;
mod opening;
mod options;
mod partitions;
mod placement;
mod problems;
mod router;

pub use address::{Address, OwnedPart, Part};
pub use changes::{Changes, Check};
pub use collection::Collection;
pub use collections::{Holds, KeyField, KeyType, Kind};
pub use config::Config;
pub use database::Database;
pub use listing::{List, Listed};
pub use options::{Folder, Options};
pub use staticdb_disk::{Fill, Recovery, Status, Upload, ValueStream};
pub use staticdb_types::{Error, Version};
