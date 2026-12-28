//! A store's threads and queues.
//!
//! Callers wait in async code, which does not hold a thread. Ordinary threads do all of
//! the disk work: one makes the commits, one saves full memory tables, one merges sorted
//! tables, one flushes large values, and several read and write the page file.

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::io;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::io::AsyncRead;
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::buffers::{BufferPool, read_full};
use crate::changes::{Changes, Upload, Uploaded};
use crate::clearing::IsNeeded;
use crate::entries::{MAX_ENTRIES, MOST_ENTRY_HEAD};
use crate::handover::{Copied, Handover, Note};
use crate::queue::{Queue, QueuePlace, Received};
use crate::space::Fill;
use crate::store;
use crate::store::{
    Answer, Attempt, Checks, Done, Found, LookUp, Looked, Shared, Ticket, Tried, Value, Waiting,
};
use crate::stream::{DiskJob, ValueStream, no_answer, start_job};
use crate::wal::Recovery;
use staticdb_files::{Disk, Flushed, PageFile, Place, Unflushed, Writing};
use staticdb_joint::Wake;
use staticdb_types::{
    ClearingNo, CommitNo, Error, Leaving, MoveNo, Moving, Object, Partition, Territory, Version,
};

/// How many commits can wait, and how many reads. Past that, callers wait for a place in the
/// queue.
const QUEUE: usize = 1024;
/// How many threads read and write the page file for callers. An SSD does many things at
/// once.
const DISK_THREADS: usize = 16;
/// How many threads merge tables at the same time.
const MERGERS: usize = 4;
/// How many times saving a memory table waits for merging to make room, before it fails.
const MERGE_ROUNDS: usize = 5;
/// The longest that commits are held up at once so that merging can keep up.
const MOST_PAUSE: Duration = Duration::from_millis(100);
/// How long a store without new commits waits until it writes down how joint commits ended.
const NOTE_AFTER: Duration = Duration::from_millis(100);

/// What a store is doing, for monitoring.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Status {
    /// The number of the store. It never changes.
    pub store: u32,
    /// How many bytes the store may take.
    pub limit: u64,
    /// How many bytes it takes now. Free space inside its files does not count.
    pub used: u64,
    /// How many bytes can still be written before new values are refused.
    pub free: u64,
    /// Whether it is time to make room.
    pub fill: Fill,
    /// Which share of all keys the store has, from 0 to 1.
    pub share: f64,
    /// How many commits and uploads were refused because the store was full.
    pub refused: u64,
    /// How many keys have a value over 256 KiB.
    pub large_values: usize,
    /// How many sorted tables wait to be merged. With more than 8, commits are slowed down.
    pub unmerged_tables: usize,
    /// How many times the store has tried to save commits, and how long that took in total.
    /// Commits that wait at the same time are saved together.
    pub saves: u64,
    /// See [`Status::saves`].
    pub save_time: Duration,
    /// Whether commits are refused until the database is opened again, because a flush
    /// failed or a store is missing that would have to be asked about a commit.
    pub is_stopped: bool,
}

#[derive(Debug, Default)]
struct Counters {
    refused: AtomicU64,
    saves: AtomicU64,
    save_nanos: AtomicU64,
}

type Answered<T> = oneshot::Sender<Result<T, Error>>;
/// A flush of the page file that was started.
type Flush = oneshot::Receiver<Result<Flushed, Error>>;

/// Something for the writer thread.
enum Job {
    /// It has a place in the queue until it is saved, unless it comes from the mover.
    Commit(Waiting, Option<QueuePlace>),
    Compact(Answered<()>),
    /// Something was refused because there is too little room, so look for more.
    MakeRoom,
    /// Merging is as far as it can get without what is in memory: a full table that is not
    /// saved yet, or deletes that would make room.
    SaveEarly,
    /// Save what is in memory as a sorted table, whatever it is.
    SaveMemory,
    /// Only what this function says is needed from now on.
    ClearOut(ClearingNo, IsNeeded),
    /// Another store has settled something.
    Settled,
}

/// A store with its threads.
pub struct Store {
    jobs: Arc<Queue<Job>>,
    wake: Wake,
    disk: mpsc::WeakUnboundedSender<DiskJob>,
    flushes: mpsc::WeakUnboundedSender<Answered<Flushed>>,
    /// The threads that use the page file end once this is gone. So the store can be closed while
    /// others still have it, even if one of them waits for a slow client.
    senders: Mutex<Option<Senders>>,
    /// How many reads can still be started. Streams have their own limit.
    reads: Semaphore,
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    recovery: Recovery,
    /// Ends when all threads have finished and the folder is unlocked.
    closed: Mutex<Option<oneshot::Receiver<()>>>,
}

/// They keep the threads that use the page file running.
struct Senders {
    _disk: mpsc::UnboundedSender<DiskJob>,
    _flushes: mpsc::UnboundedSender<Answered<Flushed>>,
}

impl Drop for Store {
    fn drop(&mut self) {
        self.jobs.close();
    }
}

