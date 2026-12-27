//! A database: several stores, usually one on each SSD, that are used as one.
//!
//! Every key belongs to one store. A commit is split by where its keys belong. If all of them
//! are in one store, that store saves it on its own. Otherwise it is a joint commit, which all
//! of its stores save together or not at all.

#[cfg(test)]
pub(crate) mod tests;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::thread;

use tokio::io::AsyncRead;
use tokio::sync::{Notify, Semaphore, oneshot};

use crate::disk::{Disk, RealDisk};
use crate::error::Error;
use crate::format::StoreFile;
use crate::joint::{Joint, JointHead, JointNo, Lost, Reply, settle};
use crate::large::{Large, UnflushedValue, Uploading};
use crate::members::{self, Member, Place};
use crate::mover::Mover;
use crate::object::{Changes, Object, Upload, Uploaded, check_key};
use crate::pages::PageFile;
use crate::queue::Place as QueuePlace;
use crate::ranges::HashRange;
use crate::shard::{KeyHash, KeyHasher};
use crate::store::{self, Found, Opening, Settings, Shared, Ticket, Value};
use crate::stream::{ValueStream, no_answer, read_part, start_job};
use crate::wal::Recovery;
use crate::worker::{Status, Store, writer_stopped};

/// How much memory a stream takes: a part on each side.
pub(crate) const STREAM_MEMORY: usize = 512 << 10;

const VALUE_TOO_LARGE: Error = Error::TooLarge("the value is too large");

/// An open database.
///
/// It works with any async runtime. To use it from several tasks, put it in an [`Arc`].
///
/// ```no_run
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
    /// It uses `inner`, so it has to stop first.
    mover: Option<Mover>,
    inner: Arc<Inner>,
}

/// A folder for a part of the database. Several of them are only useful on different SSDs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Folder {
    /// Where it is. It is made if it does not exist.
    pub path: PathBuf,
    /// How many bytes the store in it may take, at least 4 GiB. It covers everything that the
    /// store writes. Without a limit, it is 80% of the disk. New values are refused some
    /// way before the limit is reached, usually at 90% of it.
    pub limit: Option<u64>,
}

impl Folder {
    /// A folder that may take 80% of its disk.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            limit: None,
        }
    }

    /// A folder that may take this many bytes.
    pub fn with_limit(path: impl Into<PathBuf>, limit: u64) -> Self {
        Self {
            path: path.into(),
            limit: Some(limit),
        }
    }
}

/// How a database is opened.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    /// The largest value that is accepted, 1 GiB by default. Larger ones that are there
    /// already can still be read.
    pub largest_value: u64,
    /// How much memory all uploads, and all downloads of large values, can take together,
    /// 256 MiB by default. Each one takes half a MiB. If there is too little, new ones wait.
    pub stream_memory: usize,
    /// Open the database although some of its folders are missing. Everything that only they
    /// could tell gives [`Error::Unavailable`].
    pub without_missing: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            largest_value: 1 << 30,
            stream_memory: 256 << 20,
            without_missing: false,
        }
    }
}

