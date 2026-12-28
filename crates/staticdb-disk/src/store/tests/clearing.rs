//! Objects that nobody needs any more. Every step is done by hand, on stores without threads.

mod steps;

pub(super) use steps::stopping;

use std::collections::BTreeSet;

use super::*;
use crate::clearing::IsNeeded;
use crate::clearing::Marks;
use crate::levels::Part;
use crate::table::Table;
use staticdb_files::OwnerId;
use staticdb_types::{Bound, KeyId};

/// Which collections are gone, and from which number on. What comes after the braces of a key, up to
/// `/`, is its collection. Keys without one are always needed.
///
/// It does what a database does: it deletes a collection, tells it to all stores, and forgets it once
/// they all say that nothing of it is left.
#[derive(Debug, Clone, Default)]
pub(super) struct Gone {
    pub(super) number: ClearingNo,
    collections: BTreeMap<Key, ClearingNo>,
    /// Nobody says any more that these are not needed. So if anything of them turned up again, it would
    /// stay for ever.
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
        let gone = collection_of(key).and_then(|collection| self.collections.get(collection));
        gone.is_none_or(|gone| *gone > number)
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

/// Reads everything that a store has anywhere: all tables, the memory tables, and copies that nobody
/// uses. Gives the keys of all objects and deletes, and the large value if it says that there is one.
fn everything(store: &Store) -> Vec<(Key, Option<OwnerId>)> {
    let shared = store.shared();
    let layers = shared.now().0;
    let mut file = shared.open_file().unwrap();
    let mut found = Vec::new();
    let owner = |stored: Option<&Stored>| match stored {
        Some(Stored::Large(pointer)) => Some(pointer.owner),
        _ => None,
    };
    let copies = lock(&shared.copies);
    let copies = copies.values().flat_map(|copy| &copy.table);
    let copies: Vec<_> = copies.map(whole).collect();
    for part in layers.tables.all().chain(&copies) {
        if part.table.is_damaged() {
            continue;
        }
        let objects = scan(shared, part, &mut file).into_iter();
        found.extend(objects.map(|(key, _, stored)| (key, owner(stored.as_ref()))));
    }
    let full = layers.full.iter().map(|full| &full.recent);
    for recent in full.chain([&layers.recent]) {
        let result = recent.memory.each_newest(|key, _, stored| {
            found.push((key.into(), owner(stored)));
            Ok::<_, ()>(())
        });
        result.unwrap();
    }
    found
}

/// All of a table.
fn whole(table: &Arc<Table>) -> Part {
    Part {
        table: Arc::clone(table),
        start: Bound::START,
        clean: CommitNo(0),
        marks: Marks::default(),
    }
}

/// How many objects there are that were not needed at this number, and large values that belong to no
/// object that was.
fn unneeded(store: &Store, gone: &Gone, number: ClearingNo) -> usize {
    let (mut count, mut large) = (0, BTreeSet::new());
    for (key, owner) in everything(store) {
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
        for (key, _) in everything(store) {
            let collection = collection_of(&key);
            let is_forgotten = collection.is_some_and(|name| gone.forgotten.contains(name));
            assert!(!is_forgotten, "{} is back", key.escape_ascii());
        }
    }
    said
}
