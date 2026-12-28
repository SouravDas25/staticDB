//! A database: several stores, usually one on each SSD, that are used as one.
//!
//! This is what programs use. Which store gets what is decided by the [`Router`].

#[cfg(test)]
pub(crate) mod tests;

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use crate::options::{Folder, Options, Settings};
use crate::problems::{VALUE_TOO_LARGE, in_store, no_answer};
use tokio::io::AsyncRead;
use tokio::sync::oneshot;

use crate::collection::Collection;
use crate::collections::Keys;
use crate::mover::Mover;
use crate::opening::{Source, open_stores};
use crate::router::Router;
use staticdb_disk::{BufferPool, Changes, Found, Recovery, Status, Upload, ValueStream};
use staticdb_files::RealDisk;
use staticdb_types::{Error, Object};

/// An open database.
///
/// It works with any async runtime. To use it from several tasks, put it in an [`Arc`].
///
/// ```no_run
/// # use staticdb_store as staticdb;
/// # async fn example() -> Result<(), staticdb::Error> {
/// use staticdb::{Changes, Database, DataType};
///
/// let database = Database::open("my-data").await?;
///
/// let mut changes = Changes::new();
/// changes.set("user1", *b"Ana", DataType::label("text/plain")?)?;
/// changes.delete("user2")?;
/// database.commit(changes).await?;
///
/// let user = database.get("user1").await?.expect("it was just saved");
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
    /// * [`Error::NotSaved`]: nothing has changed, and it is safe to try again.
    /// * [`Error::ResultUnknown`]: it is not there now, but it can be there later, at the latest
    ///   once the database was opened again. Creating the same one again finishes it.
    /// * [`Error::Missing`]: this is not possible while a store is missing.
    /// * [`Error::Unavailable`]: nothing has changed. A flush has failed before, so the database
    ///   has to be opened again.
    /// * [`Error::TooLarge`]: there are a million collections already.
    pub async fn create_collection(&self, name: &str, keys: Keys) -> Result<Collection, Error> {
        let entry = self.router.create_collection(name, keys).await?;
        Ok(Collection::new(entry))
    }

    /// The collection with this name, if there is one. It only looks in memory.
    #[must_use]
    pub fn collection(&self, name: &str) -> Option<Collection> {
        let entry = self.router.collections().find(name)?;
        Some(Collection::new(entry))
    }

    /// All collections, in the order of their names.
    #[must_use]
    pub fn collections(&self) -> Vec<Collection> {
        let all = self.router.collections().all().into_iter();
        all.map(Collection::new).collect()
    }

    /// Saves all of these changes together or none of them, whichever folders they are in.
    /// Once it returns `Ok`, they survive a crash or power cut.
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
    /// * [`Error::Invalid`]: a value was uploaded to another database.
    /// * [`Error::ResultUnknown`]: opening the database again shows whether it was saved.
    /// * [`Error::Unavailable`]: nothing changed. A folder is missing, or the database has to
    ///   be opened again.
    pub async fn commit(&self, changes: Changes) -> Result<(), Error> {
        let result = self.router.commit(changes).await;
        self.router.count_refused(result)
    }

    /// Reads a value from this stream and writes it to the disk while it arrives, so it
    /// never has to fit in memory. It belongs to no key until it is committed with
    /// [`Changes::set_uploaded`].
    ///
    /// The key says on which disk it is written. If the value is committed for another key
    /// after all, it may have to be copied.
    ///
    /// Give the size if it is known. Then there is certain to be room for all of it, and an
    /// upload that ends too early is noticed.
    ///
    /// Unless the size is known to be under 255 KiB, it waits if too many streams are open. See
    /// [`Options::stream_memory`].
    ///
    /// If this fails or the caller stops waiting, nothing is left behind.
    ///
    /// ```no_run
    /// # use staticdb_store as staticdb;
    /// # async fn example(database: staticdb::Database) -> Result<(), staticdb::Error> {
    /// # let video: &[u8] = &[];
    /// use staticdb::{Changes, DataType};
    ///
    /// let value = database.upload("video1", video, None).await?;
    /// let mut changes = Changes::new();
    /// changes.set_uploaded("video1", value, DataType::label("video/mp4")?)?;
    /// database.commit(changes).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::Input`]: the stream could not be read.
    /// * [`Error::Invalid`]: the value does not have the size that was given, or this can never
    ///   be a key.
    /// * [`Error::TooLarge`]: it is over the limit for one value.
    /// * [`Error::StoreFull`]: there is no room for it.
    /// * [`Error::NotSaved`]: it could not be written. It is safe to try again.
    /// * [`Error::Unavailable`]: a folder is missing, or the database has to be opened again.
    pub async fn upload(
        &self,
        key: impl AsRef<[u8]>,
        input: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<Upload, Error> {
        let router = &self.router;
        let store = router.store_of(key.as_ref())?;
        if size.is_some_and(|size| size > router.largest_value()) {
            return Err(VALUE_TOO_LARGE);
        }
        let upload = store.upload(input, size, router.largest_value(), router.buffers());
        router.count_refused(upload.await)
    }

    /// The object of this key, or `None` if there is none. It never waits for commits. The key
    /// can be text or any other bytes.
    ///
    /// The whole value is read into memory. See [`Database::get_stream`] for large ones.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: this can never be a key.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other keys
    ///   can still be read.
    /// * [`Error::Unavailable`]: the folder that has the key is missing, or nobody can tell
    ///   whether its last change was saved.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Object>, Error> {
        self.find(key.as_ref()).await
    }

    async fn find(&self, key: &[u8]) -> Result<Option<Object>, Error> {
        let mut route = self.router.route(key)?;
        loop {
            let store = self.router.next_store(&mut route)?;
            let found = store.get(key).await;
            let found = found.map_err(|error| in_store(error, store.number()))?;
            if let Found::Here(object) = found {
                return Ok(object);
            }
        }
    }

    /// The value of this key as a stream, or `None` if there is none. Large values are read
    /// bit by bit, so they never have to fit in memory.
    ///
    /// It waits if too many streams of large values are open. See
    /// [`Options::stream_memory`].
    ///
    /// # Errors
    ///
    /// The same as for [`Database::get`].
    pub async fn get_stream(&self, key: impl AsRef<[u8]>) -> Result<Option<ValueStream>, Error> {
        self.find_stream(key.as_ref()).await
    }

    async fn find_stream(&self, key: &[u8]) -> Result<Option<ValueStream>, Error> {
        let mut route = self.router.route(key)?;
        loop {
            let store = self.router.next_store(&mut route)?;
            let found = store.get_stream(key, self.router.buffers()).await;
            let found = found.map_err(|error| in_store(error, store.number()))?;
            if let Found::Here(value) = found {
                return Ok(value);
            }
        }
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
        if self.router.is_removed(store) {
            return Ok(());
        }
        let is_last = self.router.is_last(store);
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
        all.ignored_bytes = self.router.collections().ignored_bytes();
        for store in self.router.stores() {
            let one = store.recovery();
            all.commits += one.commits;
            all.ignored_bytes += one.ignored_bytes;
        }
        all
    }

    /// Saves the commits that are waiting and unlocks the folders.
    ///
    /// Dropping the database does the same in the background. No confirmed commit is lost
    /// either way, but only after `close` is it certain that the folders can be opened
    /// again.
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
        self.router.close_lists().await;
        let stores = self.router.stores().iter();
        let closed: Vec<_> = stores.filter_map(|store| store.close()).collect();
        drop(self);
        for closed in closed {
            // It fails only if the thread panicked, and then it is gone as well.
            let _ = closed.await;
        }
    }
}
