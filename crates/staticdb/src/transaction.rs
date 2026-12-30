//! Several changes at once.

use tokio::io::AsyncRead;

use crate::collection::{Check, Collection};
use crate::files::Files;
use crate::record::Record;
use staticdb_store::{Address, Changes, Database, Error, Version};

/// Changes that are saved together or not at all. Made with
/// [`Database::transaction`](crate::Database::transaction).
///
/// They can be in several collections, but all of them have to have the same partition key. So they
/// are on the same SSD, and one flush saves them. In a collection without partition keys, the ID
/// itself counts as one. Each object can be changed only once.
///
/// Nobody can see the changes before [`Transaction::commit`], not even the program itself. Without it,
/// nothing is saved.
///
/// ```no_run
/// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// # struct Order {
/// #     #[partition_key]
/// #     user: String,
/// #     #[id]
/// #     order_id: u64,
/// #     price: u32,
/// # }
/// # async fn example(
/// #     database: staticdb::Database,
/// #     order: Order,
/// #     photo: &[u8],
/// # ) -> Result<(), staticdb::Error> {
/// let orders = database.collection::<Order>("orders").await?;
/// let photos = database.files("photos", ("user", "name")).await?;
///
/// let mut transaction = database.transaction();
/// transaction.insert(&orders, &order)?;
/// transaction.delete(&orders, ("user1", 16))?;
/// transaction.insert_file(&photos, ("user1", "beach.jpg"), photo, None).await?;
/// transaction.commit().await?;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// If one of these functions fails, its change is not in the transaction, and those before it are kept. All
/// of them can give these errors:
///
/// * [`Error::Invalid`]: the partition key is another one than that of the changes before, this object is
///   changed already, a key is empty or a number over `i64::MAX`, or the collection was deleted.
/// * [`Error::TooLarge`]: the keys have more than 65,529 bytes together, the changes would add up to more
///   than 64 MB without the values over 255 KB, or there would be more than 1 MB of checks. That is enough
///   to insert, update or replace about 17,000 objects with short keys.
#[must_use = "nothing is saved without `commit`"]
pub struct Transaction<'a> {
    database: &'a Database,
    changes: Changes,
}

impl<'a> Transaction<'a> {
    pub(crate) fn new(database: &'a Database) -> Self {
        let changes = Changes::new();
        Self { database, changes }
    }

    /// Adds a struct. If there is one with the same keys already, [`Transaction::commit`] gives
    /// [`Error::Exists`].
    ///
    /// # Errors
    ///
    /// [`Error::Struct`] if it cannot be turned into bytes, and [those of all](Self#errors).
    pub fn insert<T: Record>(
        &mut self,
        collection: &Collection<T>,
        record: &T,
    ) -> Result<(), Error> {
        collection.add(&mut self.changes, record, Check::IsNew)
    }

    /// Saves a struct, whether there is one with the same keys or not.
    ///
    /// # Errors
    ///
    /// The same as for [`Transaction::insert`].
    pub fn put<T: Record>(&mut self, collection: &Collection<T>, record: &T) -> Result<(), Error> {
        collection.add(&mut self.changes, record, Check::Nothing)
    }

    /// Replaces a struct if this is still its version when everything is saved. Otherwise,
    /// [`Transaction::commit`] gives [`Error::Changed`]. See [`Collection::replace`].
    ///
    /// # Errors
    ///
    /// The same as for [`Transaction::insert`].
    pub fn replace<T: Record>(
        &mut self,
        collection: &Collection<T>,
        record: &T,
        version: Version,
    ) -> Result<(), Error> {
        collection.add(&mut self.changes, record, Check::Is(version))
    }

    /// Changes a struct with this function. It is read right away. If somebody else changes it before
    /// everything is saved, [`Transaction::commit`] gives [`Error::Changed`], and all of the transaction can
    /// be made again.
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::update`], and [those of all](Self#errors).
    pub async fn update<T: Record>(
        &mut self,
        collection: &Collection<T>,
        address: T::Address<'_>,
        change: impl FnOnce(&mut T),
    ) -> Result<(), Error> {
        let address = T::in_store(address)?;
        let changes = &mut self.changes;
        collection.add_update(changes, address, change).await
    }

    /// Deletes a struct. If there is none, that is not an error.
    ///
    /// # Errors
    ///
    /// Only [those of all](Self#errors).
    pub fn delete<T: Record>(
        &mut self,
        collection: &Collection<T>,
        address: T::Address<'_>,
    ) -> Result<(), Error> {
        let address = T::in_store(address)?;
        self.changes.delete(&collection.store, address)
    }

    /// Adds a file. It is written to the disk right away, but nobody can see it before everything is saved.
    /// If somebody else adds it until then, [`Transaction::commit`] gives [`Error::Exists`].
    ///
    /// # Errors
    ///
    /// The same as for [`Files::insert`], and [those of all](Self#errors).
    pub async fn insert_file(
        &mut self,
        files: &Files,
        address: impl Into<Address<'_>>,
        file: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<(), Error> {
        let (changes, address) = (&mut self.changes, address.into());
        files.add(changes, address, file, size, true).await
    }

    /// Saves a file, whether there is one with the same keys or not. It is written to the disk right away,
    /// but nobody can see it before everything is saved.
    ///
    /// # Errors
    ///
    /// The same as for [`Files::put`], and [those of all](Self#errors).
    pub async fn put_file(
        &mut self,
        files: &Files,
        address: impl Into<Address<'_>>,
        file: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<(), Error> {
        let (changes, address) = (&mut self.changes, address.into());
        files.add(changes, address, file, size, false).await
    }

    /// Deletes a file. If there is none, that is not an error.
    ///
    /// # Errors
    ///
    /// Only [those of all](Self#errors).
    pub fn delete_file<'b>(
        &mut self,
        files: &Files,
        address: impl Into<Address<'b>>,
    ) -> Result<(), Error> {
        self.changes.delete(&files.0, address)
    }

    /// Saves all of these changes together or none of them. Once it returns `Ok`, they survive a crash or
    /// power cut.
    ///
    /// Commits that are waiting at the same time are saved with one flush. If the caller stops waiting, they
    /// may still be saved.
    ///
    /// # Errors
    ///
    /// After [`Error::ResultUnknown`], opening the database again shows whether they were saved. After all
    /// others, nothing has changed:
    ///
    /// * [`Error::Exists`]: there is something already that was to be inserted.
    /// * [`Error::Changed`]: somebody else has changed a struct that was to be updated or replaced.
    /// * [`Error::NotSaved`]: it is safe to try again.
    /// * [`Error::StoreFull`]: there is no room. Deleting still works.
    /// * [`Error::TooLarge`]: a struct is over [`Options::largest_value`](crate::Options::largest_value), or
    ///   the places of all large values together do not fit in one commit.
    /// * [`Error::Invalid`]: a collection is from another database or was deleted.
    /// * [`Error::Unavailable`]: the database is closed or has to be opened again, the folder for this
    ///   partition key is missing, or a collection may be deleted, which only a missing folder could tell.
    pub async fn commit(self) -> Result<(), Error> {
        self.database.commit(self.changes).await
    }
}