/// What everybody shares who works for the database.
pub(crate) struct Inner {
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
    fn new<'a>(
        stores: impl Iterator<Item = &'a Arc<Shared>>,
        is_complete: bool,
    ) -> Result<Self, Error> {
        let mut all: Vec<(HashRange, usize)> = Vec::new();
        for (at, store) in stores.enumerate() {
            let territory = store.territory();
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
    fn find(&self, hash: KeyHash) -> Result<usize, Error> {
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

fn wrong(problem: &'static str) -> Error {
    Error::damaged("MANIFEST", 0, problem)
}

/// Says in which folder or store something was damaged.
fn name(error: Error, place: &str) -> Error {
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing panics while it holds one of these locks.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Does this for all of them at the same time, each on a thread of its own.
fn for_each<T: Send, U: Send>(
    items: Vec<T>,
    work: impl Fn(T) -> Result<U, Error> + Sync,
) -> Result<Vec<U>, Error> {
    if items.len() == 1 {
        return items.into_iter().map(work).collect();
    }
    thread::scope(|scope| {
        let work = &work;
        let threads: Vec<_> = items
            .into_iter()
            .map(|item| scope.spawn(move || work(item)))
            .collect();
        // All of them are waited for, also if one fails.
        let results: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
        let result = |result: thread::Result<_>| match result {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        results.into_iter().map(result).collect()
    })
}

/// Opens a disk.
pub(crate) type OpenDisk = Box<dyn FnOnce() -> io::Result<Arc<dyn Disk>> + Send>;

/// Where one store is, or will be.
pub(crate) struct Source {
    name: String,
    open: OpenDisk,
    limit: Option<u64>,
}

/// All stores of a database, before their threads are started.
struct Opened {
    /// In the order of their numbers.
    stores: Vec<(store::Store, Recovery)>,
    missing: Vec<u32>,
    /// The number of this opening.
    opening: u64,
    file: StoreFile,
}

/// Opens all stores, or makes a new database.
fn open_stores(
    sources: Vec<Source>,
    settings: Settings,
    without_missing: bool,
) -> Result<Opened, Error> {
    let mut places = Vec::new();
    // One after another, so that the same folder twice is always noticed.
    for source in sources {
        let place = Place::open((source.open)()?, source.limit);
        places.push(place.map_err(|error| name(error, &source.name))?);
    }
    let found = members::find(places, without_missing)?;

    let secret = found.file.hash_secret;
    let openings = for_each(found.stores, |member| {
        let Member {
            disk,
            lock,
            limit,
            store_no,
        } = member;
        let opening = Opening::read(disk, lock, store_no, secret, settings, limit);
        opening.map_err(|error| in_store(error, store_no))
    })?;
    let standings: Vec<_> = openings.iter().map(Opening::standing).collect();
    let outcomes = settle(&standings).map_err(|Lost(store_no)| {
        in_store(
            wrong("a commit is missing that another store has"),
            store_no,
        )
    })?;
    // Every store writes down how it ended before anything else happens.
    let mut stores = for_each(openings, |opening| {
        let store_no = opening.store_no();
        let result = opening.finish(&outcomes);
        result.map_err(|error| in_store(error, store_no))
    })?;

    let is_complete = found.missing.is_empty();
    let last = stores.iter().map(|(store, _)| store.last_opening()).max();
    let opening = last.expect("there is at least one store") + 1;
    if found.file.members.stores.len() > 1 {
        for (store, _) in &mut stores {
            store.start_opening(opening, is_complete.then_some(opening))?;
        }
    }
    stores.iter().for_each(|(store, _)| store.start());
    Ok(Opened {
        stores,
        missing: found.missing,
        opening,
        file: found.file,
    })
}

impl Inner {
    /// Opens all stores and starts their threads.
    fn open(sources: Vec<Source>, settings: Settings, options: &Options) -> Result<Self, Error> {
        let opened = open_stores(sources, settings, options.without_missing)?;
        let is_complete = opened.missing.is_empty();
        let opening = opened.opening;
        let shared = opened.stores.iter().map(|(store, _)| store.shared());
        let map = Map::new(shared, is_complete)?;
        let hasher = opened.stores[0].0.shared().hasher().clone();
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
            last_joint: Mutex::new(JointNo { opening, count: 0 }),
            largest_value: options.largest_value,
            streams: Arc::new(Semaphore::new(streams)),
            file: Mutex::new(opened.file),
        })
    }

    fn routing(&self) -> RwLockReadGuard<'_, Routing> {
        self.routing.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The store that has this key now.
    fn store_of(&self, key: &str) -> Result<&Arc<Store>, Error> {
        check_key(key)?;
        let at = self.routing().map.find(self.hasher.hash(key))?;
        Ok(&self.stores[at])
    }

    pub fn stores(&self) -> &[Arc<Store>] {
        &self.stores
    }

    /// Lets commits to these keys wait until the result is dropped.
    pub fn close(&self, range: HashRange) -> impl Drop + '_ {
        struct Closed<'a>(&'a Inner);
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
            result.blocking_recv().map_err(|_| writer_stopped())??;
        }
        let mut file = lock(&self.file);
        let mut new = file.clone();
        new.members.version += 1;
        new.members.stores.retain(|(number, _)| *number != store_no);
        for (_, store) in others() {
            let is_there = |(number, _): &(u32, _)| *number == store.number();
            if new.members.stores.iter().any(is_there) {
                store.shared().write_store_file(&new)?;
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

    async fn commit(&self, changes: Changes) -> Result<(), Error> {
        if changes.is_empty() {
            return Ok(());
        }
        let most_small = self.stores[0].shared().most_small();
        let large = changes.large(most_small);
        if large.map(|(_, value)| value.len() as u64).max() > Some(self.largest_value) {
            return Err(VALUE_TOO_LARGE);
        }
        let mut changes = changes;
        loop {
            let (version, mut parts) = self.split(changes)?;
            for (at, part) in &mut parts {
                self.write_large(*at, part).await?;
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
                    return result.await.map_err(|_| writer_stopped())?;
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
        let mut stores = changes.iter().map(|(key, _)| store(key));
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

    /// Writes the values that are too large for sorted tables to the store that they are for.
    /// Some may have been uploaded to another one.
    async fn write_large(&self, at: usize, part: &mut Changes) -> Result<(), Error> {
        let store = &self.stores[at];
        let most_small = store.shared().most_small();
        let mut written = Vec::new();
        if part.large(most_small).next().is_some() {
            let changes = part.clone();
            let write =
                move |shared: &Shared, file: &mut PageFile| shared.write_large(&changes, file);
            written = self.count_refused(store.on_disk(write).await)?;
        }
        let elsewhere = part.uploaded_elsewhere(|large| store.shared().has(large));
        for (key, value) in elsewhere {
            let copy = self.count_refused(self.copy_large(&value, store).await)?;
            written.push((key, copy));
        }
        if !written.is_empty() {
            let flushed = store.flush().await?;
            for (key, value) in written {
                part.set_large(&key, value.after(&flushed))?;
            }
        }
        Ok(())
    }

    /// Copies a large value to another store.
    async fn copy_large(&self, value: &Arc<Large>, to: &Store) -> Result<UnflushedValue, Error> {
        let mut stores = self.stores.iter();
        let from = stores.find(|store| store.shared().has(value));
        let from = from.ok_or(Error::Invalid("a value was uploaded to another database"))?;
        // It is only closed together with the database.
        let _memory = self.streams.acquire().await;
        let size = value.size();
        let start = move |shared: &Shared, _: &mut PageFile| shared.start_upload(Some(size));
        let mut writing = to.on_disk(start).await?;
        let most = to.shared().most_small();
        let mut done = 0;
        while done < size {
            let value = Arc::clone(value);
            let read = move |_: &Shared, file: &mut PageFile| {
                let mut part = Vec::new();
                value.read(file, done, most, &mut part)?;
                Ok(part)
            };
            let part = from.on_disk(read).await?;
            done += part.len() as u64;
            let write = move |shared: &Shared, file: &mut PageFile| {
                shared.write_upload(&mut writing, file, &part)?;
                Ok(writing)
            };
            writing = to.on_disk(write).await?;
        }
        Ok(writing.finish())
    }

    /// Puts a commit into the queues of its stores, unless its keys have moved since it was
    /// split. From here on, it is saved even if the caller stops waiting.
    fn start_commit(
        &self,
        version: u64,
        mut parts: Vec<Part>,
        mut places: Vec<QueuePlace>,
    ) -> Result<Started, Error> {
        // As long as this is locked, no keys can move, and none can be closed.
        let routing = self.routing();
        if routing.map.version != version {
            return Ok(Started::Moved(parts));
        }
        if let Some(closed) = routing.closed {
            let is_closed = |key: &str| closed.contains(self.hasher.hash(key));
            let has_closed = |part: &Changes| part.iter().any(|(key, _)| is_closed(key));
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
            let shared = self.stores[*at].shared();
            if shared.is_stopped() {
                return Err(Error::Unavailable);
            }
            if changes.needs_room() && shared.is_full() {
                let error = Error::StoreFull(shared.store_no());
                return self.count_refused(Err(error));
            }
        }
        self.start_joint(parts, places, reply, None);
        Ok(Started::Waiting(result))
    }

    /// Puts all parts of a joint commit into the queues. `then` is done at the moment when
    /// readers can see it.
    fn start_joint(
        &self,
        parts: Vec<Part>,
        places: Vec<QueuePlace>,
        reply: Reply,
        then: Option<Box<dyn FnOnce() + Send>>,
    ) {
        let stores = || parts.iter().map(|(at, _)| &self.stores[*at]);
        let numbers = stores().map(|store| store.number()).collect();
        let wake = stores().map(|store| store.wake()).collect();
        let mut last = lock(&self.last_joint);
        last.count += 1;
        let head = JointHead {
            number: *last,
            stores: numbers,
        };
        let tickets = Joint::start(head, wake, reply, then);
        // Only the mover comes without places.
        let places = places
            .into_iter()
            .map(Some)
            .chain(std::iter::repeat_with(|| None));
        for (((at, changes), ticket), place) in parts.into_iter().zip(tickets).zip(places) {
            self.stores[at].send(changes, Ticket::Part(ticket), place);
        }
    }

    fn count_refused<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(Error::StoreFull(store_no)) = result
            && let Ok(store) = self.numbered(store_no)
        {
            store.was_refused();
        }
        result
    }

    async fn upload(
        &self,
        store: &Store,
        input: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<Upload, Error> {
        const WRONG_SIZE: Error = Error::Invalid("the value does not have the size that was given");
        let check_size = |total: u64| match size {
            _ if total > self.largest_value => Err(VALUE_TOO_LARGE),
            Some(size) if total > size => Err(WRONG_SIZE),
            _ => Ok(()),
        };
        check_size(size.unwrap_or(0))?;
        // It is only closed together with the database.
        let _memory = self.streams.acquire().await;
        let part_size = store.shared().most_small();
        let start = |size| store.on_disk(move |shared, _| shared.start_upload(size));
        // An upload that cannot fit is refused before anything is read.
        let mut upload: Option<Uploading> = match size {
            Some(size) if size > part_size as u64 => Some(start(Some(size)).await?),
            _ => None,
        };

        let mut input = pin!(input);
        let from_input = |error| Error::Input(Arc::new(error));
        let mut part = Vec::new();
        let mut spare = Vec::new();
        let mut total = 0;
        let read = read_part(input.as_mut(), &mut part, part_size);
        read.await.map_err(from_input)?;
        loop {
            total += part.len() as u64;
            check_size(total)?;
            let is_last = part.len() < part_size;
            if is_last && size.is_some_and(|size| size != total) {
                return Err(WRONG_SIZE);
            }
            let mut writing = match upload.take() {
                Some(upload) => upload,
                None if is_last => return Ok(Upload(Uploaded::Small(part.into()))),
                None => start(None).await?,
            };
            if part.is_empty() {
                upload = Some(writing);
                break;
            }
            let written = start_job(store.disk(), move |shared, file| {
                shared.write_upload(&mut writing, file, &part)?;
                Ok((writing, part))
            });
            // The next part is read while this one is written.
            let mut next = std::mem::take(&mut spare);
            next.clear();
            if !is_last {
                let read = read_part(input.as_mut(), &mut next, part_size);
                read.await.map_err(from_input)?;
            }
            let (writing, used) = written.await.map_err(no_answer)??;
            upload = Some(writing);
            if is_last {
                break;
            }
            (part, spare) = (next, used);
        }
        let value = upload.expect("it was started").finish();
        let flushed = store.flush().await?;
        Ok(Upload(Uploaded::Large(value.after(&flushed))))
    }

    /// Finds a key, and the store that has it.
    async fn find(&self, key: &str) -> Result<Option<(Value, &Arc<Store>)>, Error> {
        check_key(key)?;
        let hash = self.hasher.hash(key);
        let mut last_version = None;
        loop {
            let (at, version) = {
                let routing = self.routing();
                (routing.map.find(hash)?, routing.map.version)
            };
            let store = &self.stores[at];
            let found = store.find(key).await;
            match found.map_err(|error| in_store(error, store.number()))? {
                Found::Here(value) => return Ok(value.map(|value| (value, store))),
                // It has moved. By now, the map knows where to.
                Found::Elsewhere if last_version != Some(version) => last_version = Some(version),
                Found::Elsewhere => return Err(wrong("no store has this key")),
            }
        }
    }
}

/// What became of the attempt to start a commit.
enum Started {
    Waiting(oneshot::Receiver<Result<(), Error>>),
    /// Some of its keys are closed for a moment.
    Closed(Vec<Part>),
    /// The map has changed since the commit was split.
    Moved(Vec<Part>),
}

fn in_store(error: Error, store_no: u32) -> Error {
    name(error, &format!("store {store_no}"))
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
    /// * [`Error::Invalid`]: the folders do not belong together, or a limit is below 4 GiB.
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
        disks: Vec<(OpenDisk, Option<u64>)>,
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
    pub(crate) fn shared(&self, store_no: u32) -> Arc<Shared> {
        Arc::clone(self.inner.numbered(store_no).unwrap().shared())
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
                let inner = Arc::new(Inner::open(sources, settings, &options)?);
                // Without all stores, nothing can move, and with only one, there is nowhere to
                // move to.
                let can_move = inner.missing.is_empty() && inner.stores.len() > 1;
                let mover = can_move.then(|| Mover::start(Arc::clone(&inner), settings.moving));
                let mover = mover.transpose()?;
                Ok(Self { mover, inner })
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
        let result = self.inner.commit(changes).await;
        self.inner.count_refused(result)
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
    /// If this fails or the caller stops waiting, nothing is left behind.
    ///
    /// ```no_run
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
        key: &str,
        input: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<Upload, Error> {
        let store = self.inner.store_of(key)?;
        let result = self.inner.upload(store, input, size).await;
        self.inner.count_refused(result)
    }

    /// The object of this key, or `None` if there is none. It never waits for commits.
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
    pub async fn get(&self, key: &str) -> Result<Option<Object>, Error> {
        let (data_type, value, store) = match self.inner.find(key).await? {
            None => return Ok(None),
            Some((Value::Small(object), _)) => return Ok(Some(object)),
            Some((Value::Large(data_type, value), store)) => (data_type, value, store),
        };
        let read = move |_: &Shared, file: &mut PageFile| {
            let mut bytes = Vec::new();
            value.read(file, 0, usize::MAX, &mut bytes)?;
            Ok(bytes.into())
        };
        let bytes = store.on_disk(read).await;
        let bytes = bytes.map_err(|error| in_store(error, store.number()))?;
        Ok(Some(Object { data_type, bytes }))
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
    pub async fn get_stream(&self, key: &str) -> Result<Option<ValueStream>, Error> {
        let value = match self.inner.find(key).await? {
            None => return Ok(None),
            Some((Value::Small(object), _)) => return Ok(Some(ValueStream::small(object))),
            // It is looked up again after waiting. Until then, its slots can be used again.
            Some((Value::Large(..), _)) => {
                let memory = Arc::clone(&self.inner.streams).acquire_owned().await;
                let memory = memory.expect("it is only closed together with the database");
                (self.inner.find(key).await?, memory)
            }
        };
        Ok(match value {
            (None, _) => None,
            (Some((Value::Small(object), _)), _) => Some(ValueStream::small(object)),
            (Some((Value::Large(data_type, value), store)), memory) => Some(ValueStream::large(
                data_type,
                value,
                store.disk().downgrade(),
                store.shared().most_small(),
                memory,
            )),
        })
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
        let stores = self.inner.stores.iter();
        let results: Vec<_> = stores.map(|store| store.compact()).collect();
        let mut all = Ok(());
        for result in results {
            all = all.and(result.await.map_err(no_answer)?);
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
        self.inner.numbered(store)?.shared().set_limit(limit)
    }

    /// Numbers for monitoring, for each store. Getting them takes no time.
    #[must_use]
    pub fn stores(&self) -> Vec<Status> {
        self.inner
            .stores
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
    /// # Errors
    ///
    /// * [`Error::StoreFull`]: the others do not have enough room.
    /// * [`Error::Invalid`]: there is no such store, or it is the last one.
    /// * [`Error::Missing`]: this is not possible while a store is missing.
    /// * [`Error::Damaged`], [`Error::Unavailable`] or [`Error::Io`]: something could not be
    ///   read or written.
    pub async fn drain(&self, store: u32) -> Result<(), Error> {
        self.inner.numbered(store)?;
        if let Some(missing) = self.inner.missing.first() {
            return Err(Error::Missing(*missing));
        }
        let is_last = lock(&self.inner.file).members.stores.len() == 1;
        let (Some(mover), false) = (&self.mover, is_last) else {
            return Err(Error::Invalid("the last store cannot be removed"));
        };
        if self.inner.is_removed(store) {
            return Ok(());
        }
        mover.signal().drain(store).await.map_err(no_answer)?
    }

    /// The numbers of the stores that belong to the database, but were missing when it was
    /// opened.
    #[must_use]
    pub fn missing(&self) -> &[u32] {
        &self.inner.missing
    }

    /// What was found when the database was opened, for all stores together.
    #[must_use]
    pub fn recovery(&self) -> Recovery {
        let mut all = Recovery::default();
        for store in &self.inner.stores {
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
        let stores = self.inner.stores.iter();
        let closed: Vec<_> = stores.filter_map(|store| store.close()).collect();
        drop(self);
        for closed in closed {
            // It fails only if the thread panicked, and then it is gone as well.
            let _ = closed.await;
        }
    }
}
