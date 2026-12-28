//! Finds the store for everything that has to be read or saved, and is what all parts of an open
//! database share.
//!
//! All changes of a commit have the same partition key, so they are in one partition. It is always
//! in one store, which saves the commit on its own. Only a partition that moves needs two stores at
//! the same time. They hand it over with a joint commit, which both save or none.

use std::io;
use std::ops::RangeInclusive;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread;

use crate::problems::{VALUE_TOO_LARGE, no_answer, wrong};
use tokio::sync::{self, Notify, oneshot};

use crate::collections::{Collections, Entry, Keys, Lists, check_name};
use crate::members::{self, StoreFile};
use crate::opening::Opened;
use crate::partitions::{Partitioner, Table};
use staticdb_disk::{BufferPool, Changes, QueuePlace, Store, Ticket};
use staticdb_joint::{JointHead, JointNo, Reply, Then};
use staticdb_types::{Error, Partition};

/// What everybody shares who works for the database.
pub(crate) struct Router {
    /// In the order of their numbers.
    stores: Vec<Arc<Store>>,
    missing: Vec<u32>,
    partitioner: Box<dyn Partitioner>,
    routing: RwLock<Routing>,
    /// Told when partitions that were closed for writes are open again.
    reopened: Notify,
    /// The number of the last joint commit. Only the mover makes them, one after the other.
    last_joint: Mutex<JointNo>,
    largest_value: u64,
    /// The memory for all streams.
    buffers: Arc<BufferPool>,
    list: Mutex<StoreList>,
    collections: Collections,
    /// The files with the list of collections. Only one is created at a time.
    lists: Arc<sync::Mutex<Lists>>,
}

/// Which stores belong to the database.
struct StoreList {
    /// The newest list that a `STORE` file can have. Stores that are not in it any more are empty.
    file: StoreFile,
    /// Every store in the list has it.
    is_everywhere: bool,
}

/// Where everything goes.
struct Routing {
    table: Table,
    /// Commits to these partitions wait, because they are moving to another store.
    closed: Option<RangeInclusive<u16>>,
    /// The database is closed. Nothing may begin any more, whoever still has a collection.
    has_ended: bool,
}

