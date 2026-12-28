//! Which collections there are.
//!
//! The list is saved in the `STORE` file of every disk, together with the list of stores (see
//! `members`). A collection can be used once every disk has it.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use staticdb_types::{Error, Problem};

/// What the keys of a collection are made of. That never changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keys {
    /// Just a key. It alone decides on which SSD the object is.
    Plain,
    /// A partition key and a key. All objects of a collection with the same partition key are on
    /// the same SSD, and a key only has to be unique among them.
    WithPartition,
}

/// Stands for a collection in every key. No other collection ever gets the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CollectionNo(pub u32);

/// What is known about a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub number: CollectionNo,
    pub keys: Keys,
    pub name: Arc<str>,
}

impl Entry {
    /// Whoever creates a collection that is there already has to want the same kind of keys.
    pub fn check_keys(&self, keys: Keys) -> Result<(), Error> {
        let problem = "there is a collection with this name and another kind of keys";
        match self.keys == keys {
            true => Ok(()),
            false => Err(Error::Invalid(problem)),
        }
    }
}

/// Whether this can be the name of a collection.
pub(crate) fn check_name(name: &str) -> Result<(), Problem> {
    if name.is_empty() || name.len() > u8::MAX.into() {
        return Err("the name of a collection needs 1 to 255 bytes");
    }
    if name.chars().any(char::is_control) {
        return Err("the name of a collection cannot have control characters");
    }
    Ok(())
}

/// The collections that can be used, by their names. Finding one never needs a disk.
#[derive(Debug, Default)]
pub(crate) struct Collections(RwLock<BTreeMap<Arc<str>, Entry>>);

impl Collections {
    /// Every disk has these now. None of those from before may be missing.
    pub fn set(&self, entries: &[Entry]) {
        let entries = entries.iter().cloned();
        let by_name = entries.map(|entry| (Arc::clone(&entry.name), entry));
        let by_name = by_name.collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = by_name;
    }

    fn by_name(&self) -> RwLockReadGuard<'_, BTreeMap<Arc<str>, Entry>> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn find(&self, name: &str) -> Option<Entry> {
        self.by_name().get(name).cloned()
    }

    /// All of them, sorted by name.
    pub fn all(&self) -> Vec<Entry> {
        self.by_name().values().cloned().collect()
    }
}
