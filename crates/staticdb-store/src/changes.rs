//! The changes of a commit, as programs make them.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use crate::address::Address;
use crate::collection::Collection;
use crate::collections::{CollectionNo, Entry};
use crate::router::Router;
use staticdb_disk::Upload;
use staticdb_types::{DataType, Error, Key};

/// Changes that are saved together or not at all.
///
/// They can be in several collections, but all of them have to have the same partition key. So they
/// are on the same SSD, and one flush saves them. In a collection without partition keys, the key
/// itself counts as one.
///
/// Each object is held once, with its last change. Cloning does not copy the values, so it is cheap
/// to keep a copy for trying again.
///
/// ```no_run
/// # use staticdb_store as staticdb;
/// # async fn example(database: staticdb::Database) -> Result<(), staticdb::Error> {
/// use staticdb::{Changes, DataType, Keys};
///
/// let orders = database.create_collection("orders", Keys::WithPartition).await?;
/// let profiles = database.create_collection("profiles", Keys::Plain).await?;
///
/// let mut changes = Changes::new();
/// changes.set(&orders, ("user1", "order-17"), *b"2 lamps", DataType::Block)?;
/// changes.delete(&orders, ("user1", "order-16"))?;
/// changes.set(&profiles, "user1", *b"Ana", DataType::Block)?;
/// database.commit(changes).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default)]
pub struct Changes {
    /// What all of them have in common. There is nothing yet as long as there are no changes.
    common: Option<Common>,
    /// The disk only sees bytes.
    changes: staticdb_disk::Changes,
}

/// What a database has to know about a commit. The disk does not need it.
#[derive(Debug, Clone)]
pub(crate) struct Common {
    /// The database of the collections. If they are from several, it is none that exists.
    database: Weak<Router>,
    pub partition_key: Key,
    /// All in which something is changed.
    pub collections: BTreeMap<CollectionNo, Entry>,
}

impl Changes {
    /// No changes yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces an object.
    ///
    /// Values over 256 KiB are written to the disk on their own before the commit. If they
    /// do not fit in memory, use [`Collection::upload`] instead.
    ///
    /// # Errors
    ///
    /// The changes made so far are kept.
    ///
    /// * [`Error::Invalid`]: the address does not have the parts that this collection needs, a part
    ///   is empty, the partition key is another one than that of the changes made so far, or the
    ///   collection was deleted.
    /// * [`Error::TooLarge`]: the address has more than 65,529 bytes, or the changes would add up
    ///   to more than 64 MiB without the values over 256 KiB.
    pub fn set<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
        value: impl Into<Arc<[u8]>>,
        data_type: DataType,
    ) -> Result<(), Error> {
        let value = value.into();
        self.change(collection, address.into(), |changes, key| {
            changes.set(key, value, data_type)
        })
    }

    /// Adds or replaces an object whose value was uploaded before.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn set_uploaded<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
        value: Upload,
        data_type: DataType,
    ) -> Result<(), Error> {
        self.change(collection, address.into(), |changes, key| {
            changes.set_uploaded(key, value, data_type)
        })
    }

    /// Deletes an object. Deleting one that does not exist is not an error.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn delete<'a>(
        &mut self,
        collection: &Collection,
        address: impl Into<Address<'a>>,
    ) -> Result<(), Error> {
        self.change(collection, address.into(), |changes, key| {
            changes.delete(key)
        })
    }

    /// How many objects are changed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.changes.len()
    }

    /// Whether there is nothing to save.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    fn change(
        &mut self,
        collection: &Collection,
        address: Address<'_>,
        change: impl FnOnce(&mut staticdb_disk::Changes, &Key) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let entry = collection.entry();
        let key = address.key_in(entry)?;
        entry.check_exists()?;
        // The hashes alone could be the same by chance.
        let is_other = |common: &Common| common.partition_key != address.partition_key();
        if self.common.as_ref().is_some_and(is_other) {
            let problem = "all changes of one commit need the same partition key";
            return Err(Error::Invalid(problem));
        }
        change(&mut self.changes, &key)?;
        let common = self.common.get_or_insert_with(|| Common {
            database: Weak::clone(collection.database()),
            partition_key: address.partition_key().into(),
            collections: BTreeMap::new(),
        });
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

    /// What the changes have in common, and what the disk has to save. There is nothing if there are
    /// no changes.
    pub(crate) fn for_disk(
        self,
        database: &Arc<Router>,
    ) -> Result<Option<(Common, staticdb_disk::Changes)>, Error> {
        let Some(common) = self.common else {
            return Ok(None);
        };
        if !std::ptr::eq(common.database.as_ptr(), Arc::as_ptr(database)) {
            let problem = "a change is for a collection of another database";
            return Err(Error::Invalid(problem));
        }
        Ok(Some((common, self.changes)))
    }
}
