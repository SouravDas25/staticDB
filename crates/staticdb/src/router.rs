//! Decides which store gets what: which one has a key, where the parts of a commit go, and in
//! which order.
//!
//! Every key belongs to one store. A commit is split by where its keys belong. If all of them
//! are in one store, that store saves it on its own. Otherwise it is a joint commit, which all
//! of its stores save together or not at all.

use std::collections::BTreeMap;
use std::io;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};

use tokio::sync::{Notify, Semaphore, oneshot};

use crate::database::Options;
use crate::members::{self, StoreFile};
use crate::opening::Opened;
use staticdb_engine::{Changes, Place, STREAM_MEMORY, Store, Ticket};
use staticdb_joint::{JointHead, JointNo, Reply, Then};
use staticdb_types::{Error, HashRange, KeyHash, KeyHasher, Territory, check_key};

pub(crate) const VALUE_TOO_LARGE: Error = Error::TooLarge("the value is too large");

/// What everybody shares who works for the database.
pub(crate) struct Router {
    /// In the order of their numbers.
    stores: Vec<Arc<Store>>,
    missing: Vec<u32>,
    hasher: KeyHasher,
    routing: RwLock<Routing>,
    /// Told when a range that was closed for writes is open again.
    reopened: Notify,
    /// The number of the last joint commit. It is locked while one is put into the queues of
    /// its stores. So all joint commits are in the same order in every queue, and two of them
    /// can never wait for each other.
    last_joint: Mutex<JointNo>,
    largest_value: u64,
    /// How many streams can still be opened, because each one takes some memory.
    streams: Arc<Semaphore>,
    /// What the `STORE` files say. Stores that are not in it any more are empty.
    file: Mutex<StoreFile>,
}

/// Where new commits go.
struct Routing {
    map: Map,
    /// Commits to these keys wait, because they are moving to another store.
    closed: Option<HashRange>,
}

/// Which store has which keys. It is only a copy of what the stores say themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Map {
    /// Where a range starts, and which store has it, as a place in the list of stores. It ends
    /// where the next one starts. `None` means that its store is missing.
    ranges: BTreeMap<KeyHash, Option<usize>>,
    /// It is another one after every change.
    version: u64,
}

/// The part of a commit for one store, as a place in the list of stores.
pub(crate) type Part = (usize, Changes);

impl Map {
    /// Puts together what each store has. Every hash needs exactly one store, unless one is
    /// missing.
    pub fn new(
        stores: impl Iterator<Item = Arc<Territory>>,
        is_complete: bool,
    ) -> Result<Self, Error> {
        let mut all: Vec<(HashRange, usize)> = Vec::new();
        for (at, territory) in stores.enumerate() {
            all.extend(territory.own.iter().map(|range| (range, at)));
        }
        all.sort_by_key(|(range, _)| range.first);
        let mut ranges = BTreeMap::new();
        let mut next = Some(0);
        for (range, at) in all {
            let start = next.filter(|next| *next <= range.first.0);
            let start = start.ok_or_else(|| wrong("two stores have the same keys"))?;
            if start < range.first.0 {
                ranges.insert(KeyHash(start), None);
            }
            ranges.insert(range.first, Some(at));
            next = range.last.0.checked_add(1);
        }
        if let Some(next) = next {
            ranges.insert(KeyHash(next), None);
        }
        if is_complete && ranges.values().any(Option::is_none) {
            return Err(wrong("no store has some of the keys"));
        }
        Ok(Self { ranges, version: 0 })
    }

    /// The store that has this key.
    pub fn find(&self, hash: KeyHash) -> Result<usize, Error> {
        let (_, store) = self
            .ranges
            .range(..=hash)
            .next_back()
            .expect("it covers all");
        store.ok_or(Error::Unavailable)
    }

    /// Notes that this store has these keys from now on.
    pub fn change(&mut self, range: HashRange, store: usize) {
        let after = range.last.0.checked_add(1).map(KeyHash);
        if let Some(after) = after {
            let (_, before) = self
                .ranges
                .range(..=after)
                .next_back()
                .expect("it covers all");
            let before = *before;
            self.ranges.insert(after, before);
        }
        self.ranges.retain(|first, _| !range.contains(*first));
        self.ranges.insert(range.first, Some(store));
        // Neighbours in the same store are one range.
        let mut last = None;
        self.ranges
            .retain(|_, store| last.replace(*store) != Some(*store));
        self.version += 1;
    }
}

