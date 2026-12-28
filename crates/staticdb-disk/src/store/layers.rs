//! Where the data of a store is, from the newest to the oldest, and which keys it has.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::changes::Changes;
use crate::handover::Handover;
use crate::levels::{Part, Tables};
use crate::memtable::Memtable;
use crate::stored::Stored;
use crate::wal::WalStart;
use staticdb_files::PlaceInfo;
use staticdb_joint::{JointNo, JointPart};
use staticdb_types::{CommitNo, HashRange, KeyHash, KeyHasher, KeyId, Ranges, Territory, Version};

use super::commits::Half;
use super::shared::lock;

/// Where the data is.
#[derive(Clone)]
pub(super) struct Layers {
    /// New changes go in here.
    pub(super) recent: Arc<Recent>,
    /// Full memory tables that are not saved as sorted tables yet, oldest first.
    pub(super) full: Vec<Arc<FullTable>>,
    pub(super) tables: Tables,
    /// Which keys the store has.
    pub(super) territory: Arc<Territory>,
    /// What only a missing store could tell.
    pub(super) doubt: Arc<Doubt>,
}

impl Layers {
    /// What the memory tables say about a key, up to this commit. See [`Memtable::get`].
    pub(super) fn in_memory(
        &self,
        hash: KeyHash,
        key: &[u8],
        limit: CommitNo,
    ) -> Option<Option<(Stored, Version)>> {
        let full = self.full.iter().rev().map(|full| &full.recent);
        let mut newest_first = std::iter::once(&self.recent).chain(full);
        newest_first.find_map(|recent| recent.memory.get(hash, key, limit))
    }

    /// Which keys the store has if the manifest says this, but does not know yet what is in
    /// the memory tables.
    pub(super) fn territory_after(&self, listed: &Territory) -> Territory {
        let mut territory = listed.clone();
        let full = self.full.iter().map(|full| &full.recent);
        for recent in full.chain([&self.recent]) {
            for step in &lock(&recent.extra).moves {
                step.apply(&mut territory);
            }
        }
        territory
    }
}

/// The commits of one WAL file: a memory table, and what else the manifest has to know
/// about them.
#[derive(Default)]
pub(super) struct Recent {
    pub(super) memory: Memtable,
    pub(super) extra: Mutex<Extra>,
}

#[derive(Default)]
pub(super) struct Extra {
    /// The keys whose large value changed.
    pub(super) large: LargeChanges,
    pub(super) moves: Vec<Move>,
    /// Tables that came from other stores.
    pub(super) taken: Vec<Part>,
    /// The last joint commit that is settled, for each opening.
    pub(super) settled: BTreeMap<u64, u64>,
    /// Those that do not count. There is no part if it is from before a crash.
    pub(super) given_up: Vec<(JointNo, Option<Arc<JointPart<Half>>>)>,
}

impl Extra {
    /// Everything up to this one is settled. They always come in order.
    pub(super) fn settle(&mut self, number: JointNo) {
        if number != JointNo::default() {
            self.settled.insert(number.opening, number.count);
        }
    }

    pub(super) fn last_settled(&self) -> JointNo {
        let last = self.settled.last_key_value();
        last.map_or_else(JointNo::default, |(&opening, &count)| JointNo {
            opening,
            count,
        })
    }
}

/// The new large value of a key, or `None` if it no longer has one.
pub(super) type LargeChanges = HashMap<KeyId, Option<(KeyHash, PlaceInfo)>>;

/// A range that went to another store, or came from one.
#[derive(Debug, Clone, Copy)]
pub(super) enum Move {
    Gave(HashRange, CommitNo),
    Took(HashRange),
}

impl Move {
    pub(super) fn apply(self, territory: &mut Territory) {
        let result = match self {
            Self::Gave(range, commit) => territory.give(range, commit),
            Self::Took(range) => territory.take(range),
        };
        result.expect("it was checked before");
    }
}

pub(super) struct FullTable {
    pub(super) recent: Arc<Recent>,
    /// The number of its WAL file.
    pub(super) file_no: u64,
    pub(super) last_commit: CommitNo,
    /// Where the WAL goes on after the commits in this table.
    pub(super) next_wal: WalStart,
    /// How large the WAL file of this table is.
    pub(super) wal_size: u64,
    /// All of its commits are settled. Only then can it be saved.
    pub(super) is_complete: AtomicBool,
}

impl FullTable {
    pub(super) fn is_complete(&self) -> bool {
        self.is_complete.load(Ordering::Acquire)
    }
}

/// What the manifest says.
#[derive(Clone)]
pub(super) struct Listed {
    /// The last commit that is in sorted tables.
    pub(super) last_commit: CommitNo,
    pub(super) territory: Arc<Territory>,
    /// The number of the last opening of the database, and the oldest one that can have joint
    /// commits that are not settled in all stores.
    pub(super) opening: u64,
    pub(super) oldest: u64,
}

/// Keys and ranges with a joint commit of which nobody knows whether it counts.
#[derive(Debug, Clone, Default)]
pub(super) struct Doubt {
    pub(super) keys: HashSet<KeyId>,
    pub(super) ranges: Ranges,
}

impl Doubt {
    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.ranges.is_empty()
    }

    pub(super) fn add(&mut self, changes: &Changes, hasher: &KeyHasher) {
        self.keys
            .extend(changes.iter().map(|(key, _)| hasher.id(key)));
        match changes.handover() {
            None => {}
            Some(Handover::Give(range)) => self.ranges.add(*range),
            Some(Handover::Take(taken)) => self.ranges.add(taken.range),
        }
    }
}