impl Store {
    /// Starts the threads of an open store.
    pub fn start(mut store: store::Store, recovery: Recovery) -> io::Result<Self> {
        /// Lets nobody wait for the writer if it is gone, even if it panicked.
        struct End(Arc<Queue<Job>>);
        impl Drop for End {
            fn drop(&mut self) {
                self.0.end();
            }
        }

        let jobs = Arc::new(Queue::new(QUEUE));
        let (disk, disk_jobs) = mpsc::unbounded_channel();
        let (flushes, waiting_flushes) = mpsc::unbounded_channel();
        let (finished, closed) = oneshot::channel();
        let shared = Arc::clone(store.shared());
        let counters = Arc::<Counters>::default();
        let mut threads = start_disk_threads(&shared, disk_jobs)?;
        threads.push(start_flusher(&shared, waiting_flushes)?);
        let background = Background::start(&shared, &jobs)?;

        let (queue, writer_counters) = (End(Arc::clone(&jobs)), Arc::clone(&counters));
        spawn("staticdb-writer", move || {
            run(&mut store, &background, &writer_counters, &queue.0);
            drop(queue);
            store.shared().close();
            drop(background);
            for thread in threads {
                // It fails only if the thread panicked, and then it is gone.
                let _ = thread.join();
            }
            // The store is gone after this, so its folder is unlocked.
            drop(store);
            let _ = finished.send(());
        })?;
        let to_writer = Arc::downgrade(&jobs);
        let wake = move || {
            if let Some(jobs) = to_writer.upgrade() {
                // If the writer is gone, there is nothing to wake.
                let _ = jobs.send(Job::Settled);
            }
        };
        Ok(Self {
            jobs,
            wake: Arc::new(wake),
            disk: disk.downgrade(),
            flushes: flushes.downgrade(),
            senders: Mutex::new(Some(Senders {
                _disk: disk,
                _flushes: flushes,
            })),
            reads: Semaphore::new(QUEUE),
            shared,
            counters,
            recovery,
            closed: Mutex::new(Some(closed)),
        })
    }

    /// Only for this crate and for tests.
    pub(crate) const fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub fn number(&self) -> u32 {
        self.shared.store_no()
    }

    /// The disk, for files that do not belong to this crate.
    pub fn files(&self) -> &Arc<dyn Disk> {
        self.shared.disk()
    }

    pub fn territory(&self) -> Arc<Territory> {
        self.shared.territory()
    }

    /// Whether it accepts no commits any more.
    pub fn is_stopped(&self) -> bool {
        self.shared.is_stopped()
    }

    /// Whether it accepts only deletes.
    pub fn is_full(&self) -> bool {
        self.shared.is_full()
    }

    /// How many tables are waiting to be merged, with those that came from other stores.
    pub fn waiting_tables(&self) -> usize {
        self.shared.waiting_tables()
    }

    /// Changes how many bytes the store may take.
    pub fn set_limit(&self, limit: u64) -> Result<(), Error> {
        self.shared.set_limit(limit)
    }

    pub const fn recovery(&self) -> Recovery {
        self.recovery
    }

    /// Makes the writer look again at joint commits.
    pub fn wake(&self) -> Wake {
        Arc::clone(&self.wake)
    }

