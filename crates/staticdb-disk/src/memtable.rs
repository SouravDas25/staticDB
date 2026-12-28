//! Recent changes in memory, sorted the way they will be sorted on disk.

use std::borrow::Borrow;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use crate::stored::Stored;
use staticdb_types::{CommitNo, HashRange, Key, KeyHash, Version};

/// How many changes are added before readers get a turn.
const TURN: usize = 256;
/// About how much memory a change takes on top of its key, value and data type. A third of the
/// tree is empty, and each of its blocks of memory takes a few more bytes than it holds.
const CHANGE_MEMORY: usize = (size_of::<Place>() + size_of::<Option<Stored>>()) * 3 / 2 + 40;

/// Where a change is sorted: by hash, then key, then newest first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    hash: KeyHash,
    key: Key,
    commit_no: Reverse<CommitNo>,
}

/// The same with a key that belongs to somebody else. Looking for one does not copy the key.
type Target<'a> = (KeyHash, &'a [u8], Reverse<CommitNo>);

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

/// The newest change to each key, with the number of its commit. `None` means that the key
/// was deleted.
pub type Newest = BTreeMap<(KeyHash, Key), (CommitNo, Option<Stored>)>;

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
        let mut changes = changes.into_iter().peekable();
        while changes.peek().is_some() {
            let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
            for (hash, key, stored) in changes.by_ref().take(TURN) {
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
            .range::<dyn Sorted, _>((Bound::Included(from), Bound::Unbounded));
        let (place, stored) = changes.next()?;
        let with_version = |stored: &Stored| (stored.clone(), Version(place.commit_no.0));
        (place.hash == hash && *place.key == *key).then(|| stored.as_ref().map(with_version))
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

    /// Adds the newest change to each key in this range that is not newer than `limit`, unless
    /// there is a newer one already.
    pub fn newest_in(&self, range: HashRange, limit: CommitNo, newest: &mut Newest) {
        let from = Place {
            hash: range.first,
            key: Key::default(),
            commit_no: Reverse(limit),
        };
        let table = self.read();
        for (place, stored) in table.changes.range(from..) {
            if place.hash > range.last {
                break;
            }
            let commit_no = place.commit_no.0;
            if commit_no > limit {
                continue;
            }
            let entry = newest.entry((place.hash, place.key.clone()));
            let known = entry.or_insert_with(|| (commit_no, stored.clone()));
            if known.0 < commit_no {
                *known = (commit_no, stored.clone());
            }
        }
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
    use staticdb_types::testing::all_kinds_of_keys;
    use staticdb_types::{DataType, Object};

    fn object(text: &str) -> Option<Stored> {
        Some(Stored::Small(Object {
            data_type: DataType::Block,
            bytes: text.as_bytes().into(),
        }))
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
        assert_eq!((result, sorted), (Ok(()), keys));
    }
}
