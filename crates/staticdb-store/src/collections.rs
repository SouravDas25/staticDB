//! Which collections there are.
//!
//! The list is saved in the `STORE` file of every disk, together with the list of stores (see
//! `members`). A collection can be used once every disk has it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// The list says that it may be deleted by now. Whoever has a [`Collection`](crate::Collection)
    /// only sees this if a folder is missing, see `members::List`.
    pub is_closing: bool,
    is_deleted: IsDeleted,
}

/// All copies of an entry have the same one. It is not in the file, so it makes no difference when two
/// entries are compared.
#[derive(Debug, Clone, Default)]
struct IsDeleted(Arc<AtomicBool>);

impl PartialEq for IsDeleted {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for IsDeleted {}

impl Entry {
    pub fn new(number: CollectionNo, keys: Keys, name: &str) -> Self {
        Self {
            number,
            keys,
            name: name.into(),
            is_closing: false,
            is_deleted: IsDeleted::default(),
        }
    }

    /// From now on, nobody can use it any more, whoever still has it.
    pub fn set_deleted(&self) {
        self.is_deleted.0.store(true, Ordering::Release);
    }

    pub fn check_exists(&self) -> Result<(), Error> {
        match self.is_deleted.0.load(Ordering::Acquire) {
            true => Err(Error::Invalid("the collection was deleted")),
            false => Ok(()),
        }
    }

    /// Whether a commit can change something in it.
    pub fn check_changes(&self) -> Result<(), Error> {
        self.check_exists()?;
        match self.is_closing {
            true => Err(Error::Unavailable),
            false => Ok(()),
        }
    }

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
    /// Every disk has these now.
    pub fn set(&self, entries: &[Entry]) {
        let entries = entries.iter().cloned();
        let by_name = entries.map(|entry| (Arc::clone(&entry.name), entry));
        let by_name = by_name.collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = by_name;
    }

    /// Whoever looks for it does not find it any more.
    pub fn remove(&self, name: &str) {
        let mut by_name = self.0.write().unwrap_or_else(PoisonError::into_inner);
        by_name.remove(name);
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