    /// Does this on a disk thread, and waits for the result without holding a thread.
    async fn on_disk<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Shared, &mut PageFile) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        start_job(&self.disk, work).await.map_err(no_answer)?
    }

    /// Makes sure that everything written to the page file so far stays there. Everybody who
    /// waits at the same time shares one flush.
    async fn flush(&self) -> Result<Flushed, Error> {
        finish_flush(self.start_flush()).await
    }

    /// The same, but the caller can do something else until it is done.
    fn start_flush(&self) -> Flush {
        let (reply, result) = oneshot::channel();
        // If the thread is gone, nobody answers.
        if let Some(flushes) = self.flushes.upgrade() {
            let _ = flushes.send(reply);
        }
        result
    }

    /// Waits for a place in the queue for commits.
    pub async fn place(&self) -> Result<QueuePlace, Error> {
        self.jobs.place().await.ok_or(Error::Unavailable)
    }

    /// Puts a commit into the queue. If the writer is gone, whoever waits for the commit gets
    /// an error.
    pub fn send(&self, changes: Changes, ticket: Ticket, place: Option<QueuePlace>) {
        let _ = self
            .jobs
            .send(Job::Commit(Waiting::new(changes, ticket), place));
    }

    /// The first step of moving partitions away: no commit from after this can change them. Reads go
    /// on. The answer comes once every commit from before is visible. With it, a
    /// [`Transfer`](crate::Transfer) can copy everything.
    ///
    /// This is only in memory. After a restart, or with [`Store::open_partitions`], they can be
    /// changed again. On each store, the numbers have to go up.
    pub fn close_partitions(
        &self,
        number: MoveNo,
        partitions: impl IntoIterator<Item = Partition>,
    ) -> oneshot::Receiver<Result<Moving, Error>> {
        let (waiting, result) = Waiting::closing(number, partitions, self.number());
        // If the writer is gone, nobody answers.
        let _ = self.jobs.send(Job::Commit(waiting, None));
        result
    }

    /// Gives a move up. The other store has to drop its copy, if it has one.
    pub fn open_partitions(&self, number: MoveNo) -> oneshot::Receiver<Result<(), Error>> {
        let (waiting, result) = Waiting::reopening(number);
        let _ = self.jobs.send(Job::Commit(waiting, None));
        result
    }

    /// The second step, on the new store: notes that it has a complete copy. Nobody can read it yet.
    pub fn save_copy(&self, copy: Copied) -> oneshot::Receiver<Result<(), Error>> {
        self.save_note(Ok(Handover::Copied(Arc::new(copy))))
    }

    /// The third step, on the old store. It decides the move, so the other store must have saved its
    /// copy before. From now on, this store never changes the partitions again, but still reads
    /// them.
    ///
    /// After [`Error::ResultUnknown`], nobody knows who has them. Then neither store may do anything
    /// about this move until both were opened again. After any other error, nothing has happened.
    pub fn give_partitions(
        &self,
        moving: &Moving,
        to: u32,
    ) -> oneshot::Receiver<Result<(), Error>> {
        self.save_note(Ok(Handover::Note(Note::Given(Leaving {
            number: moving.number,
            to,
            ranges: moving.ranges.clone(),
        }))))
    }

    /// The fourth step, on the new store: its copy counts from now on, and the partitions can be
    /// changed here. New versions are higher than any on the old store.
    pub fn own_copy(&self, number: MoveNo) -> oneshot::Receiver<Result<(), Error>> {
        self.save_note(self.shared.owning(number))
    }

    /// Instead of the third step: the copy is gone. The old store must not have given the partitions
    /// away.
    pub fn drop_copy(&self, number: MoveNo) -> oneshot::Receiver<Result<(), Error>> {
        self.save_note(Ok(Handover::Note(Note::Dropped(number))))
    }

    /// The last step, on the old store, once the new one has them and nobody reads them here any
    /// more. Their data is cleaned up.
    pub fn release_partitions(&self, number: MoveNo) -> oneshot::Receiver<Result<(), Error>> {
        self.save_note(Ok(Handover::Note(Note::Released(number))))
    }

    fn save_note(&self, handover: Result<Handover, Error>) -> oneshot::Receiver<Result<(), Error>> {
        let (reply, result) = oneshot::channel();
        match handover.and_then(Changes::handing_over) {
            Ok(changes) => self.send(changes, Ticket::Own(reply), None),
            Err(error) => drop(reply.send(Err(error))),
        }
        result
    }

    /// Saves these changes if all of these checks hold when it is their turn. If not, nothing is
    /// saved, and it gives [`Error::Changed`]. By then, whoever reads the objects again finds the
    /// newer versions. Large values have to be on the disk already, see [`Store::prepare`].
    ///
    /// It gives the version that every changed object has now.
    pub async fn save_if(&self, mut changes: Changes, checks: Checks) -> Result<Version, Error> {
        let checks = Arc::new(checks);
        loop {
            let looked = self.look_up(&checks).await?;
            if looked.has_changed() {
                // Everybody can see that already, so there is no need to wait for its turn.
                return Err(Error::Changed);
            }
            let place = self.place().await?;
            let (reply, result) = oneshot::channel();
            let attempt = Box::new(Attempt { looked, reply });
            self.send(changes, Ticket::Checked(attempt), Some(place));
            let stopped = |_| {
                let error = io::Error::other("the writer thread stopped");
                Error::ResultUnknown(Arc::new(error))
            };
            match result.await.map_err(stopped)?? {
                Tried::Saved(version) => return Ok(version),
                Tried::LookAgain(back) => changes = back,
            }
        }
    }

    /// Looks up which versions the keys of these checks have now.
    async fn look_up(&self, checks: &Arc<Checks>) -> Result<Looked, Error> {
        let unfinished = match self.shared.look_up(checks)? {
            LookUp::Known(looked) => return Ok(looked),
            LookUp::OnDisk(unfinished) => unfinished,
        };
        // It is only closed together with the store.
        let _permit = self.reads.acquire().await;
        self.on_disk(move |shared, file| shared.finish_look_up(unfinished, file))
            .await
    }

    /// Notes that something did not fit, and looks for room.
    pub fn was_refused(&self) {
        self.counters.refused.fetch_add(1, Ordering::Relaxed);
        let _ = self.jobs.send(Job::MakeRoom);
    }

    /// Says whether it is a good time to write tables again without what was given away.
    pub fn set_cleaning(&self, is_wanted: bool) {
        self.shared.set_cleaning(is_wanted);
        if is_wanted {
            // This also wakes the thread that merges.
            let _ = self.jobs.send(Job::MakeRoom);
        }
    }

    /// Saves what is in memory as a sorted table, without waiting for it.
    pub fn save_memory(&self) {
        let _ = self.jobs.send(Job::SaveMemory);
    }

    /// From now on, only objects for which this function gives `true` are needed. The others are removed
    /// in the background, without waiting for it. Large values go first. A table is written again only
    /// if a tenth of it or more is not needed. The rest goes when it is merged anyway, or with
    /// [`Store::compact`].
    ///
    /// The number stands for the answers of the function, and means the same on all stores. It has to be
    /// higher than all before, or nothing happens.
    ///
    /// Whoever calls this promises for each key that is not needed:
    ///
    /// - It is never needed again, not even with a higher number. See [`Store::cleared`].
    /// - No commit that is sent after this call changes it, and nobody asks for it any more.
    /// - Every later opening is told the same number or a higher one. See [`Opening::clearing`]. So
    ///   the number has to be safely on a disk before this call.
    ///
    /// The function is asked for keys of all kinds, also for those that belong to other stores by now,
    /// by several threads at the same time. If it panics, the objects stay where they are.
    ///
    /// [`Opening::clearing`]: crate::Opening::clearing
    pub fn clear_out(&self, number: ClearingNo, is_needed: IsNeeded) {
        // Commits that were sent before this are saved before it.
        let _ = self.jobs.send(Job::ClearOut(number, is_needed));
    }

    /// Nothing that was not needed at this number can be on this disk any more. That stays true, also
    /// after a crash, and if a copy arrives that another store made before. Once all stores say it,
    /// it no longer matters what the function says about those keys.
    ///
    /// In doubt, it is a lower number, so the same store can also say a lower one later. It is 0 after
    /// a failed flush, until the store is opened again.
    pub fn cleared(&self) -> ClearingNo {
        self.shared.cleared()
    }

    /// Where the value of this key is, if the key belongs to this store.
    async fn find(&self, key: &[u8]) -> Result<Found, Error> {
        let search = match self.shared.get(key)? {
            Answer::Known(found) => return Ok(found),
            Answer::OnDisk(search) => search,
        };
        // It is only closed together with the store.
        let _permit = self.reads.acquire().await;
        self.on_disk(move |shared, file| shared.search(&search, file))
            .await
    }

    /// The object of this key, if the key belongs to this store. The whole value is read into
    /// memory.
    pub async fn get(&self, key: &[u8]) -> Result<Found<Object>, Error> {
        let found = self.get_with_version(key).await?;
        Ok(found.without_version())
    }

    /// The same, and which version of the object it is. A save can be based on that, see
    /// [`Store::save_if`].
    pub async fn get_with_version(&self, key: &[u8]) -> Result<Found<(Object, Version)>, Error> {
        let (value, version) = match self.find(key).await? {
            Found::Elsewhere => return Ok(Found::Elsewhere),
            Found::Here(None) => return Ok(Found::Here(None)),
            Found::Here(Some(found)) => found,
        };
        let (data_type, value) = match value {
            Value::Small(object) => return Ok(Found::Here(Some((object, version)))),
            Value::Large(data_type, value) => (data_type, value),
        };
        let read = move |_: &Shared, file: &mut PageFile| {
            let mut bytes = Vec::new();
            file.read_into(&value, 0, usize::MAX, &mut bytes)?;
            Ok(bytes.into())
        };
        let bytes = self.on_disk(read).await?;
        let object = Object { data_type, bytes };
        Ok(Found::Here(Some((object, version))))
    }

    /// The same as a stream. A large value first waits for two of these buffers.
    pub async fn get_stream(
        &self,
        key: &[u8],
        buffers: &Arc<BufferPool>,
    ) -> Result<Found<ValueStream>, Error> {
        let found = self.get_stream_with_version(key, buffers).await?;
        Ok(found.without_version())
    }

    /// The same, and which version of the object it is.
    pub async fn get_stream_with_version(
        &self,
        key: &[u8],
        buffers: &Arc<BufferPool>,
    ) -> Result<Found<(ValueStream, Version)>, Error> {
        let mut pair = None;
        loop {
            let (value, version) = match self.find(key).await? {
                Found::Elsewhere => return Ok(Found::Elsewhere),
                Found::Here(None) => return Ok(Found::Here(None)),
                Found::Here(Some(found)) => found,
            };
            let (data_type, value) = match value {
                Value::Small(object) => {
                    let stream = ValueStream::small(object);
                    return Ok(Found::Here(Some((stream, version))));
                }
                Value::Large(data_type, value) => (data_type, value),
            };
            if let Some(pair) = pair {
                let stream = ValueStream::large(data_type, value, self.disk.clone(), pair);
                return Ok(Found::Here(Some((stream, version))));
            }
            // It is looked up again after waiting. Until then, its room can be used again.
            drop(value);
            pair = Some(buffers.take_pair().await);
        }
    }

    /// Writes the large values of a commit to this store, which it is for. Some may have been
    /// uploaded to one of these other stores, and are copied.
    pub async fn prepare(
        &self,
        part: &mut Changes,
        others: &[Arc<Self>],
        buffers: &Arc<BufferPool>,
    ) -> Result<(), Error> {
        let most_small = self.shared.most_small();
        let mut written = Vec::new();
        if part.large(most_small).next().is_some() {
            let changes = part.clone();
            let write =
                move |shared: &Shared, file: &mut PageFile| shared.write_large(&changes, file);
            written = self.on_disk(write).await?;
        }
        let elsewhere = part.uploaded_elsewhere(|large| self.shared.has(large));
        for (key, value) in elsewhere {
            let copy = self.copy_large(&value, others, buffers).await?;
            written.push((key, copy));
        }
        if !written.is_empty() {
            let flushed = self.flush().await?;
            for (key, value) in written {
                part.set_large(&key, value.after(&flushed))?;
            }
        }
        Ok(())
    }

    /// Copies a large value from one of the others to this store. It may wait for a buffer,
    /// because a commit holds nothing at this point that a stream needs to go on.
    async fn copy_large(
        &self,
        value: &Arc<Place>,
        others: &[Arc<Self>],
        buffers: &Arc<BufferPool>,
    ) -> Result<Unflushed, Error> {
        let mut others = others.iter();
        let from = others.find(|store| store.shared.has(value));
        let from = from.ok_or(Error::Invalid("a value was uploaded to another database"))?;
        let mut buffer = buffers.take_one().await;
        let size = value.size();
        let start = move |shared: &Shared, _: &mut PageFile| shared.start_upload(Some(size));
        let mut writing = self.on_disk(start).await?;
        while writing.size() < size {
            let (value, done) = (Arc::clone(value), writing.size());
            let read = move |_: &Shared, file: &mut PageFile| {
                buffer.load(file, &value, done)?;
                Ok(buffer)
            };
            buffer = from.on_disk(read).await?;
            let write = move |shared: &Shared, file: &mut PageFile| {
                shared.write_upload(&mut writing, file, buffer.bytes())?;
                Ok((writing, buffer))
            };
            (writing, buffer) = self.on_disk(write).await?;
        }
        Ok(writing.finish())
    }

    /// Writes a value to the disk while it arrives. It can be at most this large. Unless its size
    /// is known to be small, it first waits for two of these buffers.
    pub async fn upload(
        &self,
        input: impl AsyncRead,
        size: Option<u64>,
        largest: u64,
        buffers: &Arc<BufferPool>,
    ) -> Result<Upload, Error> {
        const WRONG_SIZE: Error = Error::Invalid("the value does not have the size that was given");
        let check_size = |total: u64| match size {
            _ if total > largest => Err(Error::TooLarge("the value is too large")),
            Some(size) if total > size => Err(WRONG_SIZE),
            _ => Ok(()),
        };
        check_size(size.unwrap_or(0))?;
        let mut input = pin!(input);
        let from_input = |error| Error::Input(Arc::new(error));
        let most_small = self.shared.most_small();

        let small = size.and_then(|size| usize::try_from(size).ok());
        if let Some(size) = small.filter(|size| *size < most_small) {
            // With room for one byte more, an input that is too long is noticed.
            let mut bytes = vec![0; size + 1];
            let count = read_full(input, &mut bytes).await.map_err(from_input)?;
            if count != size {
                return Err(WRONG_SIZE);
            }
            return Ok(Upload(Uploaded::Small(bytes[..size].into())));
        }

        let [mut part, mut spare] = buffers.take_pair().await;
        let start = |size| self.on_disk(move |shared, _| shared.start_upload(size));
        // An upload that cannot fit is refused before anything is read.
        let mut upload: Option<Writing> = match size {
            Some(size) => Some(start(Some(size)).await?),
            None => None,
        };
        let mut total = 0;
        let mut unflushed = 0;
        let mut flush = None;
        part.fill(input.as_mut()).await.map_err(from_input)?;
        let (writing, pair) = loop {
            total += part.bytes().len() as u64;
            check_size(total)?;
            let is_last = !part.is_full();
            if is_last && size.is_some_and(|size| size != total) {
                return Err(WRONG_SIZE);
            }
            let mut writing = match upload.take() {
                Some(upload) => upload,
                None if is_last && total < most_small as u64 => {
                    return Ok(Upload(Uploaded::Small(part.bytes().into())));
                }
                None => start(None).await?,
            };
            if part.bytes().is_empty() {
                break (writing, [part, spare]);
            }
            let written = start_job(&self.disk, move |shared, file| {
                shared.write_upload(&mut writing, file, part.bytes())?;
                Ok((writing, part))
            });
            // The next part is read while this one is written.
            if !is_last {
                let read = spare.fill(input.as_mut());
                read.await.map_err(from_input)?;
            }
            let (writing, used) = written.await.map_err(no_answer)??;
            if is_last {
                break (writing, [used, spare]);
            }
            unflushed += used.bytes().len() as u64;
            if unflushed >= self.shared.most_unflushed() {
                // Writing goes on while a flush runs, but only until it is time for the next one.
                if let Some(flush) = flush.take() {
                    finish_flush(flush).await?;
                }
                flush = Some(self.start_flush());
                unflushed = 0;
            }
            upload = Some(writing);
            (part, spare) = (spare, used);
        };
        // Others may wait for them.
        drop(pair);
        let value = writing.finish();
        if let Some(flush) = flush {
            // If it fails, this says why. The next one would only say that the store has stopped.
            finish_flush(flush).await?;
        }
        let flushed = self.flush().await?;
        Ok(Upload(Uploaded::Large(Arc::new(value.after(&flushed)))))
    }

    /// Merges everything that is saved by now. The answer comes when that is done.
    pub fn compact(&self) -> oneshot::Receiver<Result<(), Error>> {
        let (reply, result) = oneshot::channel();
        // If the thread is gone, nobody answers.
        let _ = self.jobs.send(Job::Compact(reply));
        result
    }

    pub fn status(&self) -> Status {
        let (space, used) = (self.shared.space(), self.shared.used());
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Status {
            store: self.number(),
            limit: space.limit(),
            used,
            free: space.free(used),
            fill: space.fill(used),
            share: self.shared.territory().own.share(),
            refused: count(&self.counters.refused),
            large_values: self.shared.large_values(),
            unmerged_tables: self.shared.new_tables(),
            saves: count(&self.counters.saves),
            save_time: Duration::from_nanos(count(&self.counters.save_nanos)),
            is_stopped: self.shared.is_stopped(),
        }
    }

    /// Lets the threads end, whoever still has this. All commits that are in the queue are saved
    /// before. Nobody may send another one after this. Reads and uploads that have begun give
    /// [`Error::Unavailable`] if they still need the disk.
    ///
    /// The first one who calls this gets a channel that ends once the folder is unlocked.
    pub fn close(&self) -> Option<oneshot::Receiver<()>> {
        self.jobs.close();
        drop(lock(&self.senders).take());
        lock(&self.closed).take()
    }
}

