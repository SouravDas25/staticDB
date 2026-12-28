//! Objects that are in sorted tables, so that reading them again does not need the disk.
//!
//! Together with the memory tables, this is the memory of a store. What is in here can go at any
//! time. New objects start as not used, and a read marks them as used. When there is too little
//! room, a hand goes round over all objects. It removes those that are not used, and takes the
//! mark off the others. So reading or writing many objects once does not push out those that are
//! read often.
//!
//! **An old object must never get in here after a newer one.** While a slow read is on its way, a
//! newer version can be saved as a sorted table and leave the memory tables. Then nothing else
//! would hide the old one. That is why the order matters:
//!
//! 1. A read notes the [`Moment`] before it takes the layers. What it finds is kept only if it is
//!    still the same moment.
//! 2. When a memory table is saved, [`Cache::change`] starts a new moment first. Then each of its
//!    keys is set in here. Only after that does the memory table leave the layers.
//!
//! A read from before the new moment keeps nothing after it, and what it kept earlier is replaced.
//! A later read finds the new version in the memory table, or in the sorted table that follows it.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::stored::Stored;
use staticdb_types::{CommitNo, HashedKey, Key, Version};

/// Each part has a lock of its own, so that readers rarely wait for each other.
const PARTS: usize = 64;
/// A small cache has fewer parts. Otherwise most objects would be too large for theirs.
const SMALLEST_PART: usize = 1 << 20;

/// About how much memory an object takes on top of its key, value and data type: its entry with
/// the room that is left for more of them, its place in the map, which is half empty, and what
/// the allocator needs for its two blocks of memory.
const ENTRY_MEMORY: usize = size_of::<Entry>() * 9 / 8 + 2 * size_of::<(u64, usize)>() + 40;

pub struct Cache {
    /// There are none if nothing is kept.
    parts: Box<[Mutex<Part>]>,
    /// How many bytes each part may have.
    limit: usize,
    /// How many times something has changed.
    changes: AtomicU64,
}

/// Lasts until the next change of what the sorted tables have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment(u64);

/// Changes what is in the cache. A new moment has started already.
pub struct Changing<'a>(&'a Cache);

#[derive(Default)]
struct Part {
    entries: Vec<Entry>,
    /// Where the entry with this hash is. If two keys have the same one, only the last is here.
    places: HashMap<u64, usize, BuildHasherDefault<AlreadyHashed>>,
    /// The next entry that may have to go.
    hand: usize,
    size: usize,
}

struct Entry {
    key: Key,
    whole: u64,
    commit_no: CommitNo,
    stored: Stored,
    is_used: bool,
}

impl Entry {
    fn new(key: &HashedKey<'_>, commit_no: CommitNo, stored: &Stored) -> Self {
        Self {
            key: key.key.into(),
            whole: key.whole,
            commit_no,
            stored: stored.clone(),
            is_used: false,
        }
    }

    fn size(&self) -> usize {
        ENTRY_MEMORY + self.key.len() + self.stored.memory()
    }
}

/// Takes the hash of a key as it is.
#[derive(Default)]
struct AlreadyHashed(u64);

impl Hasher for AlreadyHashed {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, _: &[u8]) {
        unreachable!("only hashes are looked up");
    }

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
}

impl Cache {
    /// A cache that takes about this many bytes at most. With 0, it keeps nothing.
    pub fn new(limit: usize) -> Self {
        let count = match limit {
            0 => 0,
            _ => (limit / SMALLEST_PART).clamp(1, PARTS),
        };
        Self {
            parts: (0..count).map(|_| Mutex::default()).collect(),
            limit: limit.checked_div(count).unwrap_or(0),
            changes: AtomicU64::new(0),
        }
    }

    /// Whether nothing is ever kept.
    pub const fn is_off(&self) -> bool {
        self.parts.is_empty()
    }

    pub fn now(&self) -> Moment {
        Moment(self.changes.load(Ordering::Acquire))
    }

