//! Recent changes in memory, sorted the way they will be sorted on disk.

use std::borrow::Borrow;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Bound::{Included, Unbounded};
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use crate::stored::Stored;
use staticdb_types::{Bound, CommitNo, Key, KeyHash, Version};

/// How many changes are added before readers get a turn.
const TURN: usize = 256;
/// About how much memory a change takes on top of its key and value. A third of the tree is empty,
/// and each of its blocks of memory takes a few more bytes than it holds.
const CHANGE_MEMORY: usize = (size_of::<Place>() + size_of::<Option<Stored>>()) * 3 / 2 + 40;

/// Where a change is sorted: by hash, then key, then newest first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub hash: KeyHash,
    pub key: Key,
    pub commit_no: Reverse<CommitNo>,
}

/// The same with a key that belongs to somebody else. Looking for one does not copy the key.
pub type Target<'a> = (KeyHash, &'a [u8], Reverse<CommitNo>);

/// Whatever says where a change is sorted. A map can only look for something that its own keys can
/// be borrowed as.
trait Sorted {
    fn target(&self) -> Target<'_>;
}

impl Sorted for Place {
    fn target(&self) -> Target<'_> {
        (self.hash, &self.key, self.commit_no)
    }
}

impl Sorted for Target<'_> {
    fn target(&self) -> Target<'_> {
        *self
    }
}

impl<'a> Borrow<dyn Sorted + 'a> for Place {
    fn borrow(&self) -> &(dyn Sorted + 'a) {
        self
    }
}

impl PartialEq for dyn Sorted + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.target() == other.target()
    }
}

impl Eq for dyn Sorted + '_ {}

impl PartialOrd for dyn Sorted + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn Sorted + '_ {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.target().cmp(&other.target())
    }
}

/// Holds every change it was given, so that readers can ignore those that are newer
/// than what they are looking for.
#[derive(Debug, Default)]
pub struct Memtable {
    table: RwLock<Table>,
}

#[derive(Debug, Default)]
struct Table {
    /// `None` means that the key was deleted.
    changes: BTreeMap<Place, Option<Stored>>,
    memory: usize,
    deletes: usize,
}

impl Memtable {
    fn read(&self) -> RwLockReadGuard<'_, Table> {
        // A panic while this was locked can only have left whole changes behind.
        self.table.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds the changes of one commit.
    pub fn add(
        &self,
        commit_no: CommitNo,
        changes: impl IntoIterator<Item = (KeyHash, Key, Option<Stored>)>,
    ) {
        let mut changes = changes.into_iter();
        loop {
            // The iterator hashes and copies the keys. Readers do not wait for that, and it gives them the
            // time to get their turn. If this was locked again at once, they would hardly ever get one.
            let turn: Vec<_> = changes.by_ref().take(TURN).collect();
            if turn.is_empty() {
                break;
            }
            let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
            for (hash, key, stored) in turn {
                let size = stored.as_ref().map_or(0, Stored::memory);
                table.memory += CHANGE_MEMORY + key.len() + size;
                table.deletes += usize::from(stored.is_none());
                let place = Place {
                    hash,
                    key,
                    commit_no: Reverse(commit_no),
                };
                table.changes.insert(place, stored);
            }
        }
    }

    /// The newest change to this key that is not newer than `limit`. It is `None` if
    /// there is none, and `Some(None)` if the key was deleted.
    pub fn get(
        &self,
        hash: KeyHash,
        key: &[u8],
        limit: CommitNo,
    ) -> Option<Option<(Stored, Version)>> {
        let from: Target<'_> = (hash, key, Reverse(limit));
        let from: &dyn Sorted = &from;
        let table = self.read();
        let mut changes = table
            .changes
            .range::<dyn Sorted, _>((Included(from), Unbounded));
        let (place, stored) = changes.next()?;
        let with_version = |stored: &Stored| (stored.clone(), Version(place.commit_no.0));
        (place.hash == hash && *place.key == *key).then(|| stored.as_ref().map(with_version))
    }

