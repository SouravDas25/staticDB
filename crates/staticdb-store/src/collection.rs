//! A collection as programs use it.

use std::fmt;
use std::sync::{Arc, Weak};

use tokio::io::AsyncRead;

use crate::address::Address;
use crate::collections::{Entry, Keys};
use crate::problems::{VALUE_TOO_LARGE, in_store};
use crate::router::Router;
use staticdb_disk::{Found, Upload, ValueStream};
use staticdb_types::{Error, Object};

/// A collection of objects, like a table. Made with [`Database::create_collection`] or found with
/// [`Database::collection`].
///
/// It says where an object is with an address. If the collection has [partition
/// keys](Keys::WithPartition), that is a partition key and a key, like `("user1", "order-17")`.
/// Otherwise, it is just the key. To change something, see [`Changes`].
///
/// Cloning it is cheap, and it can be kept for as long as the program likes. It does not keep the
/// database open. After [`Database::close`], everything gives [`Error::Unavailable`].
///
/// [`Database::create_collection`]: crate::Database::create_collection
/// [`Database::collection`]: crate::Database::collection
/// [`Database::close`]: crate::Database::close
/// [`Changes`]: crate::Changes
#[derive(Clone)]
pub struct Collection {
    router: Weak<Router>,
    entry: Entry,
}

impl Collection {
    pub(crate) fn new(router: &Arc<Router>, entry: Entry) -> Self {
        Self {
            router: Arc::downgrade(router),
            entry,
        }
    }

    pub(crate) const fn entry(&self) -> &Entry {
        &self.entry
    }

    /// Two collections are of the same database if this is the same.
    pub(crate) const fn database(&self) -> &Weak<Router> {
        &self.router
    }

    fn router(&self) -> Result<Arc<Router>, Error> {
        self.router.upgrade().ok_or(Error::Unavailable)
    }

    /// The name that it was created with.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    /// What its keys are made of.
    #[must_use]
    pub const fn keys(&self) -> Keys {
        self.entry.keys
    }

    /// The object at this address, or `None` if there is none. It never waits for commits.
    ///
    /// The whole value is read into memory. See [`Collection::get_stream`] for large ones.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: there can never be an object at this address.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other objects can still
    ///   be read.
    /// * [`Error::Unavailable`]: the folder that has the object is missing, nobody can tell whether
    ///   its last change was saved, or the database is closed.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, address: impl Into<Address<'_>>) -> Result<Option<Object>, Error> {
        let address = address.into();
        let key = address.key_in(&self.entry)?;
        let router = self.router()?;
        let mut route = router.route(address.partition_key());
        loop {
            let store = router.next_store(&mut route)?;
            let found = store.get(&key).await;
            let found = found.map_err(|error| in_store(error, store.number()))?;
            if let Found::Here(object) = found {
                return Ok(object);
            }
        }
    }

    /// The value at this address as a stream, or `None` if there is none. Large values are read
    /// bit by bit, so they never have to fit in memory.
    ///
    /// It waits if too many streams of large values are open. See
    /// [`Options::stream_memory`](crate::Options::stream_memory).
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::get`].
    pub async fn get_stream(
        &self,
        address: impl Into<Address<'_>>,
    ) -> Result<Option<ValueStream>, Error> {
        let address = address.into();
        let key = address.key_in(&self.entry)?;
        let router = self.router()?;
        let mut route = router.route(address.partition_key());
        loop {
            let store = router.next_store(&mut route)?;
            let found = store.get_stream(&key, router.buffers()).await;
            let found = found.map_err(|error| in_store(error, store.number()))?;
            if let Found::Here(value) = found {
                return Ok(value);
            }
        }
    }

    /// Reads a value from this stream and writes it to the disk while it arrives, so it
    /// never has to fit in memory. It belongs to no object until it is committed with
    /// [`Changes::set_uploaded`](crate::Changes::set_uploaded).
    ///
    /// The address says on which disk it is written. If the value is committed for another one
    /// after all, it may have to be copied.
    ///
    /// Give the size if it is known. Then there is certain to be room for all of it, and an
    /// upload that ends too early is noticed.
    ///
    /// Unless the size is known to be under 255 KiB, it waits if too many streams are open. See
    /// [`Options::stream_memory`](crate::Options::stream_memory).
    ///
    /// If this fails or the caller stops waiting, nothing is left behind.
    ///
    /// ```no_run
    /// # use staticdb_store as staticdb;
    /// # async fn example(database: staticdb::Database) -> Result<(), staticdb::Error> {
    /// # let video: &[u8] = &[];
    /// use staticdb::{Changes, DataType, Keys};
    ///
    /// let videos = database.create_collection("videos", Keys::Plain).await?;
    /// let value = videos.upload("beach.mp4", video, None).await?;
    /// let mut changes = Changes::new();
    /// changes.set_uploaded(&videos, "beach.mp4", value, DataType::label("video/mp4")?)?;
    /// database.commit(changes).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::Input`]: the stream could not be read.
    /// * [`Error::Invalid`]: the value does not have the size that was given, or there can never be
    ///   an object at this address.
    /// * [`Error::TooLarge`]: the value or the address is over its limit.
    /// * [`Error::StoreFull`]: there is no room for it.
    /// * [`Error::NotSaved`]: it could not be written. It is safe to try again.
    /// * [`Error::Unavailable`]: a folder is missing, or the database has to be opened again.
    pub async fn upload(
        &self,
        address: impl Into<Address<'_>>,
        input: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<Upload, Error> {
        let address = address.into();
        address.key_in(&self.entry)?;
        let router = self.router()?;
        if size.is_some_and(|size| size > router.largest_value()) {
            return Err(VALUE_TOO_LARGE);
        }
        let store = router.next_store(&mut router.route(address.partition_key()))?;
        let upload = store.upload(input, size, router.largest_value(), router.buffers());
        router.count_refused(upload.await)
    }
}

impl fmt::Debug for Collection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Collection");
        out.field("name", &self.name()).field("keys", &self.keys());
        out.finish_non_exhaustive()
    }
}