async fn finish_flush(flush: Flush) -> Result<Flushed, Error> {
    flush.await.map_err(no_answer)?
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.to_owned()).spawn(run)
}

/// Starts the threads that read and write the page file. They stop when nobody can send any
/// more.
fn start_disk_threads(
    shared: &Arc<Shared>,
    jobs: mpsc::UnboundedReceiver<DiskJob>,
) -> io::Result<Vec<JoinHandle<()>>> {
    let jobs = Arc::new(Mutex::new(jobs));
    let start = |_| {
        let (shared, jobs) = (Arc::clone(shared), Arc::clone(&jobs));
        let mut file = shared.open_file()?;
        spawn("staticdb-files", move || {
            loop {
                // One thread waits for the next job, and the others wait for their turn.
                let job = lock(&jobs).blocking_recv();
                let Some(job) = job else { return };
                job(&shared, &mut file);
            }
        })
    };
    (0..DISK_THREADS).map(start).collect()
}

/// Starts the thread that flushes large values. It stops when nobody can send any more.
fn start_flusher(
    shared: &Arc<Shared>,
    mut waiting: mpsc::UnboundedReceiver<Answered<Flushed>>,
) -> io::Result<JoinHandle<()>> {
    let shared = Arc::clone(shared);
    spawn("staticdb-flusher", move || {
        let mut replies = Vec::new();
        while waiting.blocking_recv_many(&mut replies, QUEUE) > 0 {
            let result = shared.flush();
            for reply in replies.drain(..) {
                // The caller may have stopped waiting.
                let _ = reply.send(result.clone());
            }
        }
    })
}

