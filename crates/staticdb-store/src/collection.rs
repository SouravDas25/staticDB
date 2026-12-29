//! A collection as programs use it.

use std::fmt;
use std::sync::{Arc, Weak};

use tokio::io::AsyncRead;

use crate::address::{Address, Part, partition_key};
use crate::changes::Changes;
use crate::collections::{Entry, Kind};
use crate::listing::List;
use crate::problems::{VALUE_TOO_LARGE, in_store};
use crate::router::Router;
use staticdb_disk::{Checks, Upload, ValueStream};
use staticdb_types::{Error, Version};

/// A collection of objects, like a table.
///
/// It does not keep the database open. After closing, everything gives [`Error::Unavailable`]. Once
/// the collection is deleted, everything gives [`Error::Invalid`], also if there is a new one with
/// the same name. Only a stream that somebody reads already goes on.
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

    pub(crate) fn router(&self) -> Result<Arc<Router>, Error> {
        self.entry.check_exists()?;
        self.router.upgrade().ok_or(Error::Unavailable)
    }

    /// The name that it was created with.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    /// What was decided when it was created.
    #[must_use]
    pub const fn kind(&self) -> &Kind {
        &self.entry.kind
    }

    /// The object at this address, or `None` if there is none. The whole value is read into memory.
    pub async fn get(&self, address: impl Into<Address<'_>>) -> Result<Option<Arc<[u8]>>, Error> {
        let found = self.get_with_version(address).await?;
        Ok(found.map(|(value, _)| value))
    }

    /// The same, and which version of the object it is. See [`Changes::check`].
    pub async fn get_with_version(
        &self,
        address: impl Into<Address<'_>>,
    ) -> Result<Option<(Arc<[u8]>, Version)>, Error> {
        let key = address.into().key_in(&self.entry)?;
        let router = self.router()?;
        let store = router.store_for(partition_key(&key))?;
        let found = store.get_with_version(&key).await;
        // If it was deleted meanwhile, the object can be gone although it was never deleted itself.
        self.entry.check_exists()?;
        found.map_err(|error| in_store(error, store.number()))
    }

    /// Which version there is at this address. Its value is not read.
    async fn version(&self, address: Address<'_>) -> Result<Option<Version>, Error> {
        let key = address.key_in(&self.entry)?;
        let router = self.router()?;
        let store = router.store_for(partition_key(&key))?;
        let mut check = Checks::new();
        check.add(&key, None)?;
        let looked = store.look_up(&Arc::new(check)).await;
        self.entry.check_exists()?;
        let looked = looked.map_err(|error| in_store(error, store.number()))?;
        Ok(looked.versions()[0])
    }

    /// Whether there is an object at this address. Its value is not read.
    pub async fn exists(&self, address: impl Into<Address<'_>>) -> Result<bool, Error> {
        Ok(self.version(address.into()).await?.is_some())
    }

    /// Deletes the object at this address, and says whether there was one. This is a commit of its own,
    /// see [`Database::commit`](crate::Database::commit).
    pub async fn delete(&self, address: impl Into<Address<'_>>) -> Result<bool, Error> {
        let address = address.into();
        while let Some(version) = self.version(address).await? {
            let mut changes = Changes::new();
            changes.check(self, address, version)?;
            changes.delete(self, address)?;
            match self.commit(changes).await {
                // Somebody else has saved or deleted it meanwhile.
                Err(Error::Changed) => {}
                result => return result.map(|()| true),
            }
        }
        Ok(false)
    }

    /// The value at this address as a stream. It waits if too many streams of large values are
    /// open.
    pub async fn get_stream(
        &self,
        address: impl Into<Address<'_>>,
    ) -> Result<Option<ValueStream>, Error> {
        let key = address.into().key_in(&self.entry)?;
        let router = self.router()?;
        let store = router.store_for(partition_key(&key))?;
        let found = store.get_stream(&key, router.buffers()).await;
        self.entry.check_exists()?;
        found.map_err(|error| in_store(error, store.number()))
    }

    /// Writes a value to the disk while it arrives. It belongs to no object until it is committed
    /// with [`Changes::set_uploaded`].
    ///
    /// The address says on which disk it is written. If the value is committed for another one
    /// after all, it may have to be copied. With the size, there is certain to be room for all of
    /// it, and an upload that ends too early is noticed.
    ///
    /// Unless the size is known to be small, it waits if too many streams are open. If it fails or
    /// the caller stops waiting, nothing is left behind.
    pub async fn upload(
        &self,
        address: impl Into<Address<'_>>,
        input: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<Upload, Error> {
        let key = address.into().key_in(&self.entry)?;
        let router = self.router()?;
        if size.is_some_and(|size| size > router.largest_value()) {
            return Err(VALUE_TOO_LARGE);
        }
        let store = router.store_for(partition_key(&key))?;
        let upload = store.upload(input, size, router.largest_value(), router.buffers());
        router.count_refused(upload.await)
    }

    /// Everything with this partition key, sorted by ID, or everything in the collection.
    ///
    /// What is there all the time comes exactly once. What is saved or deleted meanwhile can be in the
    /// list or not, always with a value that it had during the list. Text and bytes are sorted by their
    /// bytes. Without a partition key, all of the database is read, one folder after the other, and
    /// the order means nothing.
    ///
    /// Nothing is read before the first [`List::next`].
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`]: the collection has no partition keys, or this is not one that it can have, or
    ///   the collection was deleted.
    /// * [`Error::TooLarge`]: the partition key is too long.
    /// * [`Error::Unavailable`]: the folder with this partition key is missing, or any folder for
    ///   everything, or the database is closed.
    pub fn list(&self, partition_key: Option<Part<'_>>) -> Result<List, Error> {
        List::new(self, partition_key)
    }

    /// The same as [`Database::commit`](crate::Database::commit), also for changes in other
    /// collections.
    pub async fn commit(&self, changes: Changes) -> Result<(), Error> {
        let router = self.router.upgrade().ok_or(Error::Unavailable)?;
        router.commit(changes).await
    }
}

impl fmt::Debug for Collection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Collection");
        out.field("name", &self.name()).field("kind", self.kind());
        out.finish_non_exhaustive()
    }
}
