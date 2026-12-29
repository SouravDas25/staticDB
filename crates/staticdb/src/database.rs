//! The database.

use std::path::Path;

use crate::changes::Changes;
use crate::collection::Collection;
use crate::files::Files;
use crate::keys::Keys;
use crate::record::Record;
use staticdb_store::{Error, Folder, Options, Recovery, Status};

/// An open database.
///
/// It works with any async runtime. To use it from several tasks, put it in an
/// [`Arc`](std::sync::Arc).
///
/// All collections have different names, whether they have structs or files. The database only knows
/// what [kind of keys](Keys) each one has. What is in them has to be known to the program: with the
/// wrong struct, reading gives [`Error::Struct`].
pub struct Database(staticdb_store::Database);

impl Database {
    /// Opens the database in this folder, and makes a new one if there is none. It may take
    /// 80% of the disk.
    ///
    /// # Errors
    ///
    /// The same as for [`Database::open_with`].
    pub async fn open(folder: impl AsRef<Path>) -> Result<Self, Error> {
        staticdb_store::Database::open(folder).await.map(Self)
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
    ///   are not, a limit is below 4 GiB, or the database is from a newer version that divides its
    ///   keys in another way.
    /// * [`Error::Io`]: a folder cannot be used.
    pub async fn open_with(
        folders: impl IntoIterator<Item = Folder>,
        options: Options,
    ) -> Result<Self, Error> {
        let database = staticdb_store::Database::open_with(folders, options);
        database.await.map(Self)
    }

    /// Creates a collection for this struct. If there is one already with this name and the same kind
    /// of keys, this gives that one. The name is text of 1 to 255 bytes without control characters.
    ///
    /// Once this returns `Ok`, the collection is on every SSD, and survives a crash or power cut.
    /// If the caller stops waiting, it is created all the same.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`]: this cannot be a name, or there is a collection with this name and
    ///   another kind of keys.
    /// * [`Error::ResultUnknown`]: it is not there now, but it can be there once another one was
    ///   created or deleted, or the database was opened again. Creating the same one again finishes
    ///   it.
    /// * [`Error::NotSaved`]: there was no thread for it, and nothing has changed.
    /// * [`Error::Missing`]: this is not possible while a store is missing.
    /// * [`Error::Unavailable`]: nothing has changed. A flush has failed before, so the database
    ///   has to be opened again.
    /// * [`Error::TooLarge`]: there are 10,000 collections already.
    pub async fn create_collection<T: Record>(&self, name: &str) -> Result<Collection<T>, Error> {
        let collection = self.0.create_collection(name, &T::KEYS.kind()).await?;
        Ok(Collection::new(collection))
    }

    /// Creates a collection for files, with this kind of keys.
    ///
    /// # Errors
    ///
    /// The same as for [`Database::create_collection`].
    pub async fn create_files(&self, name: &str, keys: Keys) -> Result<Files, Error> {
        self.0
            .create_collection(name, &keys.kind())
            .await
            .map(Files)
    }

    /// The collection with this name, or `None` if there is none, or if it has another kind of keys
    /// than this struct. It only looks in memory.
    #[must_use]
    pub fn collection<T: Record>(&self, name: &str) -> Option<Collection<T>> {
        let collection = self.0.collection(name)?;
        (Keys::of(&collection) == T::KEYS).then(|| Collection::new(collection))
    }

    /// The files with this name, or `None` if there are none. It only looks in memory.
    ///
    /// For a collection of structs, this gives their bytes, which are MessagePack.
    #[must_use]
    pub fn files(&self, name: &str) -> Option<Files> {
        self.0.collection(name).map(Files)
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
    ///   database was opened again. Deleting it again finishes it, and gives `false` then. So does
    ///   creating or deleting another one.
    /// * [`Error::Missing`]: this is not possible while a store is missing.
    /// * [`Error::Unavailable`]: nothing has changed. A flush has failed before, so the database
    ///   has to be opened again.
    pub async fn delete_collection(&self, name: &str) -> Result<bool, Error> {
        self.0.delete_collection(name).await
    }

    /// Saves all of these changes together or none of them. Once it returns `Ok`, they survive a
    /// crash or power cut.
    ///
    /// Commits that are waiting at the same time are saved with one flush.
    ///
    /// If the caller stops waiting, a commit that is already queued is still saved.
    ///
    /// # Errors
    ///
    /// * [`Error::Changed`]: nothing changed, because one of the structs to
    ///   [replace](Changes::replace) has another version now.
    /// * [`Error::NotSaved`]: nothing changed, and it is safe to try again. To do so,
    ///   keep a clone of the changes.
    /// * [`Error::StoreFull`]: nothing changed. Deleting still works.
    /// * [`Error::TooLarge`]: a value is over [`Options::largest_value`], or the places of all
    ///   large values together do not fit in one commit.
    /// * [`Error::Invalid`]: a collection or an uploaded file is from another database, or a
    ///   collection was deleted.
    /// * [`Error::ResultUnknown`]: opening the database again shows whether it was saved.
    /// * [`Error::Unavailable`]: nothing changed. The folder for this partition key is missing, the
    ///   database has to be opened again, or a collection may be deleted, which only a missing folder
    ///   could tell.
    pub async fn commit(&self, changes: Changes) -> Result<(), Error> {
        self.0.commit(changes.0).await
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
    /// damaged is left as it is, and that is not an error.
    pub async fn compact(&self) -> Result<(), Error> {
        self.0.compact().await
    }

    /// Changes how many bytes the store with this number may take. It can also be less than it
    /// takes now. Then the store is full until enough is deleted. Nothing moves to other stores.
    ///
    /// # Errors
    ///
    /// Fails if it is less than 4 GiB, or if there is no such store.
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
