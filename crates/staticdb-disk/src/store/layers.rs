//! Where the data of a store is, from the newest to the oldest.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::large::LargeChanges;
use crate::levels::Tables;
use crate::memtable::Memtable;
use crate::stored::Stored;
use crate::wal::WalStart;
use staticdb_types::{ClearingNo, CommitNo, KeyHash, Version};

/// Where the data is.
#[derive(Clone)]
pub(super) struct Layers {
    /// New changes go in here.
    pub(super) recent: Arc<Recent>,
    /// Full memory tables that are not saved as sorted tables yet, oldest first.
    pub(super) full: Vec<Arc<FullTable>>,
    pub(super) tables: Tables,
    /// The last commit that is in sorted tables.
    pub(super) last_sorted: CommitNo,
}

impl Layers {
    /// What the memory tables say about a key, up to this commit. See [`Memtable::get`].
    pub(super) fn in_memory(
        &self,
        hash: KeyHash,
        key: &[u8],
        limit: CommitNo,
    ) -> Option<Option<(Stored, Version)>> {
        self.memory()
            .find_map(|recent| recent.memory.get(hash, key, limit))
    }

    /// All memory tables, newest first.
    pub(super) fn memory(&self) -> impl Iterator<Item = &Arc<Recent>> {
        let full = self.full.iter().rev().map(|full| &full.recent);
        std::iter::once(&self.recent).chain(full)
    }
}

/// The commits of one WAL file: a memory table, and what else the manifest has to know
/// about them.
#[derive(Default)]
pub(super) struct Recent {
    pub(super) memory: Memtable,
    /// The keys whose large value changed.
    pub(super) large: Mutex<LargeChanges>,
    /// The [`ClearingNo`] up to which nothing unneeded is in memory here.
    cleared: AtomicU64,
}

impl Recent {
    pub(super) fn new(memory: Memtable, large: LargeChanges, cleared: ClearingNo) -> Self {
        Self {
            memory,
            large: Mutex::new(large),
            cleared: AtomicU64::new(cleared.0),
        }
    }

    pub(super) fn cleared(&self) -> ClearingNo {
        ClearingNo(self.cleared.load(Ordering::Acquire))
    }

    /// Nothing is in it yet, and nothing will be that is not needed at this number.
    pub(super) fn set_cleared(&self, number: ClearingNo) {
        self.cleared.store(number.0, Ordering::Release);
    }
}

pub(super) struct FullTable {
    pub(super) recent: Arc<Recent>,
    pub(super) last_commit: CommitNo,
    /// Where the WAL goes on after the commits in this table.
    pub(super) next_wal: WalStart,
    /// How large the WAL file of this table is.
    pub(super) wal_size: u64,
}
