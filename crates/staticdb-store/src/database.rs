//! A database: several stores, usually one on each SSD, that are used as one.
//!
//! This is what programs use, together with the collections in it. Which store has what is known to
//! the [`Router`].

#[cfg(test)]
pub(crate) mod tests;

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
use crate::mover::Mover;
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
/// use staticdb::{Changes, Database, DataType, Keys};
///
/// let database = Database::open("my-data").await?;
/// let users = database.create_collection("users", Keys::Plain).await?;
/// let orders = database.create_collection("orders", Keys::WithPartition).await?;
///
/// // Both have the partition key `user1`, so they can be saved together.
/// let mut changes = Changes::new();
/// changes.set(&users, "user1", *b"Ana", DataType::label("text/plain")?)?;
/// changes.set(&orders, ("user1", "order-17"), *b"2 lamps", DataType::Block)?;
/// database.commit(changes).await?;
///
/// let user = users.get("user1").await?.expect("it was just saved");
/// assert_eq!(&user.bytes[..], b"Ana");
/// database.close().await;
/// # Ok(())
/// # }
/// ```
pub struct Database {
    /// It uses the router, so it has to stop first.
    mover: Option<Mover>,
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
    /// none. Their order does not matter. Each SSD should have one of them.
    ///
    /// A folder that has no part of the database yet is added to it, and data moves there by
    /// itself.
    ///
    /// # Errors
    ///
    /// * [`Error::Locked`]: one of the folders is already in use.
    /// * [`Error::Missing`]: a folder of the database was not given. See
    ///   [`Options::without_missing`].
    /// * [`Error::Damaged`]: a file does not contain what was written to it.
    /// * [`Error::Invalid`]: the folders do not belong together, a limit is below 4 GiB, or the
    ///   database is from a newer version that divides its keys in another way.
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
    pub(crate) async fn open_disks(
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
    pub(crate) fn shared(&self, store_no: u32) -> Arc<staticdb_disk::testing::Shared> {
        let store = self.router.numbered(store_no).unwrap();
        Arc::clone(staticdb_disk::testing::shared(store))
    }

    #[cfg(test)]
    pub(crate) const fn router(&self) -> &Arc<Router> {
        &self.router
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
                let router = Arc::new(Router::start(opened, options.largest_value, buffers)?);
                // Without all stores, nothing can move, and with only one, there is nowhere to
                // move to.
                let can_move = router.missing().is_empty() && router.stores().len() > 1;
                let start = || Mover::start(Arc::clone(&router), settings.moving, placement);
                let mover = can_move.then(start);
                let mover = mover.transpose()?;
                Ok(Self { mover, router })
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
    ///   created or the database was opened again. Creating the same one again finishes it.
    /// * [`Error::NotSaved`]: there was no thread for it, and nothing has changed.
    /// * [`Error::Missing`]: this is not possible while a store is missing.
    /// * [`Error::Unavailable`]: nothing has changed. A flush has failed before, so the database
    ///   has to be opened again.
    /// * [`Error::TooLarge`]: there are 10,000 collections already.
    pub async fn create_collection(&self, name: &str, keys: Keys) -> Result<Collection, Error> {
        let entry = self.router.create_collection(name, keys).await?;
        Ok(Collection::new(&self.router, entry))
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
    /// If the caller stops waiting, a commit that is already queued is still saved.
    ///
    /// # Errors
    ///
    /// * [`Error::NotSaved`]: nothing changed, and it is safe to try again. To do so,
    ///   keep a clone of the changes.
    /// * [`Error::StoreFull`]: nothing changed. Deleting still works.
    /// * [`Error::TooLarge`]: a value is over [`Options::largest_value`], or the places of all
    ///   large values together do not fit in one commit.
    /// * [`Error::Invalid`]: a collection or an uploaded value is from another database.
    /// * [`Error::ResultUnknown`]: opening the database again shows whether it was saved.
    /// * [`Error::Unavailable`]: nothing changed. The folder for this partition key is missing, or
    ///   the database has to be opened again.
    pub async fn commit(&self, changes: Changes) -> Result<(), Error> {
        let Some((partition_key, changes)) = changes.for_disk(&self.router)? else {
            return Ok(());
        };
        let result = self.router.commit(&partition_key, changes).await;
        self.router.count_refused(result)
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
    /// takes now. Then the store is full until enough is deleted or moved to others.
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

    /// Moves everything out of the store with this number, and takes it off the list. Once this
    /// returns `Ok`, the database can be opened without its folder, and has to be. The folder
    /// can be deleted after the database is closed.
    ///
    /// Everything else goes on meanwhile. If the caller stops waiting, or the database is
    /// closed, what has moved stays where it is. Data may then move back by itself.
    ///
    /// If it fails at the very end, the store is empty but some folders may still list it. Nothing
    /// moves back then. Calling this again finishes it. If the database is closed before that, it can
    /// be that it only opens without the folder.
    ///
    /// # Errors
    ///
    /// * [`Error::StoreFull`]: the others do not have enough room.
    /// * [`Error::Invalid`]: there is no such store, or it is the last one.
    /// * [`Error::Missing`]: this is not possible while a store is missing.
    /// * [`Error::Damaged`], [`Error::Unavailable`] or [`Error::Io`]: something could not be
    ///   read or written.
    pub async fn drain(&self, store: u32) -> Result<(), Error> {
        self.router.numbered(store)?;
        if let Some(missing) = self.router.missing().first() {
            return Err(Error::Missing(*missing));
        }
        let list = self.router.list().await;
        if list.is_removed(store) {
            return Ok(());
        }
        let is_last = list.is_last(store);
        drop(list);
        let (Some(mover), false) = (&self.mover, is_last) else {
            return Err(Error::Invalid("the last store cannot be removed"));
        };
        mover.signal().drain(store).await.map_err(|_| no_answer())?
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
    /// reads and uploads that have begun, if they still need the disk.
    ///
    /// Dropping the database does the same in the background, but then reads and uploads that have
    /// begun keep the folders locked until they end. No confirmed commit is lost either way, but
    /// only after `close` is it certain that the folders can be opened again.
    pub async fn close(mut self) {
        if let Some(mover) = self.mover.take() {
            // It finishes the step that it is at.
            let (ended, result) = oneshot::channel();
            let end = move || {
                mover.end();
                let _ = ended.send(());
            };
            let thread = thread::Builder::new().name("staticdb-close".to_owned());
            if thread.spawn(end).is_ok() {
                let _ = result.await;
            }
        }
        // If a collection is just being created, that is finished first.
        let list = self.router.list().await;
        self.router.end();
        drop(list);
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
