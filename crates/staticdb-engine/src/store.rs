//! The logic of a store: opening, recovery, commits and reads.
//!
//! A commit is first saved in the WAL. Then it waits until it can be shown to readers. For most
//! commits, that is right away. A joint commit first has to be saved by other stores too, and
//! whatever comes after it waits as well, so that readers see all commits in order.
//!
//! New changes are in a memory table. When it is full, a new one is started, and the full
//! one is saved as a sorted table. Sorted tables are merged into levels in the background.
//! A read looks through all of them, newest first.
//!
//! Large values are written to slots of their own before the commit. The store knows the
//! current one of every key, so its slots are free again as soon as a commit replaces it.
//!
//! This is plain code without threads or queues, so tests can run it step by step.
//! See `worker` for the part that programs use.

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

mod commits;
mod layers;
mod opening;
mod scan;
mod shared;

use crate::compaction::Limits;
pub use crate::large::Flushed;
use crate::space::Reserve;
use crate::stored::MOST_SMALL;

pub use commits::{Store, Ticket, Waiting};
pub use opening::{Opening, create};
pub use shared::{Answer, Found, Shared, Value};

/// Sizes that tests make small.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// A memory table is full when it takes this many bytes.
    pub memory_table: usize,
    /// The most memory for the indexes and filters of sorted tables.
    pub heads: usize,
    /// The fewest slots that the page file grows by at once.
    pub growth: u32,
    /// A manifest smaller than this is not written again.
    pub manifest: u64,
    /// When and how much to merge.
    pub merging: Limits,
    /// Larger values get slots of their own.
    pub most_small: usize,
    /// How much space is kept free.
    pub reserve: Reserve,
}

impl Settings {
    pub const NORMAL: Self = Self {
        memory_table: 128 << 20,
        heads: 512 << 20,
        growth: 1 << 10, // 64 MiB
        manifest: 1 << 20,
        merging: Limits::NORMAL,
        most_small: MOST_SMALL,
        reserve: Reserve::NORMAL,
    };
}
