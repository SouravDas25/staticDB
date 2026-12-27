//! A store's threads and queues.
//!
//! Callers wait in async code, which does not hold a thread. Ordinary threads do all of
//! the disk work: one makes the commits, one saves full memory tables, one merges sorted
//! tables, one flushes large values, and several read and write the page file.

#[cfg(test)]
mod tests;

use std::io;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::io::AsyncRead;
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::disk::{Disk, RealDisk};
use crate::error::Error;
use crate::format::{ENTRY_HEAD, MAX_ENTRIES};
use crate::large::Uploading;
use crate::object::{Changes, CommitNo, Object, Upload, Uploaded, check_key};
use crate::pages::PageFile;
use crate::space::Fill;
use crate::store::{self, Answer, Flushed, Settings, Shared, Value};
use crate::stream::{DiskJob, ValueStream, no_answer, read_part, start_job};
use crate::wal::Recovery;

/// How many commits can wait, and how many reads. Past that, callers wait for room in the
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

/// An open store: one folder that holds its data and write-ahead log.
///
/// It works with any async runtime. To use it from several tasks, put it in an [`Arc`].
///
/// ```no_run
/// # async fn example() -> Result<(), staticdb::Error> {
/// use staticdb::{Changes, DataType, Store};
///
/// let store = Store::open("my-data").await?;
///
/// let mut changes = Changes::new();
/// changes.set("user1", *b"Ana", DataType::label("text/plain")?)?;
/// changes.delete("user2")?;
/// store.commit(changes).await?;
///
/// let user = store.get("user1").await?.expect("it was just saved");
/// assert_eq!(&user.bytes[..], b"Ana");
/// store.close().await;
/// # Ok(())
/// # }
/// ```
pub struct Store {
    jobs: mpsc::Sender<Job>,
    disk: mpsc::UnboundedSender<DiskJob>,
    flushes: mpsc::UnboundedSender<Reply<Flushed>>,
    /// How many reads can still be started. Streams have their own limit.
    reads: Semaphore,
    /// How many streams can still be opened, because each one takes some memory.
    streams: Arc<Semaphore>,
    largest_value: u64,
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    recovery: Recovery,
    /// Ends when all threads have finished and the folder is unlocked.
    closed: oneshot::Receiver<()>,
}

/// How a store is opened.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    /// How many bytes the store may take, at least 4 GiB. It covers everything that the
    /// store writes. Without a limit, it is 80% of the disk. New values are refused some
    /// way before the limit is reached, usually at 90% of it.
    pub limit: Option<u64>,
    /// The largest value that the store accepts, 1 GiB by default. Larger ones that are there
    /// already can still be read.
    pub largest_value: u64,
    /// How much memory all uploads, and all downloads of large values, can take together,
    /// 256 MiB by default. Each one takes half a MiB. If there is too little, new ones wait.
    pub stream_memory: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            limit: None,
            largest_value: 1 << 30,
            stream_memory: 256 << 20,
        }
    }
}

/// What a store is doing, for monitoring.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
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
    /// How many keys have a value over 256 KiB.
    pub large_values: usize,
    /// How many sorted tables wait to be merged. With more than 8, commits are slowed down.
    pub unmerged_tables: usize,
    /// How many times the store has tried to save commits, and how long that took in total.
    /// Commits that wait at the same time are saved together.
    pub saves: u64,
    /// See [`Status::saves`].
    pub save_time: Duration,
    /// Whether commits are refused until the store is opened again, because a flush failed.
    pub is_stopped: bool,
}

#[derive(Debug, Default)]
struct Counters {
    refused: AtomicU64,
    saves: AtomicU64,
    save_nanos: AtomicU64,
}

type Reply<T> = oneshot::Sender<Result<T, Error>>;

/// Something that waits for the writer thread.
enum Job {
    Commit(Changes, Reply<CommitNo>),
    Compact(Reply<()>),
    /// Something was refused because there is too little room, so look for more.
    MakeRoom,
    /// Merging is as far as it can get without what is in memory: a full table that is not
    /// saved yet, or deletes that would make room.
    SaveEarly,
}

const VALUE_TOO_LARGE: Error = Error::TooLarge("the value is too large");

/// How much memory a stream takes: a part on each side.
const STREAM_MEMORY: usize = 512 << 10;

