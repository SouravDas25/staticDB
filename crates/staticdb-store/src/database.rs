//! A database: several stores, usually one on each SSD, that are used as one.
//!
//! This is what programs use, together with the collections in it. Which store has what is known to
//! the [`Router`].

#[cfg(test)]
mod tests;

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use crate::options::{Folder, Options, Settings};
use crate::problems::no_answer;
use tokio::sync::oneshot;

use crate::changes::Changes;
use crate::collection::Collection;
use crate::collections::Keys;
use crate::opening::{Source, open_stores};
use crate::router::Router;
use staticdb_disk::{BufferPool, Recovery, Status};
use staticdb_files::RealDisk;
use staticdb_types::Error;

/// An open database.
///
/// It works with any async runtime. To use it from several tasks, put it in an [`Arc`].
///
/// ```no_run
/// # use staticdb_store as staticdb;
/// # async fn example() -> Result<(), staticdb::Error> {
/// use staticdb::{Changes, Database, Keys};
///
/// let database = Database::open("my-data").await?;
/// let users = database.create_collection("users", Keys::Plain).await?;
/// let orders = database.create_collection("orders", Keys::WithPartition).await?;
///
/// // Both have the partition key `user1`, so they can be saved together.
/// let mut changes = Changes::new();
/// changes.set(&users, "user1", *b"Ana")?;
/// changes.set(&orders, ("user1", "order-17"), *b"2 lamps")?;
/// database.commit(changes).await?;
///
/// let user = users.get("user1").await?.expect("it was just saved");
/// assert_eq!(&user[..], b"Ana");
/// database.close().await;
/// # Ok(())
/// # }
/// ```
pub struct Database {
    router: Arc<Router>,
}

impl Database {
    /// Opens the database in this folder, and makes a new one if there is none. It may take
    /// 80% of the disk.
    ///
    /// # Errors
    ///
    /// The same as for [`Database::open_with`].
    pub async fn open(folder: impl AsRef<Path>) -> Result<Self, Error> {
        let folder = Folder::new(folder.as_ref());
        Self::open_with([folder], Options::default()).await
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
        let source = |folder: Folder| Source {
            name: folder.path.display().to_string(),
            open: Box::new(move || Ok(Arc::new(RealDisk::new(&folder.path)?))),
            limit: folder.limit,
        };
        let sources = folders.into_iter().map(source).collect();
        Self::start(sources, Settings::NORMAL, options).await
    }

    /// Opens a database on other disks, with other sizes.
    #[cfg(test)]
    async fn open_disks(
        disks: Vec<(crate::opening::OpenDisk, Option<u64>)>,
        settings: Settings,
        options: Options,
    ) -> Result<Self, Error> {
        let source = |(at, (open, limit)): (usize, _)| Source {
            name: format!("disk {}", at + 1),
            open,
            limit,
        };
        let sources = disks.into_iter().enumerate().map(source).collect();
        Self::start(sources, settings, options).await
    }

    #[cfg(test)]
    fn shared(&self, store_no: u32) -> Arc<staticdb_disk::testing::Shared> {
        let store = self.router.numbered(store_no).unwrap();
        Arc::clone(staticdb_disk::testing::shared(store))
    }

    async fn start(
        sources: Vec<Source>,
        settings: Settings,
        options: Options,
    ) -> Result<Self, Error> {
        let (reply, result) = oneshot::channel();
        // It reads much from the disks, so it needs a thread of its own.
        let open = move || {
            let open = || {
                let disk = staticdb_disk::Settings {
                    cache: options.cache_memory,
                    ..settings.disk
                };
                let placement = settings.placement;
                let opened = open_stores(sources, disk, placement, options.without_missing)?;
                let (memory, size) = (options.stream_memory, options.stream_buffer);
                let buffers = BufferPool::new(memory, size, disk.most_small);
                let router = Router::start(opened, options.largest_value, buffers)?;
                Ok(Self {
                    router: Arc::new(router),
                })
            };
            let database = open();
            // If nobody waits for this any more, everything is closed again.
            let _ = reply.send(database);
        };
        thread::Builder::new()
            .name("staticdb-open".to_owned())
            .spawn(open)?;
        let stopped = |_| io::Error::other("the thread that opens the database stopped");
        result.await.map_err(stopped)?
    }

    /// Creates a collection with this name. If there is one already with the same kind of keys, this
    /// gives that one. The name is text of 1 to 255 bytes without control characters.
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
    pub async fn create_collection(&self, name: &str, keys: Keys) -> Result<Collection, Error> {
        let entry = self.router.create_collection(name, keys).await?;
        Ok(Collection::new(&self.router, entry))
    }