    /// The next keys from `start` on, each with its newest change that is not newer than `limit`. It gives
    /// `count` of them, or fewer if there are no more.
    pub fn newest_from(
        &self,
        start: &Bound,
        limit: CommitNo,
        count: usize,
    ) -> Vec<(Place, Option<Stored>)> {
        let table = self.read();
        let from = |hash: KeyHash, key: &[u8], commit_no: CommitNo| {
            let from: Target<'_> = (hash, key, Reverse(commit_no));
            let from: &dyn Sorted = &from;
            let mut changes = table
                .changes
                .range::<dyn Sorted, _>((Included(from), Unbounded));
            changes.next()
        };
        let mut found = Vec::with_capacity(count);
        let key = start.key.as_deref().unwrap_or_default();
        let mut next = from(start.hash, key, CommitNo(u64::MAX));
        // One key can have very many changes. So it looks for the next one that counts, instead of going
        // through all of them while commits wait.
        while found.len() < count
            && let Some((place, stored)) = next
        {
            let is_too_new = place.commit_no.0 > limit;
            if !is_too_new {
                found.push((place.clone(), stored.clone()));
            }
            // The first commit is 1, so with 0 it comes after all changes to this key.
            let commit_no = if is_too_new { limit } else { CommitNo(0) };
            next = from(place.hash, &place.key, commit_no);
        }
        found
    }