pub(crate) fn wrong(problem: &'static str) -> Error {
    Error::damaged("MANIFEST", 0, problem)
}

/// The error if a thread was gone before it gave an answer. What it should have saved may be
/// there or not.
pub(crate) fn no_answer() -> Error {
    Error::ResultUnknown(Arc::new(io::Error::other(
        "a thread of the database stopped",
    )))
}

/// Says in which folder or store something was damaged.
pub(crate) fn name(error: Error, place: &str) -> Error {
    match error {
        Error::Damaged {
            file,
            position,
            problem,
        } => Error::Damaged {
            file: format!("{place}/{file}"),
            position,
            problem,
        },
        error => error,
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing panics while it holds one of these locks.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Router {
    /// Starts the threads of all stores.
    pub fn start(opened: Opened, options: &Options) -> Result<Self, Error> {
        let is_complete = opened.missing.is_empty();
        let territories = opened.stores.iter().map(|(store, _)| store.territory());
        let map = Map::new(territories, is_complete)?;
        let hasher = opened.stores[0].0.hasher().clone();
        let start = |(store, recovery)| Store::start(store, recovery).map(Arc::new);
        let stores = opened.stores.into_iter().map(start);
        let stores = stores.collect::<io::Result<_>>()?;
        let streams = (options.stream_memory / STREAM_MEMORY).clamp(1, Semaphore::MAX_PERMITS);
        Ok(Self {
            stores,
            missing: opened.missing,
            hasher,
            routing: RwLock::new(Routing { map, closed: None }),
            reopened: Notify::new(),
            last_joint: Mutex::new(JointNo {
                opening: opened.opening,
                count: 0,
            }),
            largest_value: options.largest_value,
            streams: Arc::new(Semaphore::new(streams)),
            file: Mutex::new(opened.file),
        })
    }

    pub fn missing(&self) -> &[u32] {
        &self.missing
    }

    pub const fn largest_value(&self) -> u64 {
        self.largest_value
    }

    /// How many streams can still be opened, because each one takes some memory.
    pub const fn streams(&self) -> &Arc<Semaphore> {
        &self.streams
    }

    /// Whether only one store belongs to the database.
    pub fn is_single(&self) -> bool {
        lock(&self.file).members.stores.len() == 1
    }

    fn routing(&self) -> RwLockReadGuard<'_, Routing> {
        self.routing.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The store that has this key now.
    pub fn store_of(&self, key: &str) -> Result<&Arc<Store>, Error> {
        check_key(key)?;
        let at = self.routing().map.find(self.hasher.hash(key))?;
        Ok(&self.stores[at])
    }

    pub fn stores(&self) -> &[Arc<Store>] {
        &self.stores
    }

    /// Lets commits to these keys wait until the result is dropped.
    pub fn close(&self, range: HashRange) -> impl Drop + '_ {
        struct Closed<'a>(&'a Router);
        impl Drop for Closed<'_> {
            fn drop(&mut self) {
                let routing = self.0.routing.write();
                routing.unwrap_or_else(PoisonError::into_inner).closed = None;
                self.0.reopened.notify_waiters();
            }
        }
        let routing = self.routing.write();
        routing.unwrap_or_else(PoisonError::into_inner).closed = Some(range);
        Closed(self)
    }

    /// Puts a commit into the queue of one store, whatever is closed.
    pub fn send_alone(&self, at: usize, changes: Changes, reply: Reply) {
        self.stores[at].send(changes, Ticket::Own(reply), None);
    }

    /// Lets this range move to another store with a joint commit. New commits go there from the
    /// moment on when readers find it there.
    pub fn hand_over(
        self: &Arc<Self>,
        parts: Vec<Part>,
        range: HashRange,
        to: usize,
        reply: Reply,
    ) {
        let inner = Arc::clone(self);
        let then = move || {
            let routing = inner.routing.write();
            let mut routing = routing.unwrap_or_else(PoisonError::into_inner);
            routing.map.change(range, to);
        };
        self.start_joint(parts, Vec::new(), reply, Some(Box::new(then)));
    }

    /// Whether this store was emptied and taken off the list.
    pub fn is_removed(&self, store_no: u32) -> bool {
        let file = lock(&self.file);
        let mut stores = file.members.stores.iter();
        !stores.any(|(number, _)| *number == store_no)
    }

    /// Takes a store without keys off the list of all stores.
    pub fn remove(&self, store_no: u32) -> Result<(), Error> {
        // Every other store writes down how the last joint commits with this one ended. Nobody
        // can ask it later. A commit without changes does that.
        let others = || {
            let stores = self.stores.iter().enumerate();
            stores.filter(|(_, store)| store.number() != store_no)
        };
        let mut results = Vec::new();
        for (at, _) in others().filter(|(_, store)| !self.is_removed(store.number())) {
            let (reply, result) = oneshot::channel();
            self.send_alone(at, Changes::new(), reply);
            results.push(result);
        }
        for result in results {
            result.blocking_recv().map_err(|_| no_answer())??;
        }
        let mut file = lock(&self.file);
        let mut new = file.clone();
        new.members.version += 1;
        new.members.stores.retain(|(number, _)| *number != store_no);
        for (_, store) in others() {
            let is_there = |(number, _): &(u32, _)| *number == store.number();
            if new.members.stores.iter().any(is_there) {
                if store.is_stopped() {
                    return Err(Error::Unavailable);
                }
                members::write(&**store.files(), store.number(), &new)?;
            }
        }
        *file = new;
        Ok(())
    }

    pub fn numbered(&self, store_no: u32) -> Result<&Arc<Store>, Error> {
        let mut stores = self.stores.iter();
        let store = stores.find(|store| store.number() == store_no);
        store.ok_or(Error::Invalid("there is no store with this number"))
    }

    pub async fn commit(&self, changes: Changes) -> Result<(), Error> {
        if changes.is_empty() {
            return Ok(());
        }
        if changes.largest() > self.largest_value {
            return Err(VALUE_TOO_LARGE);
        }
        let mut changes = changes;
        loop {
            let (version, mut parts) = self.split(changes)?;
            for (at, part) in &mut parts {
                self.stores[*at]
                    .prepare(part, &self.stores, &self.streams)
                    .await?;
            }
            let mut places = Vec::with_capacity(parts.len());
            for (at, _) in &parts {
                places.push(self.stores[*at].place().await?);
            }
            // It has to listen before it looks, or it could miss that the range is open again.
            let mut reopened = pin!(self.reopened.notified());
            reopened.as_mut().enable();
            match self.start_commit(version, parts, places)? {
                Started::Waiting(result) => {
                    return result.await.map_err(|_| no_answer())?;
                }
                Started::Closed(parts) => {
                    changes = Changes::join(parts);
                    reopened.await;
                }
                Started::Moved(parts) => changes = Changes::join(parts),
            }
        }
    }

    /// Splits a commit by where its keys belong. Also gives the version of the map.
    fn split(&self, changes: Changes) -> Result<(u64, Vec<Part>), Error> {
        let routing = self.routing();
        let map = &routing.map;
        if map.ranges.len() == 1 {
            return Ok((map.version, vec![(map.find(KeyHash(0))?, changes)]));
        }
        let store = |key: &str| map.find(self.hasher.hash(key));
        let mut stores = changes.keys().map(store);
        let first = stores.next().expect("there are changes")?;
        let mut is_split = false;
        for store in stores {
            is_split |= store? != first;
        }
        if !is_split {
            return Ok((map.version, vec![(first, changes)]));
        }
        let parts = changes.split(|key| store(key).expect("it was found before"));
        Ok((map.version, parts))
    }

    /// Puts a commit into the queues of its stores, unless its keys have moved since it was
    /// split. From here on, it is saved even if the caller stops waiting.
    fn start_commit(
        &self,
        version: u64,
        mut parts: Vec<Part>,
        mut places: Vec<Place>,
    ) -> Result<Started, Error> {
        // As long as this is locked, no keys can move, and none can be closed.
        let routing = self.routing();
        if routing.map.version != version {
            return Ok(Started::Moved(parts));
        }
        if let Some(closed) = routing.closed {
            let is_closed = |key: &str| closed.contains(self.hasher.hash(key));
            let has_closed = |part: &Changes| part.keys().any(is_closed);
            if parts.iter().any(|(_, part)| has_closed(part)) {
                return Ok(Started::Closed(parts));
            }
        }
        let (reply, result) = oneshot::channel();
        if parts.len() == 1 {
            let (at, changes) = parts.remove(0);
            self.stores[at].send(changes, Ticket::Own(reply), places.pop());
            return Ok(Started::Waiting(result));
        }
        // The writers would notice it too, but only after others have saved their part.
        for (at, changes) in &parts {
            let store = &self.stores[*at];
            if store.is_stopped() {
                return Err(Error::Unavailable);
            }
            if changes.needs_room() && store.is_full() {
                let error = Error::StoreFull(store.number());
                return Err(error);
            }
        }
        self.start_joint(parts, places, reply, None);
        Ok(Started::Waiting(result))
    }

    /// Puts all parts of a joint commit into the queues. `then` is done at the moment when
    /// readers can see it.
    fn start_joint(&self, parts: Vec<Part>, places: Vec<Place>, reply: Reply, then: Option<Then>) {
        let stores = || parts.iter().map(|(at, _)| &self.stores[*at]);
        let numbers = stores().map(|store| store.number()).collect();
        let wake = stores().map(|store| store.wake()).collect();
        let mut last = lock(&self.last_joint);
        last.count += 1;
        let head = JointHead {
            number: *last,
            stores: numbers,
        };
        let tickets = Ticket::joint(head, wake, reply, then);
        // Only the mover comes without places.
        let places = places
            .into_iter()
            .map(Some)
            .chain(std::iter::repeat_with(|| None));
        for (((at, changes), ticket), place) in parts.into_iter().zip(tickets).zip(places) {
            self.stores[at].send(changes, ticket, place);
        }
    }

    pub fn count_refused<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(Error::StoreFull(store_no)) = result
            && let Ok(store) = self.numbered(store_no)
        {
            store.was_refused();
        }
        result
    }

    /// Starts to look for the store that has this key.
    pub fn route(&self, key: &str) -> Result<Route, Error> {
        check_key(key)?;
        Ok(Route {
            hash: self.hasher.hash(key),
            last_version: None,
        })
    }

    /// The store that has the key now. If it says that it does not, the key has just moved. By
    /// then, the map knows where to.
    pub fn next_store(&self, route: &mut Route) -> Result<&Arc<Store>, Error> {
        let routing = self.routing();
        let version = Some(routing.map.version);
        if route.last_version == version {
            return Err(wrong("no store has this key"));
        }
        route.last_version = version;
        Ok(&self.stores[routing.map.find(route.hash)?])
    }
}

