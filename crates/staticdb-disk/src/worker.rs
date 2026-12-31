//! A store's threads and queues.
//!
//! Callers wait in async code, which does not hold a thread. Ordinary threads do all of
//! the disk work: one makes the commits, one saves full memory tables, one merges sorted
//! tables, one flushes large values, and several read and write the page file.

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::io;
use std::iter;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::io::AsyncRead;
use tokio::sync::{self, Semaphore, mpsc, oneshot};

use crate::buffers::{BufferPool, read_full};
use crate::changes::{Changes, Upload, Uploaded};
use crate::clearing::IsNeeded;
use crate::entries::{ENTRY_HEAD, MAX_ENTRIES};
use crate::queue::{Queue, QueuePlace};
use crate::space::Fill;
use crate::store;
use crate::store::{
    Answer, Checks, Done, ListPart, Listing, LookUp, Looked, Shared, Tried, Value, Waiting,
};
use crate::stream::{DiskJob, ValueStream, no_answer, start_job};
use crate::wal::Recovery;
use staticdb_files::{Disk, Flushed, PageFile, Place, Unflushed, Writing, is_stopped};
use staticdb_types::{ClearingNo, CommitNo, Error, Key, Version};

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
    /// How many commits and uploads were refused because the store was full.
    pub refused: u64,
    /// How many keys have a value over 255 KB.
    pub large_values: usize,
    /// How many sorted tables wait to be merged. With more than 8, commits are slowed down.
    pub unmerged_tables: usize,
    /// How many times the store has tried to save commits, and how long that took in total.
    /// Commits that wait at the same time are saved together.
    pub saves: u64,
    /// See [`Status::saves`].
    pub save_time: Duration,
    /// Whether commits are refused until the database is opened again, because a flush failed.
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
    /// It has a place in the queue until it is saved.
    Commit(Waiting, QueuePlace),
    Compact(Answered<()>),
    /// Something was refused because there is too little room, so look for more. It has
    /// [`Store::is_asked`], to take it back.
    MakeRoom(Arc<AtomicBool>),
    /// Merging is as far as it can get without what is in memory: a full table that is not
    /// saved yet, or deletes that would make room.
    SaveEarly,
    /// Only what this function says is needed from now on.
    ClearOut(ClearingNo, IsNeeded),
}