impl Store {
    /// Opens the store in this folder, and makes a new one if there is none. It may take 80%
    /// of the disk.
    ///
    /// # Errors
    ///
    /// Fails if the store is already open, if a file is damaged, if the folder cannot be
    /// used, or if 80% of the disk is less than 4 GiB.
    pub async fn open(folder: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(folder, Options::default()).await
    }

    /// The same as [`Store::open`], with other options.
    ///
    /// # Errors
    ///
    /// The same, and if the limit is below 4 GiB.
    pub async fn open_with(folder: impl AsRef<Path>, options: Options) -> Result<Self, Error> {
        let folder = folder.as_ref().to_owned();
        Self::start(move || RealDisk::new(&folder), Settings::NORMAL, options).await
    }

    async fn start<D: Disk>(
        disk: impl FnOnce() -> io::Result<D> + Send + 'static,
        settings: Settings,
        options: Options,
    ) -> Result<Self, Error> {
        let (jobs, waiting) = mpsc::channel(QUEUE);
        let (disk_jobs, waiting_disk_jobs) = mpsc::unbounded_channel();
        let (flushes, waiting_flushes) = mpsc::unbounded_channel();
        let (opened, result) = oneshot::channel();
        let (finished, closed) = oneshot::channel();
        let counters = Arc::<Counters>::default();
        let writer_counters = Arc::clone(&counters);
        let to_writer = jobs.downgrade();
        spawn("staticdb-writer", move || {
            let store = disk()
                .map_err(Error::from)
                .and_then(|disk| store::Store::open(Arc::new(disk), settings, options.limit))
                .and_then(|(store, recovery)| {
                    let shared = store.shared();
                    let mut threads = start_disk_threads(shared, waiting_disk_jobs)?;
                    threads.push(start_flusher(shared, waiting_flushes)?);
                    let background = Background::start(shared, to_writer)?;
                    Ok((store, recovery, threads, background))
                });
            match store {
                Ok((mut store, recovery, threads, background)) => {
                    // If nobody waits for this any more, the queues are closed too.
                    let _ = opened.send(Ok((Arc::clone(store.shared()), recovery)));
                    run(&mut store, &background, &writer_counters, waiting);
                    store.shared().close();
                    drop(background);
                    for thread in threads {
                        // It fails only if the thread panicked, and then it is gone.
                        let _ = thread.join();
                    }
                    drop(store);
                }
                Err(error) => {
                    let _ = opened.send(Err(error));
                }
            }
            // The store is gone by now, so its folder is unlocked.
            let _ = finished.send(());
        })?;

        let (shared, recovery) = result
            .await
            .map_err(|_| io::Error::other("the writer thread stopped"))??;
        let streams = (options.stream_memory / STREAM_MEMORY).clamp(1, Semaphore::MAX_PERMITS);
        Ok(Self {
            jobs,
            disk: disk_jobs,
            flushes,
            reads: Semaphore::new(QUEUE),
            streams: Arc::new(Semaphore::new(streams)),
            largest_value: options.largest_value,
            shared,
            counters,
            recovery,
            closed,
        })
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
        let (reply, result) = oneshot::channel();
        // If the thread is gone, nobody answers.
        let _ = self.flushes.send(reply);
        result.await.map_err(no_answer)?
    }

    /// Saves all of these changes together or none of them, and gives the commit's
    /// number. Once it returns `Ok`, they survive a crash or power cut.
    ///
    /// Commits that are waiting at the same time are saved with one flush. No changes
    /// at all are not a commit, and give the number of the last one.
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
    /// * [`Error::Invalid`]: a value was uploaded to another store.
    /// * [`Error::ResultUnknown`]: opening the store again shows whether it was saved.
    /// * [`Error::Unavailable`]: nothing changed, and the store has to be opened again.
    pub async fn commit(&self, mut changes: Changes) -> Result<CommitNo, Error> {
        if changes.is_empty() {
            return Ok(self.shared.last_commit());
        }
        if !changes.uploaded().all(|value| self.shared.has(value)) {
            return Err(Error::Invalid("a value was uploaded to another store"));
        }
        let large = changes.large(self.shared.most_small());
        if let Some(largest) = large.map(|(_, value)| value.len() as u64).max() {
            if largest > self.largest_value {
                return Err(VALUE_TOO_LARGE);
            }
            let written;
            let write = move |shared: &Shared, file: &mut PageFile| {
                let written = shared.write_large(&changes, file)?;
                Ok((changes, written))
            };
            (changes, written) = self.count_refused(self.on_disk(write).await)?;
            let flushed = self.flush().await?;
            for (key, value) in written {
                changes.set_large(&key, value.after(&flushed))?;
            }
        }
        let (reply, result) = oneshot::channel();
        self.jobs
            .send(Job::Commit(changes, reply))
            .await
            .map_err(|_| Error::Unavailable)?;
        let result = result.await.map_err(|_| {
            let error = io::Error::other("the writer thread stopped");
            Error::ResultUnknown(Arc::new(error))
        })?;
        self.count_refused(result)
    }

