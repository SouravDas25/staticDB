//! Finds the store for everything that has to be read or saved, and is what all parts of an open
//! database share.
//!
//! All changes of a commit have the same partition key, so they are always in one store, which saves
//! the commit on its own.

use std::io;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crate::problems::{VALUE_TOO_LARGE, in_store, no_answer};
use tokio::sync::{self, OwnedMutexGuard, oneshot, watch};

use crate::changes::{self, Common};
use crate::collections::{CollectionNo, Collections, Entry, Kind, check_name};
use crate::members::List;
use crate::opening::Opened;
use crate::partitions::Table;
use staticdb_disk::{BufferPool, Changes, Checks, Looked, Store, Tried};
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
    /// Which collections there are, on the disks. It is locked while they are written, and gone once
    /// the database is closed. So nobody can write them after that.
    list: Arc<sync::Mutex<Option<List>>>,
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
            list: Arc::new(sync::Mutex::new(Some(opened.list))),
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
        let list = Arc::clone(&self.list).lock_owned().await;
        let list = OwnedMutexGuard::try_map(list, Option::as_mut);
        let mut list = list.map_err(|_| Error::Unavailable)?;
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
        kind: &Kind,
    ) -> Result<Entry, Error> {
        let checked = check_name(name).and_then(|()| kind.check());
        checked.map_err(Error::Invalid)?;
        self.check_running()?;
        if let Some(entry) = self.collections.find(name) {
            return entry.check_kind(kind).map(|()| entry);
        }
        let (name, kind) = (name.to_owned(), kind.clone());
        self.change_list(move |router, list| router.create_now(list, &name, &kind))
            .await
    }

    fn create_now(&self, list: &mut List, name: &str, kind: &Kind) -> Result<Entry, Error> {
        // Somebody else may have created it meanwhile.
        if let Some(entry) = self.collections.find(name) {
            return entry.check_kind(kind).map(|()| entry);
        }
        list.create(name, kind)?;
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

    /// Waits until no collection is being created or deleted any more, and then ends.
    pub async fn finish(&self) {
        self.list.lock().await.take();
        self.end();
    }

    /// From now on, nothing begins any more. Every commit is in the queue of its store by now, or never
    /// gets there.
    pub fn end(&self) {
        self.has_ended.store(true, Ordering::Release);
        // This waits until nobody is in the middle of [`Router::send`]. Whoever comes there later can
        // see that it has ended.
        self.closing.send_replace(None);
    }

    pub fn check_running(&self) -> Result<(), Error> {
        match self.has_ended.load(Ordering::Acquire) {
            true => Err(Error::Unavailable),
            false => Ok(()),
        }
    }

    pub fn stores(&self) -> &[Arc<Store>] {
        &self.stores
    }

    pub fn numbered(&self, store_no: u32) -> Result<&Arc<Store>, Error> {
        let mut stores = self.stores.iter();
        let store = stores.find(|store| store.number() == store_no);
        store.ok_or(Error::Invalid("there is no store with this number"))
    }

    /// The numbers of all stores. None of them can be missing.
    pub fn all_stores(&self) -> Result<RangeInclusive<u32>, Error> {
        self.check_running()?;
        match (self.missing.is_empty(), self.stores.last()) {
            (true, Some(last)) => Ok(1..=last.number()),
            _ => Err(Error::Unavailable),
        }
    }

    /// The store that has everything with this partition key.
    pub fn store_for(&self, partition_key: &[u8]) -> Result<&Arc<Store>, Error> {
        self.check_running()?;
        Ok(&self.stores[self.table.find(partition_key)?])
    }

    /// Until this is dropped, it is as if somebody was just about to send a commit.
    #[cfg(test)]
    pub fn sending(&self) -> watch::Ref<'_, Option<CollectionNo>> {
        self.closing.borrow()
    }

    #[cfg(test)]
    pub fn partition(&self, partition_key: &[u8]) -> staticdb_types::Partition {
        self.table.partition(partition_key)
    }

    /// Saves a commit in the store that has its partition key. Once it is in the queue there, it is
    /// saved even if the caller stops waiting.
    pub async fn commit(self: &Arc<Self>, changes: changes::Changes) -> Result<(), Error> {
        let Some((common, changes, checks)) = changes.for_disk(self)? else {
            return Ok(());
        };
        self.count_refused(self.save(common, changes, checks).await)
    }

    async fn save(
        &self,
        common: Common,
        mut changes: Changes,
        checks: Checks,
    ) -> Result<(), Error> {
        if changes.largest() > self.largest_value {
            return Err(VALUE_TOO_LARGE);
        }
        let store = self.store_for(&common.partition_key)?;
        store
            .prepare(&mut changes, &self.stores, &self.buffers)
            .await?;
        let checks = Arc::new(checks);
        loop {
            // If a collection is deleted meanwhile, this can be wrong. Then nothing is sent.
            let looked = store.look_up(&checks).await;
            let looked = looked.map_err(|error| in_store(error, store.number()))?;
            let result = self.send(store, &common, changes, looked).await?;
            match result.await.map_err(|_| no_answer())?? {
                Tried::Saved(_) => return Ok(()),
                Tried::LookAgain(back) => changes = back,
            }
        }
    }

    /// Puts a commit into the queue of its store. If one of its collections is being deleted, it first
    /// waits until that is decided.
    async fn send(
        &self,
        store: &Store,
        common: &Common,
        changes: Changes,
        looked: Looked,
    ) -> Result<oneshot::Receiver<Result<Tried, Error>>, Error> {
        loop {
            let place = store.place().await?;
            let number = {
                // As long as this is held, nobody can begin to delete something or close the database.
                // There is no `await` in here, because the program may never go on with this commit.
                let closing = self.closing.borrow();
                self.check_running()?;
                match *closing {
                    Some(number) if common.collections.contains_key(&number) => number,
                    _ => {
                        let mut collections = common.collections.values();
                        collections.try_for_each(Entry::check_changes)?;
                        return Ok(store.send(changes, looked, place));
                    }
                }
            };
            // Others can have the place meanwhile.
            drop(place);
            let mut closing = self.closing.subscribe();
            // The other end belongs to the router, so there is always an answer.
            let _ = closing.wait_for(|now| *now != Some(number)).await;
        }
    }

    /// If there was no room, the store looks for some.
    pub fn count_refused<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(Error::StoreFull(store_no)) = result
            && let Ok(store) = self.numbered(store_no)
        {
            store.was_refused();
        }
        result
    }
}