/// The threads that save memory tables and merge sorted tables.
struct Background {
    // The saver waits for the merger, so it has to stop first.
    saver: Worker,
    merger: Worker,
    /// Those who wait until everything is merged.
    compactions: Compactions,
}

type Compactions = Arc<Mutex<Wanted>>;

#[derive(Default)]
struct Wanted {
    /// Each one waits until everything up to this commit is merged.
    replies: Vec<(CommitNo, Answered<()>)>,
    /// Nobody works on it any more.
    ended: bool,
}

/// Lets nobody wait for a thread that is gone, even if it panicked.
struct EndCompactions(Compactions);

impl Drop for EndCompactions {
    fn drop(&mut self) {
        let mut waiting = lock(&self.0);
        waiting.ended = true;
        // Whoever waits for these gets an error.
        waiting.replies.clear();
    }
}

impl Background {
    fn start(shared: &Arc<Shared>, jobs: &Arc<Queue<Job>>) -> io::Result<Self> {
        let compactions = Compactions::default();
        let merger = start_merger(shared, jobs, &compactions)?;
        let saver = start_saver(shared, merger.signal.clone(), &compactions)?;
        // The program can have ended before this was finished.
        merger.signal.wake();
        saver.signal.wake();
        Ok(Self {
            saver,
            merger,
            compactions,
        })
    }
}