    /// Passes on the newest change to each key, in order.
    pub fn each_newest<E>(
        &self,
        mut use_change: impl FnMut(&[u8], CommitNo, Option<&Stored>) -> Result<(), E>,
    ) -> Result<(), E> {
        let table = self.read();
        let mut last: Option<&Place> = None;
        for (place, stored) in &table.changes {
            // Older changes to a key come after its newest one.
            if last.is_none_or(|last| (last.hash, &last.key) != (place.hash, &place.key)) {
                use_change(&place.key, place.commit_no.0, stored.as_ref())?;
            }
            last = Some(place);
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.read().changes.is_empty()
    }

    /// About how many bytes of memory it takes.
    pub fn memory(&self) -> usize {
        self.read().memory
    }

    /// How many of the changes are deletes.
    pub fn deletes(&self) -> usize {
        self.read().deletes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::{Random, all_kinds_of_keys, odd_key};

    fn object(text: &str) -> Option<Stored> {
        Some(Stored::Small(text.as_bytes().into()))
    }

    /// An object that was saved by this commit.
    fn saved(text: &str, commit: u64) -> Option<(Stored, Version)> {
        object(text).map(|stored| (stored, Version(CommitNo(commit))))
    }

    #[test]
    fn readers_see_the_past() {
        let table = Memtable::default();
        let hash = KeyHash(5);
        table.add(CommitNo(2), [(hash, (*b"a").into(), object("old"))]);
        table.add(CommitNo(4), [(hash, (*b"a").into(), None)]);
        table.add(CommitNo(6), [(hash, (*b"a").into(), object("new"))]);

        for (limit, expected) in [
            (1, None),
            (2, Some(saved("old", 2))),
            (3, Some(saved("old", 2))),
            (4, Some(None)),
            (5, Some(None)),
            (6, Some(saved("new", 6))),
            (9, Some(saved("new", 6))),
        ] {
            assert_eq!(table.get(hash, b"a", CommitNo(limit)), expected, "{limit}");
        }
    }

    /// From every place on, up to every commit, and with every number of keys at once. The model has all
    /// changes to each key.
    #[test]
    fn the_next_keys_are_found_from_anywhere_on() {
        for seed in 0..100 {
            let mut random = Random(seed);
            let table = Memtable::default();
            let mut model = BTreeMap::<(KeyHash, Key), Vec<(CommitNo, Option<Stored>)>>::new();
            let last = 1 + random.below(30) as u64;
            for commit_no in (1..=last).map(CommitNo) {
                // One of them has most of the changes. Many are the start of another one.
                let number = [7, random.below(20)][random.below(2)];
                let (hash, key) = (KeyHash(number as u64 % 3 * 2), odd_key(number));
                let stored = object(&commit_no.0.to_string()).filter(|_| !random.chance(30));
                table.add(commit_no, [(hash, key.clone(), stored.clone())]);
                let changes = model.entry((hash, key)).or_default();
                changes.push((commit_no, stored));
            }
            let mut starts = vec![Bound::START];
            for hash in (0..=6).map(KeyHash) {
                starts.push(Bound { hash, key: None });
                for key in (0..20).map(odd_key) {
                    let after = [&key[..], b"\0"].concat();
                    starts.extend([key, after].map(|key| Bound {
                        hash,
                        key: Some(key),
                    }));
                }
            }
            for limit in (0..=last).map(CommitNo) {
                for start in &starts {
                    let keys = model.iter();
                    let keys = keys.filter(|((hash, key), _)| start.is_before(*hash, key));
                    let newest = keys.filter_map(|((hash, key), changes)| {
                        let mut changes = changes.iter().rev();
                        let (commit_no, stored) = changes.find(|(number, _)| *number <= limit)?;
                        let place = Place {
                            hash: *hash,
                            key: key.clone(),
                            commit_no: Reverse(*commit_no),
                        };
                        Some((place, stored.clone()))
                    });
                    let mut expected: Vec<_> = newest.collect();
                    let count = random.below(expected.len() + 2);
                    expected.truncate(count);
                    assert_eq!(table.newest_from(start, limit, count), expected, "{seed}");
                }
            }
        }
    }

    #[test]
    fn only_the_newest_changes_are_passed_on() {
        let table = Memtable::default();
        assert!(table.is_empty());
        let (one, two) = (KeyHash(1), KeyHash(2));
        table.add(CommitNo(1), [(two, (*b"a").into(), object("old"))]);
        table.add(CommitNo(2), [(one, (*b"b").into(), object("b"))]);
        table.add(CommitNo(3), [(two, (*b"a").into(), None)]);
        table.add(CommitNo(4), [(one, (*b"a").into(), object("other"))]);
        table.add(CommitNo(5), [(two, (*b"ab").into(), object("ab"))]);

        let mut found = Vec::new();
        let result: Result<(), ()> = table.each_newest(|key, commit_no, object| {
            found.push((Key::from(key), commit_no.0, object.cloned()));
            Ok(())
        });
        assert_eq!(result, Ok(()));
        let expected = [
            (&b"a"[..], 4, object("other")),
            (b"b", 2, object("b")),
            (b"a", 3, None),
            (b"ab", 5, object("ab")),
        ];
        assert_eq!(
            found,
            expected.map(|(key, no, object)| (Key::from(key), no, object))
        );
        assert_eq!(table.each_newest(|_, _, _| Err(1)), Err(1));
    }

    #[test]
    fn keys_with_the_same_hash_stay_apart() {
        let table = Memtable::default();
        let hash = KeyHash(5);
        let changes = ["a", "ab", "c"].map(|key| (hash, key.as_bytes().into(), object(key)));
        table.add(CommitNo(1), changes);
        let get = |hash, key: &str| table.get(hash, key.as_bytes(), CommitNo(1));
        for key in ["a", "ab", "c"] {
            assert_eq!(get(hash, key), Some(saved(key, 1)));
        }
        assert_eq!(get(hash, ""), None);
        assert_eq!(get(hash, "b"), None);
        assert_eq!(get(hash, "d"), None);
        assert_eq!(get(KeyHash(4), "a"), None);
    }

    /// All of them have the same hash, so only their bytes tell them apart.
    #[test]
    fn any_bytes_can_be_a_key() {
        let table = Memtable::default();
        let hash = KeyHash(5);
        let keys = all_kinds_of_keys();
        let value = |number: usize| object(&number.to_string());
        for (number, key) in keys.iter().enumerate().rev() {
            table.add(CommitNo(1), [(hash, key[..].into(), value(number))]);
        }
        for (number, key) in keys.iter().enumerate() {
            let expected = saved(&number.to_string(), 1);
            assert_eq!(table.get(hash, key, CommitNo(1)), Some(expected));
            let missing = [key, &b"?"[..]].concat();
            assert_eq!(table.get(hash, &missing, CommitNo(1)), None);
        }
        let mut sorted = Vec::with_capacity(keys.len());
        let result: Result<(), ()> = table.each_newest(|key, _, _| {
            sorted.push(Key::from(key));
            Ok(())
        });
        assert_eq!((result, &sorted), (Ok(()), &keys));
        let start = Bound { hash, key: None };
        let all = table.newest_from(&start, CommitNo(1), keys.len() + 1);
        assert!(all.iter().map(|(place, _)| &place.key).eq(&keys));
    }
}