/// A store with its threads. An [`Error::Damaged`] from it always says in which store.
pub struct Store {
    jobs: Arc<Queue<Job>>,
    disk: mpsc::WeakUnboundedSender<DiskJob>,
    flushes: mpsc::WeakUnboundedSender<Answered<Flushed>>,
    /// The threads that use the page file end once this is gone. So the store can be closed while
    /// others still have it, even if one of them waits for a slow client.
    senders: Mutex<Option<Senders>>,
    /// How many reads can still be started. Streams have their own limit.
    reads: Semaphore,
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    /// Whether a [`Job::MakeRoom`] waits in the queue.
    is_asked: Arc<AtomicBool>,
    recovery: Recovery,
    /// Ends when all threads have finished and the folder is unlocked.
    closed: sync::Mutex<Option<oneshot::Receiver<()>>>,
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
        Ok(Self {
            jobs,
            disk: disk.downgrade(),
            flushes: flushes.downgrade(),
            senders: Mutex::new(Some(Senders {
                _disk: disk,
                _flushes: flushes,
            })),
            reads: Semaphore::new(QUEUE),
            shared,
            counters,
            is_asked: Arc::default(),
            recovery,
            closed: sync::Mutex::new(Some(closed)),
        })
    }

    #[cfg(any(test, feature = "testing"))]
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

    /// Whether it accepts no commits any more.
    pub fn is_stopped(&self) -> bool {
        self.shared.is_stopped()
    }

    /// Changes how many bytes the store may take.
    pub fn set_limit(&self, limit: u64) -> Result<(), Error> {
        self.shared.set_limit(limit)
    }

    pub const fn recovery(&self) -> Recovery {
        self.recovery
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

    /// Puts a commit into the queue, and gives what becomes of it. Large values have to be on the
    /// disk already, see [`Store::prepare`]. If the writer is gone, nobody answers.
    ///
    /// It is only saved if the checks that were looked up for it hold when it is its turn. If not, it
    /// gives [`Error::Changed`], or [`Error::Exists`] if there had to be no object. By then, whoever reads
    /// the objects again finds the newer versions.
    pub fn send(
        &self,
        changes: Changes,
        looked: Looked,
        place: QueuePlace,
    ) -> oneshot::Receiver<Result<Tried, Error>> {
        let (reply, result) = oneshot::channel();
        let waiting = Waiting::new(changes, looked, reply);
        let _ = self.jobs.send(Job::Commit(waiting, place));
        result
    }

    /// Looks up which versions the keys of these checks have now, for [`Store::send`].
    pub async fn look_up(&self, checks: &Arc<Checks>) -> Result<Looked, Error> {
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
        // One job is enough for everybody, and commits on both sides of it cannot share a flush.
        if !self.is_asked.swap(true, Ordering::AcqRel) {
            let _ = self.jobs.send(Job::MakeRoom(Arc::clone(&self.is_asked)));
        }
    }

    /// From now on, only objects for which this function gives `true` are needed. The others are removed
    /// in the background, without waiting for it. Large values go first. A table is written again only
    /// if a tenth of it or more is not needed. The rest goes when it is merged anyway, or with
    /// [`Store::compact`].
    ///
    /// The number stands for the answers of the function. It has to be higher than all before, or
    /// nothing happens.
    ///
    /// Whoever calls this promises for each key that is not needed:
    ///
    /// - It is never needed again, not even with a higher number.
    /// - No commit that is sent after this call changes it or has a check for it, and nobody asks for
    ///   it any more.
    /// - Every later opening is told the same number or a higher one. See [`Opening::clearing`]. So
    ///   the number has to be safely on a disk before this call.
    ///
    /// The function is asked by several threads at the same time. If it panics, the objects stay where
    /// they are.
    ///
    /// [`Opening::clearing`]: crate::Opening::clearing
    pub fn clear_out(&self, number: ClearingNo, is_needed: IsNeeded) {
        // Commits that were sent before this are saved before it.
        let _ = self.jobs.send(Job::ClearOut(number, is_needed));
    }

    /// Nothing that was not needed at this number can be on this disk any more. That stays true, also
    /// after a crash. Then it no longer matters what the function says about those keys.
    ///
    /// In doubt, it is a lower number, so the same store can also say a lower one later. It is 0 after
    /// a failed flush, until the store is opened again.
    #[cfg(any(test, feature = "testing"))]
    pub fn cleared(&self) -> ClearingNo {
        self.shared.cleared()
    }

    /// Where the value of this key is, and its version.
    async fn find(&self, key: &[u8]) -> Result<Option<(Value, Version)>, Error> {
        let answer = self.shared.get(key);
        let search = match answer.map_err(|error| error.in_store(self.number()))? {
            Answer::Known(found) => return Ok(found),
            Answer::OnDisk(search) => search,
        };
        // It is only closed together with the store.
        let _permit = self.reads.acquire().await;
        self.on_disk(move |shared, file| shared.search(&search, file))
            .await
    }

    /// The object of this key and its version. The whole value is read into memory.
    pub async fn get_with_version(
        &self,
        key: &[u8],
    ) -> Result<Option<(Arc<[u8]>, Version)>, Error> {
        let (value, version) = match self.find(key).await? {
            None => return Ok(None),
            Some((Value::Small(bytes), version)) => return Ok(Some((bytes, version))),
            Some((Value::Large(value), version)) => (value, version),
        };
        let read = move |_: &Shared, file: &mut PageFile| {
            let size = usize::try_from(value.size()).expect("it fits in memory");
            // Zeros first cost less than a copy from a `Vec` at the end, and half the memory.
            let mut bytes: Arc<[u8]> = iter::repeat_n(0, size).collect();
            let mut rest = Arc::get_mut(&mut bytes).expect("nobody else has it yet");
            file.read(&value, 0, value.size(), |piece| {
                let next = rest.split_off_mut(..piece.len());
                next.expect("it has the size of the value")
                    .copy_from_slice(piece);
            })?;
            Ok(bytes)
        };
        Ok(Some((self.on_disk(read).await?, version)))
    }

    /// The same as a stream. A large value first waits for two of these buffers.
    pub async fn get_stream(
        &self,
        key: &[u8],
        buffers: &Arc<BufferPool>,
    ) -> Result<Option<ValueStream>, Error> {
        let mut pair = None;
        loop {
            let value = match self.find(key).await? {
                None => return Ok(None),
                Some((Value::Small(bytes), _)) => return Ok(Some(ValueStream::small(bytes))),
                Some((Value::Large(value), _)) => value,
            };
            if let Some(pair) = pair {
                return Ok(Some(ValueStream::large(value, self.disk.clone(), pair)));
            }
            // It is looked up again after waiting. Until then, its room can be used again.
            drop(value);
            pair = Some(buffers.take_pair().await);
        }
    }

    /// A part of all objects that belong to this list, sorted the way they are on the disk. The first
    /// part comes after no key, and each other one after the `next` key of the part before it.
    ///
    /// Over all parts, everything that is there the whole time comes exactly once. What is saved or
    /// deleted meanwhile can be in it or not, always with a value that it had during the list. The same
    /// is true for objects that are not needed any more, see [`Store::clear_out`].
    ///
    /// If something cannot be read, or the store is closed, this gives an error instead of leaving
    /// something out. The same part can be tried again. It is an [`Error::Invalid`] if a prefix does not
    /// have the whole first field.
    pub async fn list(&self, listing: &Listing, after: Option<Key>) -> Result<ListPart, Error> {
        let listing = listing.clone();
        // It is only closed together with the store.
        let _permit = self.reads.acquire().await;
        self.on_disk(move |shared, file| shared.list(&listing, after, file))
            .await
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
    pub fn close(&self) {
        self.jobs.close();
        drop(lock(&self.senders).take());
    }

    /// Waits until the folder is unlocked, after [`Store::close`]. Several callers can wait for it.
    pub async fn closed(&self) {
        let mut closed = self.closed.lock().await;
        if let Some(end) = closed.as_mut() {
            // It fails only if the thread panicked, and then it is gone as well.
            let _ = end.await;
            *closed = None;
        }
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

/// Answers everyone who waits for a commit up to this one. While the store is closing, work can fail
/// only because of that. So nobody is told about it then, and [`EndCompactions`] ends the waiting.
///
/// If the work failed only because an earlier flush had stopped the store, those who wait get
/// [`Error::Unavailable`], like everybody else from now on. If the flush of the work itself failed, its
/// own error is kept, because that is the only place where the reason is told.
fn answer(
    shared: &Shared,
    compactions: &Compactions,
    last: CommitNo,
    result: Result<(), &Arc<io::Error>>,
) {
    if result.is_err() && shared.is_closing() {
        return;
    }
    let result = result.map_err(|error| match is_stopped(error) {
        true => Error::Unavailable,
        false => Error::Io {
            store: Some(shared.store_no()),
            error: Arc::clone(error),
        },
    });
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
    let save = move |shared: &Shared| -> Result<Next, Arc<io::Error>> {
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
        let result = save(&shared);
        if let (Err(error), Some(last)) = (&result, wanted) {
            answer(&shared, &compactions, last, Err(error));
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
        let has_full_table = shared.has_full_table();
        let has_made_room = result.is_ok() && !has_ended;
        if (has_full_table && has_made_room) || (has_ended && shared.should_save_early()) {
            // Saving a memory table can have failed while merging needed the room. The writer
            // sees to it, because only it can start a new one. Without more room, it would only fail
            // again and wake this thread, without end.
            let _ = jobs.send(Job::SaveEarly);
        } else if has_ended && !has_full_table {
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
                answer(&shared, &compactions, last, Ok(()));
                target = None;
                // Others may have come since.
                return result.map(|_| Next::GoOn);
            } else if let Err(error) = &result {
                target = None;
                answer(&shared, &compactions, last, Err(error));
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
        // It can change right after the thread has found nothing to do. So this asks again after each
        // round, or nobody would wake the thread.
        while !is_done() {
            let (mut rounds, mut attempts) = (0, 0);
            self.change(|now| {
                (rounds, attempts) = (now.rounds, now.attempts);
                now.wanted = true;
            });
            let now = self.wait_while(|now| now.rounds == rounds && !now.ended && !is_done());
            let has_failed = now.attempts > attempts && now.error.is_some();
            if (has_failed || now.ended) && !is_done() {
                let stopped = || Arc::new(io::Error::other("a background thread stopped"));
                return Err(now.error.clone().unwrap_or_else(stopped));
            }
        }
        Ok(())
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
        .map_err(|error| Error::NotSaved {
            store: Some(store.shared().store_no()),
            error,
        })
}

/// Slows commits down while merging is behind, more and more the further it is.
fn pause(backlog: usize, last_commit: Duration) {
    if backlog > 0 {
        let backlog = u32::try_from(backlog).unwrap_or(u32::MAX);
        thread::sleep(last_commit.saturating_mul(backlog).min(4 * MOST_PAUSE) / 4);
    }
}

/// The writer thread: does all jobs in order until the queue is closed.
fn run(store: &mut store::Store, background: &Background, counters: &Counters, queue: &Queue<Job>) {
    let mut jobs = VecDeque::new();
    while !jobs.is_empty() || queue.receive(&mut jobs) {
        let group = next_group(store, &mut jobs);
        if !group.is_empty() {
            let saver = &background.saver.signal;
            commit(store, saver, counters, group);
            save_early_if_worth(store, saver);
            if store.shared().has_freed_space() {
                background.merger.signal.wake();
            }
        } else if let Some(job) = jobs.pop_front() {
            do_job(store, background, job);
        }
    }
}

/// Takes the commits from the front of the queue that fit into one group. Those that need
/// room in a full store will be refused.
fn next_group(store: &store::Store, jobs: &mut VecDeque<Job>) -> Vec<(Waiting, QueuePlace)> {
    let mut group = Vec::with_capacity(jobs.len());
    let mut size = 0;
    while let Some(Job::Commit(waiting, _)) = jobs.front() {
        size += ENTRY_HEAD + waiting.changes.size();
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
        Job::Commit(..) => {}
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
        Job::MakeRoom(is_asked) => {
            // This comes first. Whoever asked before it is seen below, and whoever asks after it
            // gets a job of their own.
            is_asked.swap(false, Ordering::AcqRel);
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
    }
}

fn commit(
    store: &mut store::Store,
    saver: &Signal,
    counters: &Counters,
    group: Vec<(Waiting, QueuePlace)>,
) {
    // The places are free again at the end.
    let (group, _places): (Vec<_>, Vec<_>) = group.into_iter().unzip();
    if let Err(error) = make_room(store, saver) {
        return group.into_iter().for_each(|waiting| waiting.refuse(&error));
    }
    // Whoever gets an answer is counted by then.
    counters.saves.fetch_add(1, Ordering::Relaxed);
    let start = Instant::now();
    store.save(group);
    let time = start.elapsed();
    let nanos = u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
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