/// The newest commit that someone wants to be merged.
fn newest_wanted(compactions: &Compactions) -> Option<CommitNo> {
    let waiting = lock(compactions);
    let waiting = waiting.replies.iter();
    // The others have stopped waiting.
    let waiting = waiting.filter(|(_, reply)| !reply.is_closed());
    waiting.map(|(commit, _)| *commit).max()
}

/// Answers everyone who waits for a commit up to this one.
fn answer(compactions: &Compactions, last: CommitNo, result: &Result<(), Error>) {
    let mut waiting = lock(compactions);
    for (_, reply) in waiting
        .replies
        .extract_if(.., |(commit, _)| *commit <= last)
    {
        // The caller may have stopped waiting.
        let _ = reply.send(result.clone());
    }
}

/// Starts the thread that saves full memory tables.
fn start_saver(
    shared: &Arc<Shared>,
    merger: Signal,
    compactions: &Compactions,
) -> io::Result<Worker> {
    let (shared, compactions) = (Arc::clone(shared), Arc::clone(compactions));
    let save = move || -> Result<Next, Arc<io::Error>> {
        if !shared.has_full_table() || shared.is_closing() {
            return Ok(Next::Wait);
        }
        let attempt = || {
            merger.wait_until(|| shared.has_room_for_table() || shared.is_closing())?;
            shared.save_full_table().map_err(Arc::new)
        };
        let mut result = attempt();
        for _ in 0..MERGE_ROUNDS {
            match &result {
                // Merging may be using the last room right now, and makes more of it. It can also
                // have failed itself, because this thread used that room just before.
                Err(error) if error.kind() == io::ErrorKind::StorageFull => merger.wait_a_round(),
                _ => break,
            }
            result = attempt();
        }
        result?;
        merger.wake();
        Ok(Next::GoOn)
    };
    let end = EndCompactions(Arc::clone(&compactions));
    Worker::start("staticdb-saver", move || {
        let _ = &end;
        // Those who come later have nothing to do with this attempt.
        let wanted = newest_wanted(&compactions);
        let result = save();
        if let (Err(error), Some(last)) = (&result, wanted) {
            answer(&compactions, last, &Err(Error::Io(Arc::clone(error))));
        }
        result
    })
}

/// Starts the thread that merges sorted tables.
fn start_merger(
    shared: &Arc<Shared>,
    jobs: &Arc<Queue<Job>>,
    compactions: &Compactions,
) -> io::Result<Worker> {
    let (shared, compactions) = (Arc::clone(shared), Arc::clone(compactions));
    let jobs = Arc::clone(jobs);
    let files: io::Result<Vec<_>> = (0..MERGERS).map(|_| shared.open_file()).collect();
    let mut files = files?;
    let mut has_turn = false;
    let mut target = None;
    let end = EndCompactions(Arc::clone(&compactions));
    Worker::start("staticdb-merger", move || {
        let _ = &end;
        let refused = shared.space().wanted();
        // It stays the same until everything up to it is merged. Those who come later wait for
        // the next round, so nobody waits for more than two.
        target = target.or_else(|| newest_wanted(&compactions));
        let wanted = target;
        // It has to be checked first, or the last memory table could be saved right after
        // there was nothing to merge.
        let is_saved = wanted.is_none_or(|last| shared.is_saved(last));
        // While someone waits for everything to be merged, every second step is for that. The
        // others keep up with new commits.
        has_turn = !has_turn;
        let start = Instant::now();
        let mut result = Ok(Done::Nothing);
        if wanted.is_none() || !has_turn {
            result = shared.merge_tables(&mut files, None);
        }
        let mut is_merged = false;
        if wanted.is_some() && matches!(result, Ok(Done::Nothing)) {
            result = shared.merge_tables(&mut files, wanted);
            is_merged = matches!(result, Ok(Done::Nothing));
            if is_merged && has_turn {
                result = shared.merge_tables(&mut files, None);
            }
        }
        shared.shrink();

        let has_ended = matches!(result, Ok(Done::Nothing));
        if shared.has_full_table() || (has_ended && shared.should_save_early()) {
            // Saving a memory table can have failed while merging needed the room. The writer
            // sees to it, because only it can start a new one.
            let _ = jobs.send(Job::SaveEarly);
        } else if has_ended {
            shared.space().give_up(refused);
        }
        let result = result.map_err(Arc::new).map(|done| match done {
            Done::Nothing => Next::Wait,
            Done::Step => Next::GoOn,
            // It rests as long as it has worked, unless somebody waits for it.
            Done::Cleared if wanted.is_none() => Next::Rest(start.elapsed()),
            Done::Cleared => Next::GoOn,
        });
        if let Some(last) = wanted {
            if is_merged && is_saved {
                answer(&compactions, last, &Ok(()));
                target = None;
                // Others may have come since.
                return result.map(|_| Next::GoOn);
            } else if let Err(error) = &result {
                target = None;
                answer(&compactions, last, &Err(Error::Io(Arc::clone(error))));
            }
        }
        result
    })
}