    /// Deletes the collection with this name and all that is in it. Gives `false` if there is none.
    ///
    /// Once this returns `Ok`, it is gone for ever, however much was in it. The space is freed in the
    /// background. A new collection with the same name is empty. Whoever still has a [`Collection`] of
    /// the deleted one gets [`Error::Invalid`], and so do commits that have not begun yet. Those that
    /// have are finished. If the caller stops waiting, the collection is deleted all the same.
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
        self.router.delete_collection(name).await
    }

    /// The collection with this name, if there is one. It only looks in memory.
    #[must_use]
    pub fn collection(&self, name: &str) -> Option<Collection> {
        let entry = self.router.collections().find(name)?;
        Some(Collection::new(&self.router, entry))
    }

    /// All collections, in the order of their names.
    #[must_use]
    pub fn collections(&self) -> Vec<Collection> {
        let all = self.router.collections().all().into_iter();
        all.map(|entry| Collection::new(&self.router, entry))
            .collect()
    }

    /// Saves all of these changes together or none of them. Once it returns `Ok`, they survive a
    /// crash or power cut.
    ///
    /// Commits that are waiting at the same time are saved with one flush.
    ///
    /// If the caller stops waiting, a commit that is already queued is still saved. Only one with checks
    /// may need another try, and then it is not.
    ///
    /// # Errors
    ///
    /// * [`Error::Changed`]: nothing changed, because an object does not have the version any more that
    ///   [`Changes::check`] wants.
    /// * [`Error::NotSaved`]: nothing changed, and it is safe to try again. To do so,
    ///   keep a clone of the changes.
    /// * [`Error::StoreFull`]: nothing changed. Deleting still works.
    /// * [`Error::TooLarge`]: a value is over [`Options::largest_value`], or the places of all
    ///   large values together do not fit in one commit.
    /// * [`Error::Invalid`]: a collection or an uploaded value is from another database, or a
    ///   collection was deleted.
    /// * [`Error::ResultUnknown`]: opening the database again shows whether it was saved.
    /// * [`Error::Unavailable`]: nothing changed. The folder for this partition key is missing, the
    ///   database has to be opened again, or a collection may be deleted, which only a missing folder
    ///   could tell.
    pub async fn commit(&self, changes: Changes) -> Result<(), Error> {
        self.router.commit(changes).await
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
        // All of them work at the same time.
        let stores = self.router.stores().iter();
        let results: Vec<_> = stores.map(|store| store.compact()).collect();
        let mut all = Ok(());
        for result in results {
            all = all.and(result.await.map_err(|_| no_answer())?);
        }
        all
    }

    /// Changes how many bytes the store with this number may take. It can also be less than it
    /// takes now. Then the store is full until enough is deleted. Nothing moves to other stores.
    ///
    /// # Errors
    ///
    /// Fails if it is less than 4 GiB, or if there is no such store.
    pub fn set_limit(&self, store: u32, limit: u64) -> Result<(), Error> {
        self.router.numbered(store)?.set_limit(limit)
    }

    /// Numbers for monitoring, for each store. Getting them takes no time.
    #[must_use]
    pub fn stores(&self) -> Vec<Status> {
        self.router
            .stores()
            .iter()
            .map(|store| store.status())
            .collect()
    }

    /// The numbers of the stores that belong to the database, but were missing when it was
    /// opened.
    #[must_use]
    pub fn missing(&self) -> &[u32] {
        self.router.missing()
    }

    /// What was found when the database was opened, for all stores together.
    #[must_use]
    pub fn recovery(&self) -> Recovery {
        let mut all = Recovery::default();
        for store in self.router.stores() {
            let one = store.recovery();
            all.commits += one.commits;
            all.ignored_bytes += one.ignored_bytes;
        }
        all
    }

    /// Saves the commits that are waiting and unlocks the folders. A [`Collection`] that somebody
    /// still has does not keep them locked. It gives [`Error::Unavailable`] from now on, and so do
    /// reads and uploads that have begun, if they still need the disk. Commits that are not in the
    /// queue yet give it too, and have changed nothing.
    ///
    /// Dropping the database does the same in the background, but then reads, uploads and commits that
    /// have begun keep the folders locked until they end. No confirmed commit is lost either way, but
    /// only after `close` is it certain that the folders can be opened again.
    pub async fn close(self) {
        self.router.finish_list().await;
        self.router.end();
        let stores = self.router.stores().iter();
        let closed: Vec<_> = stores.filter_map(|store| store.close()).collect();
        drop(self);
        for closed in closed {
            // It fails only if the thread panicked, and then it is gone as well.
            let _ = closed.await;
        }
    }
}

impl Drop for Database {
    /// Nobody can use a collection any more. The stores close themselves once nobody works with
    /// them.
    fn drop(&mut self) {
        self.router.end();
    }
}