/// What one store has to do when partitions move, as a place in the list of stores.
pub(crate) type Part = (usize, Changes);

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing panics while it holds one of these locks.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Router {
    /// Starts the threads of all stores.
    pub fn start(
        opened: Opened,
        largest_value: u64,
        buffers: Arc<BufferPool>,
    ) -> Result<Self, Error> {
        let is_complete = opened.missing.is_empty();
        let territories = opened.stores.iter();
        let territories = territories.map(|(store, _)| (store.number(), store.territory()));
        let table = Table::new(territories, is_complete)?;
        let start = |(store, recovery)| Store::start(store, recovery).map(Arc::new);
        let stores = opened.stores.into_iter().map(start);
        let stores = stores.collect::<io::Result<_>>()?;
        let missing = opened.missing.first().copied();
        let (collections, lists) = opened.collections.finish(missing);
        Ok(Self {
            stores,
            missing: opened.missing,
            partitioner: opened.partitioner,
            routing: RwLock::new(Routing {
                table,
                closed: None,
                has_ended: false,
            }),
            reopened: Notify::new(),
            last_joint: Mutex::new(JointNo {
                opening: opened.opening,
                count: 0,
            }),
            largest_value,
            buffers,
            list: Mutex::new(StoreList {
                file: opened.file,
                is_everywhere: true,
            }),
            collections,
            lists: Arc::new(sync::Mutex::new(lists)),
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
        if let Some(entry) = self.collections.find_with(name, keys)? {
            return Ok(entry);
        }
        let mut lists = Arc::clone(&self.lists).lock_owned().await;
        let (router, name) = (Arc::clone(self), name.to_owned());
        let (reply, result) = oneshot::channel();
        let create = move || {
            let result = router.create_now(&mut lists, &name, keys);
            // Whoever gets the answer can close the database right after it.
            drop((lists, router));
            // The caller may have stopped waiting.
            let _ = reply.send(result);
        };
        let thread = thread::Builder::new().name("staticdb-collections".to_owned());
        let started = thread.spawn(create);
        started.map_err(|error| Error::NotSaved(Arc::new(error)))?;
        result.await.map_err(|_| no_answer())?
    }

    fn create_now(&self, lists: &mut Lists, name: &str, keys: Keys) -> Result<Entry, Error> {
        // Somebody else may have created it meanwhile.
        if let Some(entry) = self.collections.find_with(name, keys)? {
            return Ok(entry);
        }
        // A missing store is the more useful reason. Others can have stopped because of it.
        let is_stopped = |store_no| {
            self.numbered(store_no)
                .is_ok_and(|store| store.is_stopped())
        };
        if self.missing.is_empty() && lists.stores().any(is_stopped) {
            return Err(Error::Unavailable);
        }
        self.collections.create(lists, name, keys)
    }

    /// Waits until the collection that is just being created is finished, and closes the lists.
    pub async fn close_lists(&self) {
        self.lists.lock().await.close();
    }

    /// Whether this is the only store that belongs to the database.
    pub fn is_last(&self, store_no: u32) -> bool {
        let list = lock(&self.list);
        list.file.members.stores.len() == 1 && list.file.has(store_no)
    }

    fn routing(&self) -> RwLockReadGuard<'_, Routing> {
        self.routing.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn change_routing(&self) -> RwLockWriteGuard<'_, Routing> {
        self.routing.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// From now on, nothing begins any more. All commits that were not refused are in the queues of
    /// their stores by then.
    pub fn end(&self) {
        self.change_routing().has_ended = true;
        self.reopened.notify_waiters();
    }

    pub fn stores(&self) -> &[Arc<Store>] {
        &self.stores
    }

    /// Lets commits to these partitions wait until the result is dropped.
    pub fn close(&self, partitions: RangeInclusive<u16>) -> impl Drop + '_ {
        struct Closed<'a>(&'a Router);
        impl Drop for Closed<'_> {
            fn drop(&mut self) {
                self.0.change_routing().closed = None;
                self.0.reopened.notify_waiters();
            }
        }
        self.change_routing().closed = Some(partitions);
        Closed(self)
    }

    /// Puts a commit into the queue of one store, whatever is closed.
    pub fn send_alone(&self, at: usize, changes: Changes, reply: Reply) {
        self.stores[at].send(changes, Ticket::Own(reply), None);
    }

    /// Lets these partitions move to another store with a joint commit. New commits go there from
    /// the moment on when readers find them there.
    pub fn hand_over(
        self: &Arc<Self>,
        parts: Vec<Part>,
        partitions: RangeInclusive<u16>,
        to: usize,
        reply: Reply,
    ) {
        // The stores can keep this for long if the move fails, and must not keep themselves open.
        let router = Arc::downgrade(self);
        let then = move || {
            if let Some(router) = router.upgrade() {
                router.change_routing().table.give(partitions, to);
            }
        };
        self.start_joint(parts, reply, Box::new(then));
    }

    /// Puts all parts of a joint commit into the queues. `then` is done at the moment when readers
    /// can see it.
    fn start_joint(&self, parts: Vec<Part>, reply: Reply, then: Then) {
        let stores = || parts.iter().map(|(at, _)| &self.stores[*at]);
        let numbers = stores().map(|store| store.number()).collect();
        let wake = stores().map(|store| store.wake()).collect();
        let mut last = lock(&self.last_joint);
        last.count += 1;
        let head = JointHead {
            number: *last,
            stores: numbers,
        };
        let tickets = Ticket::joint(head, wake, reply, Some(then));
        for ((at, changes), ticket) in parts.into_iter().zip(tickets) {
            self.stores[at].send(changes, ticket, None);
        }
    }

    /// Whether this store was emptied and taken off the list. It can also be that only some disks have
    /// that list. After a crash, the newest one is right, so the store may not get anything any more.
    pub fn is_leaving(&self, store_no: u32) -> bool {
        !lock(&self.list).file.has(store_no)
    }

    /// Whether all disks agree on that.
    pub fn is_removed(&self, store_no: u32) -> bool {
        let list = lock(&self.list);
        list.is_everywhere && !list.file.has(store_no)
    }

    /// Takes a store without keys off the list of all stores. If this fails, it can be tried again.
    pub fn remove(&self, store_no: u32) -> Result<(), Error> {
        // Every other store writes down how the last joint commits with this one ended. Nobody
        // can ask it later. A commit without changes does that.
        let others = || {
            let stores = self.stores.iter().enumerate();
            stores.filter(|(_, store)| store.number() != store_no)
        };
        let mut results = Vec::with_capacity(self.stores.len());
        for (at, _) in others().filter(|(_, store)| !self.is_leaving(store.number())) {
            let (reply, result) = oneshot::channel();
            self.send_alone(at, Changes::new(), reply);
            results.push(result);
        }
        for result in results {
            result.blocking_recv().map_err(|_| no_answer())??;
        }
        // Meanwhile, no collection is created. After this, the store does not get any new ones.
        let mut lists = self.lists.blocking_lock();
        let mut list = lock(&self.list);
        if list.file.has(store_no) {
            // This comes first. As soon as one disk has the new list, whatever this store got after
            // that would be lost.
            list.file.members.version += 1;
            let stores = &mut list.file.members.stores;
            stores.retain(|(number, _)| *number != store_no);
            list.is_everywhere = false;
        }
        for (_, store) in others() {
            if list.file.has(store.number()) {
                if store.is_stopped() {
                    return Err(Error::Unavailable);
                }
                members::write(&**store.files(), store.number(), &list.file)?;
            }
        }
        list.is_everywhere = true;
        lists.keep_stores(|number| list.file.has(number));
        Ok(())
    }

    pub fn numbered(&self, store_no: u32) -> Result<&Arc<Store>, Error> {
        let mut stores = self.stores.iter();
        let store = stores.find(|store| store.number() == store_no);
        store.ok_or(Error::Invalid("there is no store with this number"))
    }

    /// Saves a commit in the store that has this partition key.
    pub async fn commit(&self, partition_key: &[u8], mut changes: Changes) -> Result<(), Error> {
        if changes.largest() > self.largest_value {
            return Err(VALUE_TOO_LARGE);
        }
        let partition = self.partitioner.partition(partition_key);
        loop {
            let at = self.routing().find(partition)?;
            let store = &self.stores[at];
            // If the partition has moved since the last round, this copies large values.
            store
                .prepare(&mut changes, &self.stores, &self.buffers)
                .await?;
            let place = store.place().await?;
            // It has to listen before it looks, or it could miss that the partition is open again.
            let mut reopened = pin!(self.reopened.notified());
            reopened.as_mut().enable();
            match self.send(changes, place, partition, at)? {
                Sent::Waiting(result) => return result.await.map_err(|_| no_answer())?,
                Sent::Moved(back) => changes = back,
                Sent::Closed(back) => {
                    changes = back;
                    reopened.await;
                }
            }
        }
    }

    /// Puts a commit into the queue of this store, if it still has the partition. From then on, it is
    /// saved even if the caller stops waiting.
    fn send(
        &self,
        changes: Changes,
        place: QueuePlace,
        partition: Partition,
        at: usize,
    ) -> Result<Sent, Error> {
        // As long as this is locked, no partition can move, and none can be closed.
        let routing = self.routing();
        if routing.is_closed(partition) {
            return Ok(Sent::Closed(changes));
        }
        if routing.find(partition)? != at {
            return Ok(Sent::Moved(changes));
        }
        let (reply, result) = oneshot::channel();
        self.stores[at].send(changes, Ticket::Own(reply), Some(place));
        Ok(Sent::Waiting(result))
    }

    pub fn count_refused<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(Error::StoreFull(store_no)) = result
            && let Ok(store) = self.numbered(store_no)
        {
            store.was_refused();
        }
        result
    }

    /// Starts to look for the store that has this partition key.
    pub fn route(&self, partition_key: &[u8]) -> Route {
        Route {
            partition: self.partitioner.partition(partition_key),
            last_version: None,
        }
    }

    /// The store that has the partition now. If it says that it does not, the partition has just
    /// moved. By then, the table knows where to.
    pub fn next_store(&self, route: &mut Route) -> Result<&Arc<Store>, Error> {
        let routing = self.routing();
        let version = Some(routing.table.version());
        if route.last_version == version {
            return Err(wrong("no store has this key"));
        }
        route.last_version = version;
        Ok(&self.stores[routing.find(route.partition)?])
    }
}

impl Route {
    #[cfg(test)]
    pub const fn partition(&self) -> Partition {
        self.partition
    }
}

impl Routing {
    /// The store that has this partition, as a place in the list of stores.
    fn find(&self, partition: Partition) -> Result<usize, Error> {
        match self.has_ended {
            true => Err(Error::Unavailable),
            false => self.table.find(partition),
        }
    }

    fn is_closed(&self, partition: Partition) -> bool {
        let closed = self.closed.as_ref();
        closed.is_some_and(|closed| closed.contains(&partition.0))
    }
}

/// What became of the attempt to put a commit into a queue.
enum Sent {
    Waiting(oneshot::Receiver<Result<(), Error>>),
    /// Another store has the partition now.
    Moved(Changes),
    /// The partition is closed for a moment.
    Closed(Changes),
}

/// The way to the store that has a partition.
pub(crate) struct Route {
    partition: Partition,
    /// The version of the table that was used last.
    last_version: Option<u64>,
}