/// A thread that does one kind of work whenever there is some.
struct Worker {
    signal: Signal,
    thread: Option<JoinHandle<()>>,
}

/// What a background thread does after a piece of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// There is no more work until somebody wakes it.
    Wait,
    GoOn,
    /// The rest is not urgent. It goes on after this time, or as soon as somebody wakes it.
    Rest(Duration),
}

/// Wakes a background thread, and waits for it.
#[derive(Clone, Default)]
struct Signal(Arc<(Mutex<Progress>, Condvar)>);

#[derive(Default)]
struct Progress {
    wanted: bool,
    /// The thread has to stop, or has stopped.
    ended: bool,
    /// How many times it has looked for work.
    rounds: u64,
    /// How many pieces of work it has finished or failed at.
    attempts: u64,
    /// Why the last attempt failed.
    error: Option<Arc<io::Error>>,
}

impl Worker {
    /// `work` does one piece of work. When it fails, it is tried again the next time that somebody
    /// wakes the thread.
    fn start(
        name: &str,
        mut work: impl FnMut() -> Result<Next, Arc<io::Error>> + Send + 'static,
    ) -> io::Result<Self> {
        /// Lets nobody wait for a thread that is gone, even if it panicked.
        struct End(Signal);
        impl Drop for End {
            fn drop(&mut self) {
                self.0.change(|now| now.ended = true);
            }
        }

        let signal = Signal::default();
        let end = End(signal.clone());
        let thread = spawn(name, move || {
            let signal = &end.0;
            loop {
                let mut now = signal.wait_while(|now| !now.wanted && !now.ended);
                if now.ended {
                    return;
                }
                now.wanted = false;
                drop(now);
                loop {
                    let result = work();
                    if matches!(result, Ok(Next::Wait)) {
                        // Somebody may wait for just that.
                        signal.change(|now| now.rounds += 1);
                        break;
                    }
                    let rest = match result {
                        Ok(Next::Rest(time)) => time,
                        _ => Duration::ZERO,
                    };
                    let mut must_stop = result.is_err();
                    signal.change(|now| {
                        now.rounds += 1;
                        now.attempts += 1;
                        now.error = result.err();
                        must_stop |= now.ended;
                    });
                    if must_stop {
                        break;
                    }
                    signal.rest(rest);
                }
            }
        })?;
        Ok(Self {
            signal,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.signal.change(|now| now.ended = true);
        if let Some(thread) = self.thread.take() {
            // It fails only if the thread panicked, and then it is gone.
            let _ = thread.join();
        }
    }
}

impl Signal {
    fn change(&self, change: impl FnOnce(&mut Progress)) {
        change(&mut lock(&self.0.0));
        self.0.1.notify_all();
    }

    fn wait_while(&self, condition: impl FnMut(&mut Progress) -> bool) -> MutexGuard<'_, Progress> {
        self.0
            .1
            .wait_while(lock(&self.0.0), condition)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the thread wait for this time, unless there is something new to do or it has to stop.
    fn rest(&self, time: Duration) {
        if !time.is_zero() {
            let is_quiet = |now: &mut Progress| !now.wanted && !now.ended;
            let result = self.0.1.wait_timeout_while(lock(&self.0.0), time, is_quiet);
            let (mut now, _) = result.unwrap_or_else(PoisonError::into_inner);
            // It looks for all kinds of work next, so this is done with it.
            now.wanted = false;
        }
    }

    /// Asks for all the work that there is, without waiting for it.
    fn wake(&self) {
        self.change(|now| now.wanted = true);
    }

    /// Waits for the piece of work that is being done now, or for the next one. It does not
    /// matter whether it works, or whether there is any.
    fn wait_a_round(&self) {
        let mut before = 0;
        self.change(|now| {
            before = now.rounds;
            now.wanted = true;
        });
        drop(self.wait_while(|now| now.rounds == before && !now.ended));
    }

    /// Asks for work until this is true. Fails if the work does.
    fn wait_until(&self, is_done: impl Fn() -> bool) -> Result<(), Arc<io::Error>> {
        if is_done() {
            return Ok(());
        }
        let mut before = 0;
        self.change(|now| {
            before = now.attempts;
            now.wanted = true;
        });
        let has_failed = |now: &Progress| now.attempts > before && now.error.is_some();
        let now = self.wait_while(|now| !is_done() && !now.ended && !has_failed(now));
        if is_done() {
            return Ok(());
        }
        let stopped = || Arc::new(io::Error::other("a background thread stopped"));
        Err(now.error.clone().unwrap_or_else(stopped))
    }
}

/// Nothing in this module panics while it holds a lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits until the store can take the next commit, or until saving a table fails.
fn make_room(store: &store::Store, saver: &Signal) -> Result<(), Error> {
    // A stopped store refuses the commit by itself.
    if store.shared().is_stopped() {
        return Ok(());
    }
    saver
        .wait_until(|| !store.must_wait())
        .map_err(Error::NotSaved)
}

/// Slows commits down while merging is behind, more and more the further it is.
fn pause(backlog: usize, last_commit: Duration) {
    if backlog > 0 {
        let backlog = u32::try_from(backlog).unwrap_or(u32::MAX);
        thread::sleep(last_commit.saturating_mul(backlog).min(4 * MOST_PAUSE) / 4);
    }
}

/// The writer thread: saves commits until the queue is closed and everything is settled.
fn run(store: &mut store::Store, background: &Background, counters: &Counters, queue: &Queue<Job>) {
    let mut jobs = VecDeque::new();
    loop {
        // Other stores may have settled something.
        store.settle();
        wake_others(store, background);
        // If a full memory table waits for another store, it cannot be saved yet, and nothing
        // can be added.
        if jobs.is_empty() || store.must_wait_for_others() {
            let patience = store.has_note().then_some(NOTE_AFTER);
            let can_end = jobs.is_empty() && !store.has_pending();
            match queue.receive(&mut jobs, patience, can_end) {
                Received::Items => {}
                // If it fails, the next group tries it again.
                Received::TimedOut => drop(store.save_note()),
                Received::Closed => break,
            }
            continue;
        }
        let group = next_group(store, &mut jobs);
        if !group.is_empty() {
            let saver = &background.saver.signal;
            commit(store, saver, counters, group);
            save_early_if_worth(store, saver);
        } else if let Some(job) = jobs.pop_front() {
            do_job(store, background, job);
        }
    }
    let _ = store.save_note();
}

/// Wakes the threads that have something to do now.
fn wake_others(store: &store::Store, background: &Background) {
    if store.shared().has_freed_space() {
        background.merger.signal.wake();
    }
    // A full table may have waited for a joint commit.
    if store.shared().has_full_table() {
        background.saver.signal.wake();
    }
}

/// Takes the commits from the front of the queue that fit into one group. Those that need
/// room in a full store will be refused.
fn next_group(
    store: &store::Store,
    jobs: &mut VecDeque<Job>,
) -> Vec<(Waiting, Option<QueuePlace>)> {
    let mut group = Vec::new();
    let mut size = 0;
    while let Some(Job::Commit(waiting, _)) = jobs.front() {
        size += MOST_ENTRY_HEAD + waiting.changes.size();
        if size > MAX_ENTRIES {
            break;
        }
        let Some(Job::Commit(mut waiting, place)) = jobs.pop_front() else {
            unreachable!("it was just there");
        };
        if waiting.changes.needs_room() && store.shared().is_full() {
            waiting.refused = Some(Error::StoreFull(store.shared().store_no()));
        }
        group.push((waiting, place));
    }
    group
}

fn do_job(store: &mut store::Store, background: &Background, job: Job) {
    let (saver, merger) = (&background.saver.signal, &background.merger.signal);
    match job {
        // There was nothing else in front.
        Job::Commit(..) | Job::Settled => {}
        Job::Compact(reply) => {
            match make_room(store, saver).and_then(|()| store.save_early()) {
                Ok(()) => {
                    let last = store.last_saved();
                    let mut waiting = lock(&background.compactions);
                    if !waiting.ended {
                        waiting.replies.push((last, reply));
                    }
                    drop(waiting);
                    saver.wake();
                    merger.wake();
                }
                Err(error) => {
                    // The caller may have stopped waiting.
                    let _ = reply.send(Err(error));
                }
            }
        }
        Job::MakeRoom => {
            save_early_if_worth(store, saver);
            // If looking for free space has failed before, it is tried again.
            merger.wake();
        }
        // This does not wake the merger, or both would keep waking each other if saving
        // fails.
        Job::SaveEarly => save_early_if_worth(store, saver),
        Job::ClearOut(number, is_needed) => {
            store.clear_out(number, is_needed);
            save_early_if_worth(store, saver);
            merger.wake();
        }
        Job::SaveMemory => {
            // If this fails, it is saved once it is full.
            let _ = make_room(store, saver).and_then(|()| store.save_early());
            saver.wake();
        }
    }
}

fn commit(
    store: &mut store::Store,
    saver: &Signal,
    counters: &Counters,
    group: Vec<(Waiting, Option<QueuePlace>)>,
) {
    // The places are free again at the end.
    let (group, _places): (Vec<_>, Vec<_>) = group.into_iter().unzip();
    if let Err(error) = make_room(store, saver) {
        return store.refuse(group, &error);
    }
    let start = Instant::now();
    store.save(group);
    let time = start.elapsed();
    let nanos = u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
    counters.saves.fetch_add(1, Ordering::Relaxed);
    counters.save_nanos.fetch_add(nanos, Ordering::Relaxed);
    pause(store.shared().backlog(), time);
}

/// Saves the memory table before it is full, if that makes room in a full store, or if something in
/// it can be unneeded. It also makes sure that a full one is saved.
fn save_early_if_worth(store: &mut store::Store, saver: &Signal) {
    if store.shared().should_save_early() {
        // If this fails, it is tried again when the next commit is refused.
        let _ = store.save_early();
    }
    // It can also be a new one, while the one from before has just been saved.
    if store.shared().has_full_table() {
        saver.wake();
    }
}
