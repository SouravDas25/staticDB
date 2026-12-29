//! Everything on one disk of StaticDB.
//!
//! A [`Store`] saves commits in its log, keeps the newest changes in memory, and saves them as
//! sorted tables, which are merged in the background. A cache keeps other objects in memory too,
//! as far as there is room. Large values have slots of their own.
//!
//! It gets keys and values, and knows nothing about other stores. Whoever uses several of them
//! decides which one has a key. Objects that nobody needs any more are removed in the background,
//! see [`Store::clear_out`]. No file format is visible from outside.
//!
//! Only `staticdb` is meant for programs. This crate can change at any time.

#![allow(
    missing_docs,
    reason = "only other crates of StaticDB use it, and most names say enough"
)]

/// With the allocator of Windows, tests with many threads mostly wait for each other. This
/// one makes them about eight times faster.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod buffers;
mod cache;
mod changes;
mod clearing;
mod compaction;
mod entries;
mod large;
mod levels;
mod manifest;
mod memtable;
mod queue;
mod space;
mod store;
mod stored;
mod stream;
mod table;
mod wal;
mod worker;

pub use buffers::BufferPool;
pub use changes::{Changes, Upload};
pub use clearing::IsNeeded;
pub use queue::QueuePlace;
pub use space::Fill;
pub use store::{Checks, Looked, Opening, Settings, Store as OpenStore, Tried, create};
pub use store::{ListLimits, ListPart, ListedValue, Listing};
pub use stream::ValueStream;
pub use wal::Recovery;
pub use worker::{Status, Store};

/// What the tests of other crates need to look inside, or to do single steps by hand.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    pub use crate::changes::Change;
    pub use crate::compaction::Limits;
    pub use crate::space::Reserve;
    pub use crate::store::testing::*;
    pub use crate::store::{Answer, Shared, Value};

    /// What all threads of this store use.
    pub const fn shared(store: &crate::Store) -> &std::sync::Arc<Shared> {
        store.shared()
    }
}