/// The way to the store that has a key.
pub(crate) struct Route {
    hash: KeyHash,
    /// The version of the map that was used last.
    last_version: Option<u64>,
}

/// What became of the attempt to start a commit.
enum Started {
    Waiting(oneshot::Receiver<Result<(), Error>>),
    /// Some of its keys are closed for a moment.
    Closed(Vec<Part>),
    /// The map has changed since the commit was split.
    Moved(Vec<Part>),
}

pub(crate) fn in_store(error: Error, store_no: u32) -> Error {
    name(error, &format!("store {store_no}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::Random;

    /// The map after many random moves is the same as a plain list says.
    #[test]
    fn the_map_follows_every_move() {
        let mut random = Random(8);
        let mut map = Map {
            ranges: [(KeyHash(0), Some(0))].into(),
            version: 0,
        };
        // Every hundredth hash of the first thousand, and the last one.
        let hashes: Vec<_> = (0..1000).step_by(10).chain([u64::MAX]).collect();
        let mut model = vec![0; hashes.len()];
        for version in 1..=2000 {
            let mut ends = [0, 1].map(|_| match random.below(20) {
                0 => u64::MAX,
                _ => random.below(1000) as u64,
            });
            ends.sort_unstable();
            let [first, last] = ends.map(KeyHash);
            let (range, store) = (HashRange { first, last }, random.below(4));
            map.change(range, store);
            assert_eq!(map.version, version);
            for (hash, model) in hashes.iter().zip(&mut model) {
                if range.contains(KeyHash(*hash)) {
                    *model = store;
                }
                assert_eq!(map.find(KeyHash(*hash)).unwrap(), *model);
            }
            // Neighbours are never the same.
            let stores: Vec<_> = map.ranges.values().collect();
            assert!(stores.windows(2).all(|two| two[0] != two[1]));
        }
    }
}
