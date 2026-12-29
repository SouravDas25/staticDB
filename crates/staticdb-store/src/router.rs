//! Finds the store for everything that has to be read or saved, and is what all parts of an open
//! database share.
//!
//! All changes of a commit have the same partition key, so they are always in one store, which saves
//! the commit on its own.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crate::problems::{VALUE_TOO_LARGE, no_answer};
use tokio::sync::{self, oneshot};

use crate::collections::{Collections, Entry, Keys, check_name};
use crate::members::List;
use crate::opening::Opened;
use crate::partitions::Table;
use staticdb_disk::{BufferPool, Changes, Store};
use staticdb_types::Error;

/// What everybody shares who works for the database.
pub(crate) struct Router {
    /// In the order of their numbers.
    stores: Vec<Arc<Store>>,
    missing: Vec<u32>,
    table: Table,
    /// The database is closed. Nothing may begin any more, whoever still has a collection.
    has_ended: AtomicBool,
    largest_value: u64,
    /// The memory for all streams.
    buffers: Arc<BufferPool>,
    /// Which collections there are, on the disks. It is locked while they are written.
    list: Arc<sync::Mutex<List>>,
    /// The collections that can be used.
    collections: Collections,
}

impl Router {
    /// Starts the threads of all stores.
    pub fn start(opened: Opened, largest_value: u64, buffers: Arc<BufferPool>) -> io::Result<Self> {
        let start = |(store, recovery)| Store::start(store, recovery).map(Arc::new);
        let stores = opened.stores.into_iter().map(start);
        let stores = stores.collect::<io::Result<_>>()?;
        let collections = Collections::default();
        collections.set(opened.list.collections());
        Ok(Self {
            stores,
            missing: opened.missing,
            table: opened.table,
            has_ended: AtomicBool::new(false),
            largest_value,
            buffers,
            collections,
            list: Arc::new(sync::Mutex::new(opened.list)),
        })
    }

    pub fn missing(&self) -> &[u32] {
        &self.missing
    }

    pub const fn largest_value(&self) -> u64 {
        self.largest_value
    }

    pub const fn buffers(&self) -> &Arc<BufferPool> {
        &self.buffers
    }

    pub const fn collections(&self) -> &Collections {
        &self.collections
    }

    /// Creates a collection, or finds the one that is there. It has a thread of its own for that,
    /// because it waits for the disks. So it is finished even if the caller stops waiting.
    pub async fn create_collection(
        self: &Arc<Self>,
        name: &str,
        keys: Keys,
    ) -> Result<Entry, Error> {
        check_name(name).map_err(Error::Invalid)?;
        if let Some(entry) = self.collections.find(name) {
            return entry.check_keys(keys).map(|()| entry);
        }
        let mut list = Arc::clone(&self.list).lock_owned().await;
        let (router, name) = (Arc::clone(self), name.to_owned());
        let (reply, result) = oneshot::channel();
        let create = move || {
            let result = router.create_now(&mut list, &name, keys);
            // Whoever gets the answer can close the database right after it.
            drop((list, router));
            // The caller may have stopped waiting.
            let _ = reply.send(result);
        };
        let thread = thread::Builder::new().name("staticdb-collections".to_owned());
        let started = thread.spawn(create);
        started.map_err(|error| Error::NotSaved(Arc::new(error)))?;
        result.await.map_err(|_| no_answer())?
    }

    fn create_now(&self, list: &mut List, name: &str, keys: Keys) -> Result<Entry, Error> {
        // Somebody else may have created it meanwhile.
        if let Some(entry) = self.collections.find(name) {
            return entry.check_keys(keys).map(|()| entry);
        }
        if self.stores.iter().any(|store| store.is_stopped()) {
            return Err(Error::Unavailable);
        }
        list.create(name, keys)?;
        self.collections.set(list.collections());
        Ok(self.collections.find(name).expect("it is in the list"))
    }

    /// Waits until no collection is being created any more.
    pub async fn finish_creating(&self) {
        drop(self.list.lock().await);
    }

    /// From now on, nothing begins any more.
    pub fn end(&self) {
        self.has_ended.store(true, Ordering::Release);
    }

    pub fn stores(&self) -> &[Arc<Store>] {
        &self.stores
    }

    pub fn numbered(&self, store_no: u32) -> Result<&Arc<Store>, Error> {
        let mut stores = self.stores.iter();
        let store = stores.find(|store| store.number() == store_no);
        store.ok_or(Error::Invalid("there is no store with this number"))
    }

    /// The store that has everything with this partition key.
    pub fn store_for(&self, partition_key: &[u8]) -> Result<&Arc<Store>, Error> {
        if self.has_ended.load(Ordering::Acquire) {
            return Err(Error::Unavailable);
        }
        Ok(&self.stores[self.table.find(partition_key)?])
    }

    #[cfg(test)]
    pub fn partition(&self, partition_key: &[u8]) -> staticdb_types::Partition {
        self.table.partition(partition_key)
    }

    /// Saves a commit in the store that has this partition key. Once it is in the queue there, it is
    /// saved even if the caller stops waiting.
    pub async fn commit(&self, partition_key: &[u8], mut changes: Changes) -> Result<(), Error> {
        if changes.largest() > self.largest_value {
            return Err(VALUE_TOO_LARGE);
        }
        let store = self.store_for(partition_key)?;
        store
            .prepare(&mut changes, &self.stores, &self.buffers)
            .await?;
        let place = store.place().await?;
        let result = store.send(changes, place);
        result.await.map_err(|_| no_answer())?
    }

    pub fn count_refused<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(Error::StoreFull(store_no)) = result
            && let Ok(store) = self.numbered(store_no)
        {
            store.was_refused();
        }
        result
    }
}
