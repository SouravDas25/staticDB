//! The logic of a store: opening, recovery, commits and reads.
//!
//! A commit is first saved in the WAL, and right after that shown to readers.
//!
//! New changes are in a memory table. When it is full, a new one is started, and the full
//! one is saved as a sorted table. Sorted tables are merged into levels in the background.
//! A read looks through all of them, newest first. What was read or saved lately is also in a
//! cache, so that most reads do not need the disk.
//!
//! Large values are written to a place of their own before the commit. The store knows the
//! current one of every key, so its room is free again as soon as a commit replaces it.
//!
//! This is plain code without threads or queues, so tests can run it step by step.
//! See `worker` for the part that programs use.

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

mod checks;
mod clearing;
mod commits;
mod layers;
mod listing;
mod opening;
mod shared;

use crate::compaction::Limits;
use crate::space::Reserve;
use crate::stored::MOST_SMALL;

pub use checks::{Checks, LookUp, Looked, Tried};
pub use commits::{Store, Waiting};
pub use listing::{ListLimits, ListPart, ListedValue, Listing};
pub use opening::{Opening, create};
pub use shared::{Answer, Done, Shared, Value};

/// Sizes that tests make small.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// A memory table is full when it takes this many bytes.
    pub memory_table: usize,
    /// The most memory for objects that are in sorted tables. With 0, none are kept. Memory tables
    /// do not count.
    pub cache: usize,
    /// The most memory for the indexes and filters of sorted tables.
    pub heads: usize,
    /// The fewest bytes that the page file grows by at once.
    pub growth: u64,
    /// A manifest smaller than this is not written again.
    pub manifest: u64,
    /// When and how much to merge.
    pub merging: Limits,
    /// How long the parts of a list are.
    pub list: ListLimits,
    /// Larger values get a place of their own.
    pub most_small: usize,
    /// An upload starts a flush whenever this many bytes have been written since the last one, so
    /// that the operating system never holds much that is not on the disk yet.
    pub most_unflushed: u64,
    /// How much space is kept free.
    pub reserve: Reserve,
}

impl Settings {
    pub const NORMAL: Self = Self {
        memory_table: 128 << 20,
        cache: 256 << 20,
        heads: 512 << 20,
        growth: 64 << 20,
        manifest: 1 << 20,
        merging: Limits::NORMAL,
        list: ListLimits {
            objects: 1000,
            bytes: 256 << 10,
            read: 8 << 20,
        },
        most_small: MOST_SMALL,
        most_unflushed: 64 << 20,
        reserve: Reserve::NORMAL,
    };
}
