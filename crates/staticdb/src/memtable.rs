//! Recent changes in memory, sorted the way they will be sorted on disk.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::{PoisonError, RwLock};

use crate::object::{CommitNo, Object};
use crate::shard::KeyHash;

/// How many changes are added before readers get a turn.
const TURN: usize = 256;

/// Where a change is sorted: by hash, then key, then newest first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    hash: KeyHash,
    key: Box<str>,
    commit_no: Reverse<CommitNo>,
}

/// Holds every change it was given, so that readers can ignore those that are newer
/// than what they are looking for.
#[derive(Debug, Default)]
pub(crate) struct Memtable {
    /// `None` means that the key was deleted.
    changes: RwLock<BTreeMap<Place, Option<Object>>>,
}

impl Memtable {
    /// Adds the changes of one commit.
    pub fn add(
        &self,
        commit_no: CommitNo,
        changes: impl IntoIterator<Item = (KeyHash, Box<str>, Option<Object>)>,
    ) {
        let mut changes = changes.into_iter().peekable();
        while changes.peek().is_some() {
            // A panic while this was locked can only have left whole changes behind.
            let mut table = self.changes.write().unwrap_or_else(PoisonError::into_inner);
            for (hash, key, object) in changes.by_ref().take(TURN) {
                let place = Place {
                    hash,
                    key,
                    commit_no: Reverse(commit_no),
                };
                table.insert(place, object);
            }
        }
    }

    /// The newest change to this key that is not newer than `limit`. It is `None` if
    /// there is none, and `Some(None)` if the key was deleted.
    pub fn get(&self, hash: KeyHash, key: &str, limit: CommitNo) -> Option<Option<Object>> {
        let from = Place {
            hash,
            key: key.into(),
            commit_no: Reverse(limit),
        };
        let table = self.changes.read().unwrap_or_else(PoisonError::into_inner);
        let (place, object) = table.range(from..).next()?;
        (place.hash == hash && *place.key == *key).then(|| object.clone())
    }

    /// Every key and its object as of `limit`.
    #[cfg(test)]
    pub fn objects(&self, limit: CommitNo) -> BTreeMap<String, Object> {
        let table = self.changes.read().unwrap();
        let mut newest = BTreeMap::new();
        for (place, object) in table.iter() {
            if place.commit_no.0 <= limit {
                newest.entry(place.key.to_string()).or_insert(object);
            }
        }
        newest
            .into_iter()
            .filter_map(|(key, object)| Some((key, object.clone()?)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::DataType;

    fn object(text: &str) -> Option<Object> {
        Some(Object {
            data_type: DataType::Block,
            bytes: text.as_bytes().into(),
        })
    }

    #[test]
    fn readers_see_the_past() {
        let table = Memtable::default();
        let hash = KeyHash(5);
        table.add(CommitNo(2), [(hash, "a".into(), object("old"))]);
        table.add(CommitNo(4), [(hash, "a".into(), None)]);
        table.add(CommitNo(6), [(hash, "a".into(), object("new"))]);

        for (limit, expected) in [
            (1, None),
            (2, Some(object("old"))),
            (3, Some(object("old"))),
            (4, Some(None)),
            (5, Some(None)),
            (6, Some(object("new"))),
            (9, Some(object("new"))),
        ] {
            assert_eq!(table.get(hash, "a", CommitNo(limit)), expected, "{limit}");
        }
    }

    #[test]
    fn keys_with_the_same_hash_stay_apart() {
        let table = Memtable::default();
        let hash = KeyHash(5);
        let changes = ["a", "ab", "c"].map(|key| (hash, key.into(), object(key)));
        table.add(CommitNo(1), changes);
        let get = |hash, key| table.get(hash, key, CommitNo(1));
        for key in ["a", "ab", "c"] {
            assert_eq!(get(hash, key), Some(object(key)));
        }
        assert_eq!(get(hash, ""), None);
        assert_eq!(get(hash, "b"), None);
        assert_eq!(get(hash, "d"), None);
        assert_eq!(get(KeyHash(4), "a"), None);
    }
}
