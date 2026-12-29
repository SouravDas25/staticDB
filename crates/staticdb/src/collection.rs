//! A collection of structs.

use std::fmt;
use std::marker::PhantomData;

use crate::changes::Changes;
use crate::keys::Address;
use crate::record::{Record, from_bytes};
use staticdb_store::{Error, Version};

/// A collection of structs, like a table. Made with [`Database::create_collection`] or found with
/// [`Database::collection`].
///
/// Each struct is found by its address. If it has a partition key, that is a partition key and a key,
/// like `("user1", "order-17")`. Otherwise, it is just the key.
///
/// Cloning it is cheap, and it can be kept for as long as the program likes. It does not keep the
/// database open. After [`Database::close`], everything gives [`Error::Unavailable`]. Once the
/// collection is deleted, everything gives [`Error::Invalid`], also if there is a new one with the same
/// name.
///
/// [`Database::create_collection`]: crate::Database::create_collection
/// [`Database::collection`]: crate::Database::collection
/// [`Database::close`]: crate::Database::close
pub struct Collection<T> {
    pub(crate) store: staticdb_store::Collection,
    record: PhantomData<fn() -> T>,
}

impl<T: Record> Collection<T> {
    pub(crate) const fn new(store: staticdb_store::Collection) -> Self {
        Self {
            store,
            record: PhantomData,
        }
    }

    /// The name that it was created with.
    #[must_use]
    pub fn name(&self) -> &str {
        self.store.name()
    }

    /// The struct at this address, or `None` if there is none. It never waits for commits.
    ///
    /// # Errors
    ///
    /// * [`Error::Struct`]: something is there, but it does not fit this struct.
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: there can never be a struct at this address, or
    ///   the collection was deleted.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other structs can still
    ///   be read.
    /// * [`Error::Unavailable`]: the folder that has the struct is missing, or the database is closed.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, address: impl Into<Address<'_>>) -> Result<Option<T>, Error> {
        let bytes = self.store.get(address.into()).await?;
        bytes.map(|bytes| from_bytes(&bytes)).transpose()
    }

    /// The same, and which version of the struct it is, for [`Collection::replace`].
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::get`].
    pub async fn get_with_version(
        &self,
        address: impl Into<Address<'_>>,
    ) -> Result<Option<(T, Version)>, Error> {
        let Some((bytes, version)) = self.store.get_with_version(address.into()).await? else {
            return Ok(None);
        };
        Ok(Some((from_bytes(&bytes)?, version)))
    }

    /// Saves a struct. If there is one with the same address, it is replaced.
    ///
    /// Once it returns `Ok`, the struct survives a crash or power cut. This is a commit of its own. To
    /// save several structs together, see [`Changes`].
    ///
    /// # Errors
    ///
    /// * [`Error::Struct`]: it cannot be turned into bytes.
    /// * [`Error::Invalid`]: one of its keys is empty, or the collection was deleted.
    /// * [`Error::TooLarge`]: its keys have more than 65,529 bytes together, or all of it is over
    ///   [`Options::largest_value`](crate::Options::largest_value).
    /// * Everything that [`Database::commit`](crate::Database::commit) gives.
    pub async fn put(&self, record: &T) -> Result<(), Error> {
        let mut changes = Changes::new();
        changes.put(self, record)?;
        self.store.commit(changes.0).await
    }

    /// Saves a struct, but only if nobody has saved or deleted it since this version of it was read. Its
    /// keys have to be the same as then.
    ///
    /// ```no_run
    /// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
    /// # struct Order {
    /// #     #[key]
    /// #     id: String,
    /// #     price: u32,
    /// # }
    /// # async fn example(orders: staticdb::Collection<Order>) -> Result<(), staticdb::Error> {
    /// use staticdb::Error;
    ///
    /// while let Some((mut order, version)) = orders.get_with_version("order-17").await? {
    ///     order.price += 1;
    ///     match orders.replace(&order, version).await {
    ///         // Somebody else was faster, so look at it again.
    ///         Err(Error::Changed) => {}
    ///         result => return result,
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Changed`] if it is not the current version any more, and otherwise the same as for
    /// [`Collection::put`].
    pub async fn replace(&self, record: &T, version: Version) -> Result<(), Error> {
        let mut changes = Changes::new();
        changes.replace(self, record, version)?;
        self.store.commit(changes.0).await
    }

    /// Deletes the struct at this address. If there is none, that is not an error. Like
    /// [`Collection::put`], this is a commit of its own.
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::put`].
    pub async fn delete(&self, address: impl Into<Address<'_>>) -> Result<(), Error> {
        let mut changes = Changes::new();
        changes.delete(self, address)?;
        self.store.commit(changes.0).await
    }
}

/// Written by hand, because the struct itself does not have to be `Clone`.
impl<T> Clone for Collection<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            record: PhantomData,
        }
    }
}

impl<T> fmt::Debug for Collection<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.store.fmt(f)
    }
}
