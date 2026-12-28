//! Objects that nobody needs any more. Every step is done by hand, on stores without threads.

mod steps;

pub(super) use steps::stopping;

use std::collections::BTreeSet;

use super::*;
use crate::clearing::IsNeeded;
use staticdb_files::OwnerId;
use staticdb_types::KeyId;

/// Which collections are gone, and from which number on. What comes after the braces of a key, up to
/// `/`, is its collection. Keys without one are always needed.
///
/// It does what a database does: it deletes a collection, tells it to all stores, and forgets it once
/// they all say that nothing of it is left.
#[derive(Debug, Clone, Default)]
pub(super) struct Gone {
    pub(super) number: ClearingNo,
    collections: BTreeMap<Key, ClearingNo>,
    /// A database does not know these any more. So if anything of them turned up again, it would stay
    /// for ever. No store may have any of it, whatever it says.
    forgotten: BTreeSet<Key>,
}

pub(super) fn collection_of(key: &[u8]) -> Option<&[u8]> {
    let start = key.iter().position(|byte| *byte == b'}')? + 1;
    let rest = &key[start..];
    rest.split(|byte| *byte == b'/').next()
}

impl Gone {
    /// From the next number on, this one is not needed.
    pub(super) fn delete(&mut self, collection: impl AsRef<[u8]>) {
        self.number.0 += 1;
        let key = Key::from(collection.as_ref());
        assert!(self.collections.insert(key, self.number).is_none());
    }

    pub(super) fn is_needed(&self, key: &[u8]) -> bool {
        self.is_needed_at(self.number, key)
    }

    fn is_needed_at(&self, number: ClearingNo, key: &[u8]) -> bool {
        let Some(collection) = collection_of(key) else {
            return true;
        };
        let gone = self.collections.get(collection);
        gone.is_none_or(|gone| *gone > number) && !self.forgotten.contains(collection)
    }

    /// What a store is told.
    pub(super) fn function(&self) -> IsNeeded {
        let now = self.clone();
        Arc::new(move |key| now.is_needed(key))
    }

    pub(super) fn tell(&self, opening: Opening) -> Opening {
        match self.number {
            ClearingNo(0) => opening,
            number => opening.clearing(number, self.function()),
        }
    }

    pub(super) fn tell_store(&self, store: &mut Store) {
        store.clear_out(self.number, self.function());
    }

    /// Forgets what all stores have cleared out, and gives how many collections that were.
    pub(super) fn forget(&mut self, cleared: ClearingNo) -> usize {
        let done = self.collections.extract_if(.., |_, gone| *gone <= cleared);
        let done: Vec<_> = done.map(|(collection, _)| collection).collect();
        let count = done.len();
        self.forgotten.extend(done);
        count
    }
}

/// How many objects there are that were not needed at this number, and large values that belong to no
/// object that was.
pub(super) fn unneeded(store: &Store, gone: &Gone, number: ClearingNo) -> usize {
    let (mut count, mut large) = (0, BTreeSet::new());
    for (key, owner) in everything(store.shared()) {
        match gone.is_needed_at(number, &key) {
            true => large.extend(owner.map(|owner| (store.hasher().id(&key).0, owner.0))),
            false => count += 1,
        }
    }
    let values = store.shared().large.read().unwrap();
    let is_unneeded = |(key, owner): &(KeyId, OwnerId)| !large.contains(&(key.0, owner.0));
    count + values.ids().filter(is_unneeded).count()
}

/// The most important check. It reads everything, and finds nothing that was not needed at the number
/// that the store says now, or that it has said before. Gives the higher one.
pub(super) fn check_cleared(store: &Store, gone: &Gone, before: ClearingNo) -> ClearingNo {
    let said = store.shared().cleared();
    assert!(said <= gone.number, "nobody has told it that number");
    let said = said.max(before);
    if gone.number != ClearingNo(0) {
        let left = unneeded(store, gone, said);
        assert_eq!(left, 0, "something is left that was not needed at {said:?}");
    }
    said
}