    fn part(&self, whole: u64) -> Option<MutexGuard<'_, Part>> {
        // The map in a part goes by the lowest and the highest bits, so they have to differ there.
        let at = (whole >> 48).checked_rem(self.parts.len() as u64)?;
        Some(lock(&self.parts[usize::try_from(at).ok()?]))
    }

    /// The object of this key, unless it is not here or newer than this commit.
    pub fn get(&self, key: &HashedKey<'_>, limit: CommitNo) -> Option<(Stored, Version)> {
        let mut part = self.part(key.whole)?;
        let at = part.find(key)?;
        let entry = &mut part.entries[at];
        if entry.commit_no > limit {
            return None;
        }
        entry.is_used = true;
        Some((entry.stored.clone(), Version(entry.commit_no)))
    }

    /// Keeps what a read has found in the sorted tables, if it is still the moment from before the
    /// read took them.
    pub fn keep(&self, key: &HashedKey<'_>, commit_no: CommitNo, stored: &Stored, since: Moment) {
        let Some(mut part) = self.part(key.whole) else {
            return;
        };
        // It has to be checked while this is locked. Whoever changes this key now comes later, and
        // replaces it.
        if self.now() == since {
            part.set(Entry::new(key, commit_no, stored), self.limit);
        }
    }

    /// Starts a new moment. It has to come before the sorted tables get something new for keys
    /// that can be in here.
    pub fn change(&self) -> Changing<'_> {
        self.changes.fetch_add(1, Ordering::AcqRel);
        Changing(self)
    }

    /// Every object that is in here.
    #[cfg(any(test, feature = "testing"))]
    pub fn objects(&self) -> Vec<(Key, CommitNo, Stored)> {
        let mut all = Vec::new();
        for part in &self.parts {
            let part = lock(part);
            let objects = part.entries.iter();
            all.extend(objects.map(|entry| {
                let stored = entry.stored.clone();
                (entry.key.clone(), entry.commit_no, stored)
            }));
        }
        all
    }
}

impl Changing<'_> {
    /// Sets the newest version of a key. `None` means that it was deleted.
    pub fn set(&self, key: &HashedKey<'_>, commit_no: CommitNo, stored: Option<&Stored>) {
        let Some(mut part) = self.0.part(key.whole) else {
            return;
        };
        match stored {
            Some(stored) => part.set(Entry::new(key, commit_no, stored), self.0.limit),
            None => {
                if let Some(at) = part.find(key) {
                    part.remove(at);
                }
            }
        }
    }

    /// Removes all keys for which this is not true. Only one part is locked at a time.
    pub fn retain(&self, is_wanted: impl Fn(&[u8]) -> bool) {
        for part in &self.0.parts {
            let mut part = lock(part);
            let mut at = 0;
            while let Some(entry) = part.entries.get(at) {
                if is_wanted(&entry.key) {
                    at += 1;
                } else {
                    part.remove(at);
                }
            }
        }
    }
}

impl Part {
    fn find(&self, key: &HashedKey<'_>) -> Option<usize> {
        let at = *self.places.get(&key.whole)?;
        (*self.entries[at].key == *key.key).then_some(at)
    }

    /// Adds an object, or replaces the one that has the same hash. If it is too large, only the
    /// old one goes.
    fn set(&mut self, mut entry: Entry, limit: usize) {
        if let Some(&at) = self.places.get(&entry.whole) {
            let before = self.remove(at);
            if before.key == entry.key {
                debug_assert!(
                    before.commit_no <= entry.commit_no,
                    "an old object came back"
                );
                entry.is_used = before.is_used;
            }
        }
        let size = entry.size();
        if size > limit {
            return;
        }
        while self.size + size > limit {
            self.make_room();
        }
        if self.entries.len() == self.entries.capacity() {
            // Doubling it would leave too much of it empty.
            self.entries.reserve_exact(self.entries.len() / 8 + 1);
        }
        self.size += size;
        self.places.insert(entry.whole, self.entries.len());
        self.entries.push(entry);
    }

    /// Goes on to the next entry, and removes it if it was not used since the last time.
    fn make_room(&mut self) {
        if self.hand >= self.entries.len() {
            self.hand = 0;
        }
        let entry = &mut self.entries[self.hand];
        if entry.is_used {
            entry.is_used = false;
        } else {
            // The newest entry takes its place, so the hand comes to that one last.
            self.remove(self.hand);
        }
        self.hand += 1;
    }

    /// The last entry takes the place of the one that is removed.
    fn remove(&mut self, at: usize) -> Entry {
        let entry = self.entries.swap_remove(at);
        self.places.remove(&entry.whole);
        if let Some(moved) = self.entries.get(at) {
            self.places.insert(moved.whole, at);
        }
        self.size -= entry.size();
        // Many small objects can have made room for a few large ones.
        if self.entries.len() < self.entries.capacity() / 4 {
            self.entries.shrink_to(self.entries.len() * 2);
            self.places.shrink_to(self.entries.len() * 2);
        }
        entry
    }
}

/// Nothing in this module panics while it holds a lock.
fn lock(part: &Mutex<Part>) -> MutexGuard<'_, Part> {
    part.lock().unwrap_or_else(PoisonError::into_inner)
}
