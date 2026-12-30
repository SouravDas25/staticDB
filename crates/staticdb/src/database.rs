//! The database.

use std::path::Path;

use crate::collection::Collection;
use crate::files::Files;
use crate::key::FileKeys;
use crate::record::{Record, kind};
use crate::transaction::Transaction;
use staticdb_store::{Error, Folder, Options, Recovery, Status};

/// An open database.
///
/// It works with any async runtime. To use it from several tasks, put it in an
/// [`Arc`](std::sync::Arc).
///
/// All collections have different names, whether they have structs or files. The database knows which of the
/// two each one has, and the names and types of its partition key and ID. The other fields of a struct are
/// only known to the program: with the wrong ones, reading gives [`Error::Struct`].
pub struct Database(staticdb_store::Database);

impl Database {
    /// Opens the database in this folder, and makes a new one if there is none. It may take
    /// 80% of the disk.
    ///
    /// If the path ends with `.toml`, it is a config file with all folders and settings, so that every
    /// program opens the database in the same way:
    ///
    /// ```toml
    /// cache_memory = "1 GB"
    /// folders = [
    ///   { path = "D:/data", limit = "500 GB" },
    ///   { path = "E:/data" },
    /// ]
    /// ```
    ///
    /// The other settings have the same names as in [`Options`]. A path that is not a whole one begins at the
    /// folder of the file. 1 GB is 1,024 MB.
    ///
    /// # Errors
    ///
    /// The same as for [`Database::open_with`], and [`Error::Config`] if the config file cannot be used.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        staticdb_store::Database::open(path).await.map(Self)
    }

    /// Opens the database that is spread over these folders, and makes a new one if there is
    /// none. Their order does not matter. Each volume should have one of them.
    ///
    /// Which folder has what is decided when the database is made, and never changes. So it always
    /// needs the same folders, and no other one can be added later.
    ///
    /// # Errors
    ///
    /// * [`Error::Locked`]: one of the folders is already in use.
    /// * [`Error::Missing`]: a folder of the database was not given. See
    ///   [`Options::without_missing`].
    /// * [`Error::Damaged`]: a file does not contain what was written to it.
    /// * [`Error::Invalid`]: the folders do not belong together, one of them is empty and the others
    ///   are not, one of them is a config file, a limit is below 4 GB, or the database is from a newer
    ///   version that divides its keys in another way.
    /// * [`Error::Io`]: a folder cannot be used.
    pub async fn open_with(
        folders: impl IntoIterator<Item = Folder>,
        options: Options,
    ) -> Result<Self, Error> {
        let database = staticdb_store::Database::open_with(folders, options);
        database.await.map(Self)
    }

    /// The collection of these structs with this name. If there is none, it is made. The name is text of 1
    /// to 255 bytes without control characters.
    ///
    /// Finding one only looks in memory. Once a new one is returned, it is on every SSD, and survives a
    /// crash or power cut. If the caller stops waiting, it is made all the same.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`]: this cannot be a name, or there is a collection with this name that has another
    ///   partition key or ID, or files.
    /// * [`Error::ResultUnknown`]: it is not there now, but it can be there once another one was
    ///   made or dropped, or the database was opened again. Asking for it again finishes it.
    /// * [`Error::NotSaved`]: there was no thread for it, and nothing has changed.
    /// * [`Error::Missing`]: a new one cannot be made while a store is missing.
    /// * [`Error::Unavailable`]: the database is closed, or a flush has failed before, so it has to be opened
    ///   again. Nothing has changed.
    /// * [`Error::TooLarge`]: there are 10,000 collections already.
    pub async fn collection<T: Record>(&self, name: &str) -> Result<Collection<T>, Error> {
        let collection = self.0.create_collection(name, &kind::<T>()).await;
        collection.map(Collection::new)
    }

    /// The files with this name, and the names of their partition key and ID, like `("user", "name")`, or
    /// only of the ID. If there are none, the collection is made. See [`FileKeys`] for keys that are not
    /// text.
    ///
    /// # Errors
    ///
    /// The same as for [`Database::collection`].
    pub async fn files(&self, name: &str, keys: impl FileKeys) -> Result<Files, Error> {
        let files = self.0.create_collection(name, &keys.kind()).await;
        files.map(Files)
    }

    /// Begins a transaction: several changes that are saved together or not at all.
    pub fn transaction(&self) -> Transaction<'_> {
        Transaction::new(&self.0)
    }

    /// The names of all collections, of structs and of files, in order.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let all = self.0.collections();
        all.iter().map(|one| one.name().to_owned()).collect()
    }

    /// Deletes the collection with this name and all that is in it, whether it has structs or files.
    /// Gives `false` if there is none.
    ///
    /// Once this returns `Ok`, it is gone for ever, however much was in it. The space is freed in the
    /// background. A new collection with the same name is empty. Whoever still has the deleted one gets
    /// [`Error::Invalid`], and so do commits that have not begun yet. Those that have are finished. If
    /// the caller stops waiting, the collection is deleted all the same.
    ///
    /// # Errors
    ///
    /// * [`Error::NotSaved`]: nothing has changed, and the collection can still be used.
    /// * [`Error::ResultUnknown`]: nobody can use it any more, but it can be there again after the
    ///   database was opened again. Dropping it again finishes it, and gives `false` then. So does
    ///   making or dropping another one.
    /// * [`Error::Missing`]: this is not possible while a store is missing.
    /// * [`Error::Unavailable`]: nothing has changed. A flush has failed before, so the database
    ///   has to be opened again.
    pub async fn drop_collection(&self, name: &str) -> Result<bool, Error> {
        self.0.delete_collection(name).await
    }

    /// Merges everything, so that replaced and deleted data takes no space any more. It
    /// goes on by itself all the time, so this is rarely needed.
    ///
    /// It takes as long as writing everything again, except for large values, which free
    /// their space at once anyway. Reads and commits still work.
    ///
    /// # Errors
    ///
    /// Fails if something could not be read or written. Nothing is lost. A table that is
    /// damaged is left as it is, and that is not an error. If the database is closed before this is
    /// done, it gives [`Error::Unavailable`].
    pub async fn compact(&self) -> Result<(), Error> {
        self.0.compact().await
    }

    /// Changes how many bytes the store with this number may take. It can also be less than it
    /// takes now. Then the store is full until enough is deleted. Nothing moves to other stores.
    ///
    /// # Errors
    ///
    /// Fails if it is less than 4 GB, or if there is no such store.
    pub fn set_limit(&self, store: u32, limit: u64) -> Result<(), Error> {
        self.0.set_limit(store, limit)
    }

    /// Numbers for monitoring, for each store. Getting them takes no time.
    #[must_use]
    pub fn stores(&self) -> Vec<Status> {
        self.0.stores()
    }

    /// The numbers of the stores that belong to the database, but were missing when it was
    /// opened.
    #[must_use]
    pub fn missing(&self) -> &[u32] {
        self.0.missing()
    }

    /// What was found when the database was opened, for all stores together.
    #[must_use]
    pub fn recovery(&self) -> Recovery {
        self.0.recovery()
    }

    /// Saves the commits that are waiting and unlocks the folders. A [`Collection`] or [`Files`] that
    /// somebody still has does not keep them locked. It gives [`Error::Unavailable`] from now on, and
    /// so do reads and uploads that have begun, if they still need the disk. The database itself can only
    /// tell what is in memory from then on. Its memory is free once it is dropped as well.
    ///
    /// Dropping the database does the same in the background, but then reads and uploads that have
    /// begun keep the folders locked until they end. No confirmed commit is lost either way, but
    /// only after `close` is it certain that the folders can be opened again.
    pub async fn close(&self) {
        self.0.close().await;
    }
}
