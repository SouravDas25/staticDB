//! The changes of a commit, as programs make them.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use crate::address::{Address, partition_key};
use crate::collection::Collection;
use crate::collections::{CollectionNo, Entry};
use crate::router::Router;
use staticdb_disk::{Checks, Upload};
use staticdb_types::{Error, Key, Version};

/// Changes that are saved together or not at all, with checks if they are based on something.
///
/// They can be in several collections, but all of them have to have the same partition key. So they
/// are on the same SSD, and one flush saves them. In a collection without partition keys, the ID
/// itself counts as one.
///
/// Each object can be changed only once. The second change would be based on what is saved, and not on
/// the first one, so one of them would get lost. A check comes before the change, or together with it.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    /// What all of them have in common. There is nothing yet as long as there are no changes.
    common: Option<Common>,
    /// The disk only sees bytes.
    changes: staticdb_disk::Changes,
    checks: Checks,
}

/// What has to be true of an object right before a change of it is saved.
#[derive(Debug, Clone, Copy)]
pub enum Check {
    /// It can be anything, or not be there at all.
    Nothing,
    /// See [`Changes::check_new`].
    IsNew,
    /// See [`Changes::check`].
    Is(Version),
}

/// What a database has to know about a commit. The disk does not need it.
#[derive(Debug, Clone)]
pub(crate) struct Common {
    /// The database of the collections. If they are from several, it is none that exists.
    database: Weak<Router>,
    pub partition_key: Key,
    /// All in which something is changed or checked.
    pub collections: BTreeMap<CollectionNo, Entry>,
}

impl Changes {
    /// No changes yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces an object. Values over 255 KB are written to the disk on their own before
    /// the commit.
    ///
    /// If this or one of the others below fails, the changes made so far are kept.
    pub fn set<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
        value: impl Into<Arc<[u8]>>,
    ) -> Result<(), Error> {
        self.set_if(collection, address, value, Check::Nothing)
    }

    /// The same, together with a check of this object. If one of them is refused, so is the other.
    pub fn set_if<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
        value: impl Into<Arc<[u8]>>,
        check: Check,
    ) -> Result<(), Error> {
        let value = value.into();
        self.change(collection, address.into(), check, |changes, key| {
            changes.set(key, value)
        })
    }

    /// Adds or replaces an object whose value was uploaded before.
    pub fn set_uploaded<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
        value: Upload,
    ) -> Result<(), Error> {
        self.set_uploaded_if(collection, address, value, Check::Nothing)
    }

    /// The same, together with a check of this object. If one of them is refused, so is the other.
    pub fn set_uploaded_if<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
        value: Upload,
        check: Check,
    ) -> Result<(), Error> {
        self.change(collection, address.into(), check, |changes, key| {
            changes.set_uploaded(key, value)
        })
    }

    /// Deletes an object. Deleting one that does not exist is not an error.
    pub fn delete<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
    ) -> Result<(), Error> {
        let check = Check::Nothing;
        self.change(collection, address.into(), check, |changes, key| {
            changes.delete(key)
        })
    }

    /// The commit is only saved if this object still has this version. Otherwise it gives
    /// [`Error::Changed`]. A commit can also have nothing but checks.
    pub fn check<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
        version: Version,
    ) -> Result<(), Error> {
        let check = Check::Is(version);
        self.change(collection, address.into(), check, |_, _| Ok(()))
    }

    /// The commit is only saved if there is no object at this address. Otherwise it gives
    /// [`Error::Exists`].
    pub fn check_new<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
    ) -> Result<(), Error> {
        self.change(collection, address.into(), Check::IsNew, |_, _| Ok(()))
    }

    /// Fails if this object cannot be changed together with the others. It only looks in memory, so it
    /// can be asked before a large value is uploaded. Every change asks it again.
    pub fn can_change<'a>(
        &self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
    ) -> Result<(), Error> {
        self.key_to_change(collection, address.into()).map(drop)
    }

    /// How many objects are changed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.changes.len()
    }

    /// Whether there is nothing to commit, not even a check.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.common.is_none()
    }

    /// The key of an object, if it can be changed together with the others.
    fn key_to_change(&self, collection: &Collection, address: Address<'_>) -> Result<Key, Error> {
        let entry = collection.entry();
        let key = address.key_in(entry)?;
        entry.check_exists()?;
        if self.changes.has(&key) {
            let problem = "one commit can change an object only once";
            return Err(Error::Invalid(problem));
        }
        // The hashes alone could be the same by chance.
        let is_other = |common: &Common| common.partition_key != partition_key(&key);
        if self.common.as_ref().is_some_and(is_other) {
            let problem = "all changes of one commit need the same partition key";
            return Err(Error::Invalid(problem));
        }
        Ok(key)
    }

    fn change(
        &mut self,
        collection: &Collection,
        address: Address<'_>,
        check: Check,
        change: impl FnOnce(&mut staticdb_disk::Changes, &Key) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let key = self.key_to_change(collection, address)?;
        let check = match check {
            Check::Nothing => None,
            Check::IsNew => Some(None),
            Check::Is(version) => Some(Some(version)),
        };
        if let Some(version) = check {
            self.checks.add(&key, version)?;
        }
        if let Err(error) = change(&mut self.changes, &key) {
            // Otherwise the commit could fail because of an object that it does not change.
            if check.is_some() {
                self.checks.remove_last();
            }
            return Err(error);
        }
        let common = self.common.get_or_insert_with(|| Common {
            database: Weak::clone(collection.database()),
            partition_key: partition_key(&key).into(),
            collections: BTreeMap::new(),
        });
        let entry = collection.entry();
        let collections = &mut common.collections;
        collections
            .entry(entry.number)
            .or_insert_with(|| entry.clone());
        if !common.database.ptr_eq(collection.database()) {
            // No database can save this.
            common.database = Weak::new();
        }
        Ok(())
    }

    /// What the changes have in common, and what the disk has to save and to check. There is
    /// nothing if there are no changes.
    pub(crate) fn for_disk(
        self,
        database: &Arc<Router>,
    ) -> Result<Option<(Common, staticdb_disk::Changes, Checks)>, Error> {
        let Some(common) = self.common else {
            return Ok(None);
        };
        if !std::ptr::eq(common.database.as_ptr(), Arc::as_ptr(database)) {
            let problem = "a change is for a collection of another database";
            return Err(Error::Invalid(problem));
        }
        Ok(Some((common, self.changes, self.checks)))
    }
}