    fn count_refused<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if matches!(result, Err(Error::StoreFull)) {
            self.counters.refused.fetch_add(1, Ordering::Relaxed);
            // If the queue is full, other commits lead there too.
            let _ = self.jobs.try_send(Job::MakeRoom);
        }
        result
    }

    /// Reads a value from this stream and writes it to the disk while it arrives, so it
    /// never has to fit in memory. It belongs to no key until it is committed with
    /// [`Changes::set_uploaded`].
    ///
    /// Give the size if it is known. Then there is certain to be room for all of it, and an
    /// upload that ends too early is noticed.
    ///
    /// If this fails or the caller stops waiting, nothing is left behind.
    ///
    /// ```no_run
    /// # async fn example(store: staticdb::Store) -> Result<(), staticdb::Error> {
    /// # let video: &[u8] = &[];
    /// use staticdb::{Changes, DataType};
    ///
    /// let value = store.upload(video, None).await?;
    /// let mut changes = Changes::new();
    /// changes.set_uploaded("video1", value, DataType::label("video/mp4")?)?;
    /// store.commit(changes).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::Input`]: the stream could not be read.
    /// * [`Error::Invalid`]: the value does not have the size that was given.
    /// * [`Error::TooLarge`]: it is over the limit for one value.
    /// * [`Error::StoreFull`]: there is no room for it.
    /// * [`Error::NotSaved`]: it could not be written. It is safe to try again.
    /// * [`Error::Unavailable`]: the store has to be opened again.
    pub async fn upload(&self, input: impl AsyncRead, size: Option<u64>) -> Result<Upload, Error> {
        let result = self.try_upload(input, size).await;
        self.count_refused(result)
    }

    async fn try_upload(&self, input: impl AsyncRead, size: Option<u64>) -> Result<Upload, Error> {
        const WRONG_SIZE: Error = Error::Invalid("the value does not have the size that was given");
        let check_size = |total: u64| match size {
            _ if total > self.largest_value => Err(VALUE_TOO_LARGE),
            Some(size) if total > size => Err(WRONG_SIZE),
            _ => Ok(()),
        };
        check_size(size.unwrap_or(0))?;
        // It is only closed together with the store.
        let _memory = self.streams.acquire().await;
        let part_size = self.shared.most_small();
        let start = |size| self.on_disk(move |shared, _| shared.start_upload(size));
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
            let written = start_job(&self.disk, move |shared, file| {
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
        let flushed = self.flush().await?;
        Ok(Upload(Uploaded::Large(value.after(&flushed))))
    }

    /// The object of this key, or `None` if there is none. It never waits for commits.
    ///
    /// The whole value is read into memory. See [`Store::get_stream`] for large ones.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: this can never be a key.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other keys
    ///   can still be read.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, key: &str) -> Result<Option<Object>, Error> {
        let (data_type, value) = match self.find(key).await? {
            None => return Ok(None),
            Some(Value::Small(object)) => return Ok(Some(object)),
            Some(Value::Large(data_type, value)) => (data_type, value),
        };
        let read = move |_: &Shared, file: &mut PageFile| {
            let mut bytes = Vec::new();
            value.read(file, 0, usize::MAX, &mut bytes)?;
            Ok(bytes.into())
        };
        let bytes = self.on_disk(read).await?;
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
    /// The same as for [`Store::get`].
    pub async fn get_stream(&self, key: &str) -> Result<Option<ValueStream>, Error> {
        let value = match self.find(key).await? {
            None => return Ok(None),
            Some(Value::Small(object)) => return Ok(Some(ValueStream::small(object))),
            // It is looked up again after waiting. Until then, its slots can be used again.
            Some(Value::Large(..)) => {
                let memory = Arc::clone(&self.streams).acquire_owned().await;
                let memory = memory.expect("it is only closed together with the store");
                (self.find(key).await?, memory)
            }
        };
        Ok(match value {
            (None, _) => None,
            (Some(Value::Small(object)), _) => Some(ValueStream::small(object)),
            (Some(Value::Large(data_type, value)), memory) => Some(ValueStream::large(
                data_type,
                value,
                self.disk.downgrade(),
                self.shared.most_small(),
                memory,
            )),
        })
    }

    async fn find(&self, key: &str) -> Result<Option<Value>, Error> {
        check_key(key)?;
        let search = match self.shared.get(key)? {
            Answer::Known(value) => return Ok(value),
            Answer::OnDisk(search) => search,
        };
        // It is only closed together with the store.
        let _permit = self.reads.acquire().await;
        self.on_disk(move |shared, file| shared.search(&search, file))
            .await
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
        let (reply, result) = oneshot::channel();
        self.jobs
            .send(Job::Compact(reply))
            .await
            .map_err(|_| Error::Unavailable)?;
        result.await.map_err(no_answer)?
    }

    /// Changes how many bytes the store may take. It can also be less than it takes now.
    /// Then the store is full until enough is deleted.
    ///
    /// # Errors
    ///
    /// Fails if it is less than 4 GiB.
    pub fn set_limit(&self, limit: u64) -> Result<(), Error> {
        self.shared.set_limit(limit)
    }

    /// Numbers for monitoring. Getting them takes no time.
    #[must_use]
    pub fn status(&self) -> Status {
        let (space, used) = (self.shared.space(), self.shared.used());
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Status {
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

    /// What was found when the store was opened.
    #[must_use]
    pub const fn recovery(&self) -> Recovery {
        self.recovery
    }

    /// Saves the commits that are waiting and unlocks the folder.
    ///
    /// Dropping the store does the same in the background. No confirmed commit is lost
    /// either way, but only after `close` is it certain that the folder can be opened
    /// again.
    pub async fn close(self) {
        let Self {
            jobs,
            disk,
            flushes,
            closed,
            ..
        } = self;
        drop((jobs, disk, flushes));
        // It fails only if the thread panicked, and then it is gone as well.
        let _ = closed.await;
    }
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
        spawn("staticdb-disk", move || {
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
    mut waiting: mpsc::UnboundedReceiver<Reply<Flushed>>,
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

type Compactions = Arc<Mutex<Waiting>>;

#[derive(Default)]
struct Waiting {
    /// Each one waits until everything up to this commit is merged.
    replies: Vec<(CommitNo, Reply<()>)>,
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
    fn start(shared: &Arc<Shared>, jobs: mpsc::WeakSender<Job>) -> io::Result<Self> {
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
    let save = move || -> Result<bool, Arc<io::Error>> {
        if !shared.has_full_table() || shared.is_closing() {
            return Ok(false);
        }
        merger.wait_until(|| shared.has_room_for_table() || shared.is_closing())?;
        let mut result = shared.save_full_table();
        for _ in 0..MERGE_ROUNDS {
            match &result {
                // Merging may be using the last room right now, and makes more of it.
                Err(error) if error.kind() == io::ErrorKind::StorageFull => merger.wait_a_round(),
                _ => break,
            }
            result = shared.save_full_table();
        }
        result.map_err(Arc::new)?;
        merger.wake();
        Ok(true)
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
    jobs: mpsc::WeakSender<Job>,
    compactions: &Compactions,
) -> io::Result<Worker> {
    let (shared, compactions) = (Arc::clone(shared), Arc::clone(compactions));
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
        let mut result = Ok(false);
        if wanted.is_none() || !has_turn {
            result = shared.merge_tables(&mut files, None);
        }
        let mut is_merged = false;
        if wanted.is_some() && matches!(result, Ok(false)) {
            result = shared.merge_tables(&mut files, wanted);
            is_merged = matches!(result, Ok(false));
            if is_merged && has_turn {
                result = shared.merge_tables(&mut files, None);
            }
        }
        shared.shrink();

        let has_ended = matches!(result, Ok(false));
        if shared.has_full_table() || (has_ended && shared.should_save_early()) {
            // Saving a memory table can have failed while merging needed the room. The writer
            // sees to it, because only it can start a new one. If its queue is full, it is
            // busy, and commits lead there too.
            if let Some(jobs) = jobs.upgrade() {
                let _ = jobs.try_send(Job::SaveEarly);
            }
        } else if has_ended {
            shared.space().give_up(refused);
        }
        let result = result.map_err(Arc::new);
        if let Some(last) = wanted {
            if is_merged && is_saved {
                answer(&compactions, last, &Ok(()));
                target = None;
                // Others may have come since.
                return result.map(|_| true);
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
    /// `work` does one piece of work, and gives `false` if there is none. When it fails,
    /// it is tried again the next time that somebody wakes the thread.
    fn start(
        name: &str,
        mut work: impl FnMut() -> Result<bool, Arc<io::Error>> + Send + 'static,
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
                    if matches!(result, Ok(false)) {
                        // Somebody may wait for just that.
                        signal.change(|now| now.rounds += 1);
                        break;
                    }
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

/// The writer thread: saves commits until nobody can send any more.
fn run(
    store: &mut store::Store,
    background: &Background,
    counters: &Counters,
    mut jobs: mpsc::Receiver<Job>,
) {
    let (saver, merger) = (&background.saver.signal, &background.merger.signal);
    let mut waiting = Vec::new();
    while jobs.blocking_recv_many(&mut waiting, QUEUE) > 0 {
        let mut rest = waiting.drain(..).peekable();
        while rest.peek().is_some() {
            let (mut group, mut replies) = (Vec::new(), Vec::new());
            let mut size = 0;
            while let Some(Job::Commit(changes, reply)) = rest.next_if(|job| match job {
                Job::Commit(changes, _) => {
                    size += ENTRY_HEAD + changes.size();
                    size <= MAX_ENTRIES
                }
                Job::Compact(_) | Job::MakeRoom | Job::SaveEarly => false,
            }) {
                if changes.needs_room() && store.shared().is_full() {
                    // The caller may have stopped waiting, here and below.
                    let _ = reply.send(Err(Error::StoreFull));
                    continue;
                }
                group.push(changes);
                replies.push(reply);
            }
            if !group.is_empty() {
                let result = commit(store, saver, counters, &group);
                // This frees the slots of uploaded values that were not saved.
                drop(group);
                for (at, reply) in (0..).zip(replies) {
                    let result = result.clone().map(|CommitNo(first)| CommitNo(first + at));
                    let _ = reply.send(result);
                }
                if store.shared().has_freed_slots() {
                    merger.wake();
                }
            }
            match rest.next_if(|job| !matches!(job, Job::Commit(..))) {
                None | Some(Job::Commit(..)) => {}
                Some(Job::Compact(reply)) => {
                    match make_room(store, saver).and_then(|()| store.save_early()) {
                        Ok(()) => {
                            let last = store.shared().last_commit();
                            let mut waiting = lock(&background.compactions);
                            if !waiting.ended {
                                waiting.replies.push((last, reply));
                            }
                            drop(waiting);
                            saver.wake();
                            merger.wake();
                        }
                        Err(error) => {
                            let _ = reply.send(Err(error));
                        }
                    }
                }
                Some(Job::MakeRoom) => {
                    save_early_if_worth(store, saver);
                    // If looking for free space has failed before, it is tried again.
                    merger.wake();
                }
                // This does not wake the merger, or both would keep waking each other if
                // saving fails.
                Some(Job::SaveEarly) => save_early_if_worth(store, saver),
            }
        }
    }
}

fn commit(
    store: &mut store::Store,
    saver: &Signal,
    counters: &Counters,
    group: &[Changes],
) -> Result<CommitNo, Error> {
    let result = make_room(store, saver).and_then(|()| {
        let start = Instant::now();
        let result = store.commit(group);
        let time = start.elapsed();
        let nanos = u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
        counters.saves.fetch_add(1, Ordering::Relaxed);
        counters.save_nanos.fetch_add(nanos, Ordering::Relaxed);
        pause(store.shared().backlog(), time);
        result
    });
    save_early_if_worth(store, saver);
    result
}

/// Saves the memory table before it is full, if that makes room in a full store. It also
/// makes sure that a full one is saved.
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
