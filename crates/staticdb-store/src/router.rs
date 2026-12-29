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
use tokio::sync::{self, oneshot, watch};

use crate::changes::Common;
use crate::collections::{CollectionNo, Collections, Entry, Keys, check_name};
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
    /// The one that is being deleted right now. Commits to it wait until that is decided.
    closing: watch::Sender<Option<CollectionNo>>,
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
            closing: watch::Sender::default(),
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

    /// Changes the list of collections. It has a thread of its own for that, because it waits for the
    /// disks. So it is finished even if the caller stops waiting.
    async fn change_list<T: Send + 'static>(
        self: &Arc<Self>,
        change: impl FnOnce(&Self, &mut List) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let mut list = Arc::clone(&self.list).lock_owned().await;
        let router = Arc::clone(self);
        let (reply, result) = oneshot::channel();
        let work = move || {
            let result = match router.stores.iter().any(|store| store.is_stopped()) {
                true => Err(Error::Unavailable),
                false => change(&router, &mut list),
            };
            // Whoever gets the answer can close the database right after it.
            drop((list, router));
            // The caller may have stopped waiting.
            let _ = reply.send(result);
        };
        let thread = thread::Builder::new().name("staticdb-collections".to_owned());
        let started = thread.spawn(work);
        started.map_err(|error| Error::NotSaved(Arc::new(error)))?;
        result.await.map_err(|_| no_answer())?
    }

    /// Creates a collection, or finds the one that is there.
    pub async fn create_collection(
        self: &Arc<Self>,
        name: &str,
        keys: Keys,
    ) -> Result<Entry, Error> {
        check_name(name).map_err(Error::Invalid)?;
        if let Some(entry) = self.collections.find(name) {
            return entry.check_keys(keys).map(|()| entry);
        }
        let name = name.to_owned();
        self.change_list(move |router, list| router.create_now(list, &name, keys))
            .await
    }

    fn create_now(&self, list: &mut List, name: &str, keys: Keys) -> Result<Entry, Error> {
        // Somebody else may have created it meanwhile.
        if let Some(entry) = self.collections.find(name) {
            return entry.check_keys(keys).map(|()| entry);
        }
        list.create(name, keys)?;
        self.use_list(list);
        Ok(self.collections.find(name).expect("it is in the list"))
    }

    /// Deletes a collection. Gives `false` if there is none.
    pub async fn delete_collection(self: &Arc<Self>, name: &str) -> Result<bool, Error> {
        let name = name.to_owned();
        self.change_list(move |router, list| router.delete_now(list, &name))
            .await
    }

    fn delete_now(&self, list: &mut List, name: &str) -> Result<bool, Error> {
        let entry = list.find(name).cloned();
        // From here on, commits to it wait. All that came before are in the queues of the stores.
        let number = entry.as_ref().map(|entry| entry.number);
        self.closing.send_replace(number);
        let result = list.delete(name);
        if let Some(entry) = entry
            && list.find(name).is_none()
        {
            // Even if that failed, it can be gone after the next opening.
            entry.set_deleted();
            self.collections.remove(name);
        }
        self.closing.send_replace(None);
        if result.is_ok() {
            self.use_list(list);
        }
        result
    }

    /// Every disk has this list now.
    fn use_list(&self, list: &List) {
        self.collections.set(list.collections());
        let (number, is_needed) = list.needed();
        for store in &self.stores {
            store.clear_out(number, Arc::clone(&is_needed));
        }
    }

    /// Waits until no collection is being created or deleted any more.
    pub async fn finish_list(&self) {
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

    /// Saves a commit in the store that has its partition key. Once it is in the queue there, it is
    /// saved even if the caller stops waiting.
    pub async fn commit(&self, common: Common, mut changes: Changes) -> Result<(), Error> {
        if changes.largest() > self.largest_value {
            return Err(VALUE_TOO_LARGE);
        }
        let store = self.store_for(&common.partition_key)?;
        store
            .prepare(&mut changes, &self.stores, &self.buffers)
            .await?;
        let result = loop {
            let place = store.place().await?;
            let number = {
                // As long as this is held, nobody can begin to delete something. There is no `await` in
                // here, because the program may never go on with this commit.
                let closing = self.closing.borrow();
                match *closing {
                    Some(number) if common.collections.contains_key(&number) => number,
                    _ => {
                        let mut collections = common.collections.values();
                        collections.try_for_each(Entry::check_changes)?;
                        break store.send(changes, place);
                    }
                }
            };
            // Others can have the place meanwhile.
            drop(place);
            let mut closing = self.closing.subscribe();
            // The other end belongs to the router, so there is always an answer.
            let _ = closing.wait_for(|now| *now != Some(number)).await;
        };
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
