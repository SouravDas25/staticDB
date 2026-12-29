//! Several changes at once.

use std::sync::Arc;

use crate::collection::Collection;
use crate::files::Files;
use crate::keys::Address;
use crate::record::{Record, to_bytes};
use staticdb_store::{Error, Upload, Version};

/// Changes that are saved together or not at all, with [`Database::commit`](crate::Database::commit).
///
/// They can be in several collections, but all of them have to have the same partition key. So they
/// are on the same SSD, and one flush saves them. In a collection without partition keys, the key
/// itself counts as one.
///
/// Each object is held once, with its last change. Cloning does not copy the values, so it is cheap
/// to keep a copy for trying again.
///
/// ```no_run
/// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// # struct Order {
/// #     #[partition_key]
/// #     user: String,
/// #     #[key]
/// #     id: String,
/// # }
/// # async fn example(database: staticdb::Database, order: Order) -> Result<(), staticdb::Error> {
/// use staticdb::{Changes, Keys};
///
/// let orders = database.create_collection::<Order>("orders").await?;
/// let photos = database.create_files("photos", Keys::Plain).await?;
///
/// let mut changes = Changes::new();
/// changes.put(&orders, &order)?;
/// changes.delete(&orders, ("user1", "order-16"))?;
/// changes.set(&photos, "user1", *b"\x89PNG")?;
/// database.commit(changes).await?;
/// # Ok(())
/// # }
/// ```
///
/// If one of these functions fails, the changes made so far are kept.
#[derive(Debug, Clone, Default)]
pub struct Changes(pub(crate) staticdb_store::Changes);

impl Changes {
    /// No changes yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces a struct.
    ///
    /// # Errors
    ///
    /// * [`Error::Struct`]: it cannot be turned into bytes.
    /// * The same as for [`Changes::set`].
    pub fn put<T: Record>(&mut self, collection: &Collection<T>, record: &T) -> Result<(), Error> {
        let bytes = to_bytes(record)?;
        self.0.set(&collection.store, record.address(), bytes)
    }

    /// Replaces a struct if this is still its current version when the changes are saved. Otherwise,
    /// none of them is saved, and the commit gives [`Error::Changed`]. See [`Collection::replace`].
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::put`].
    pub fn replace<T: Record>(
        &mut self,
        collection: &Collection<T>,
        record: &T,
        version: Version,
    ) -> Result<(), Error> {
        let bytes = to_bytes(record)?;
        // The check comes first, so the struct is never replaced without it.
        self.0.check(&collection.store, record.address(), version)?;
        self.0.set(&collection.store, record.address(), bytes)
    }

    /// Adds or replaces a file.
    ///
    /// Files over 256 KiB are written to the disk on their own before the commit. If they do not fit in
    /// memory, use [`Files::upload`] instead.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`]: the address does not have the parts that this collection needs, a part
    ///   is empty, the partition key is another one than that of the changes made so far, or the
    ///   collection was deleted.
    /// * [`Error::TooLarge`]: the address has more than 65,529 bytes, or the changes would add up
    ///   to more than 64 MiB without the values over 256 KiB.
    pub fn set<'a>(
        &mut self,
        files: &Files,
        address: impl Into<Address<'a>>,
        bytes: impl Into<Arc<[u8]>>,
    ) -> Result<(), Error> {
        self.0.set(&files.0, address.into(), bytes)
    }

    /// Adds or replaces a file that was uploaded before.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn set_uploaded<'a>(
        &mut self,
        files: &Files,
        address: impl Into<Address<'a>>,
        upload: Upload,
    ) -> Result<(), Error> {
        self.0.set_uploaded(&files.0, address.into(), upload)
    }

    /// Deletes an object from a [`Collection`] or from [`Files`]. If there is none, that is not an
    /// error.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn delete<'a>(
        &mut self,
        collection: &impl InStore,
        address: impl Into<Address<'a>>,
    ) -> Result<(), Error> {
        self.0.delete(collection.in_store(), address.into())
    }
}

/// Lets [`Changes::delete`] take both kinds of collections. Programs cannot see it.
pub trait InStore {
    fn in_store(&self) -> &staticdb_store::Collection;
}

impl<T> InStore for Collection<T> {
    fn in_store(&self) -> &staticdb_store::Collection {
        &self.store
    }
}

impl InStore for Files {
    fn in_store(&self) -> &staticdb_store::Collection {
        &self.0
    }
}
