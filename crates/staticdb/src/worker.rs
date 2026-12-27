//! A store's threads and queues.
//!
//! Callers wait in async code, which does not hold a thread. Ordinary threads do all of
//! the disk work: one makes the commits, one saves full memory tables, one merges sorted
//! tables, and several read.

#[cfg(test)]
mod tests;

use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use crate::disk::{Disk, RealDisk};
use crate::error::Error;
use crate::format::{ENTRY_HEAD, MAX_ENTRIES};
use crate::object::{Changes, CommitNo, Object, check_key};
use crate::store::{self, Answer, Search, Settings, Shared};
use crate::wal::Recovery;

/// How many commits can wait, and how many reads. Past that, callers wait for room in the
/// queue.
const QUEUE: usize = 1024;
/// How many threads read from the disk. An SSD does many reads at once.
const READERS: usize = 16;
/// How many threads merge tables at the same time.
const MERGERS: usize = 4;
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
    reads: mpsc::Sender<ReadJob>,
    shared: Arc<Shared>,
    recovery: Recovery,
    /// Ends when all threads have finished and the folder is unlocked.
    closed: oneshot::Receiver<()>,
}

/// A commit that waits for the writer thread.
struct Job {
    changes: Changes,
    reply: oneshot::Sender<Result<CommitNo, Error>>,
}

/// A read that waits for a disk thread.
struct ReadJob {
    search: Search,
    reply: oneshot::Sender<Result<Option<Object>, Error>>,
}

impl Store {
    /// Opens the store in this folder, and makes a new one if there is none.
    ///
    /// # Errors
    ///
    /// Fails if the store is already open, if a file is damaged, or if the folder
    /// cannot be used.
    pub async fn open(folder: impl AsRef<Path>) -> Result<Self, Error> {
        let folder = folder.as_ref().to_owned();
        Self::start(move || RealDisk::new(&folder), Settings::NORMAL).await
    }

    async fn start<D: Disk>(
        disk: impl FnOnce() -> io::Result<D> + Send + 'static,
        settings: Settings,
    ) -> Result<Self, Error> {
        let (jobs, waiting) = mpsc::channel(QUEUE);
        let (reads, waiting_reads) = mpsc::channel(QUEUE);
        let (opened, result) = oneshot::channel();
        let (finished, closed) = oneshot::channel();
        spawn("staticdb-writer", move || {
            let store = disk()
                .map_err(Error::from)
                .and_then(|disk| store::Store::open(Arc::new(disk), settings))
                .and_then(|(store, recovery)| {
                    let readers = start_readers(store.shared(), waiting_reads)?;
                    let merger = start_merger(store.shared())?;
                    let saver = start_saver(store.shared(), merger.signal.clone())?;
                    Ok((store, recovery, readers, saver, merger))
                });
            match store {
                Ok((mut store, recovery, readers, saver, merger)) => {
                    // If nobody waits for this any more, the queues are closed too.
                    let _ = opened.send(Ok((Arc::clone(store.shared()), recovery)));
                    run(&mut store, &saver.signal, waiting);
                    store.shared().close();
                    drop((saver, merger));
                    for reader in readers {
                        // It fails only if the thread panicked, and then it is gone.
                        let _ = reader.join();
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
        Ok(Self {
            jobs,
            reads,
            shared,
            recovery,
            closed,
        })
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
    /// * [`Error::ResultUnknown`]: opening the store again shows whether it was saved.
    /// * [`Error::Unavailable`]: nothing changed, and the store has to be opened again.
    pub async fn commit(&self, changes: Changes) -> Result<CommitNo, Error> {
        if changes.is_empty() {
            return Ok(self.shared.last_commit());
        }
        let (reply, result) = oneshot::channel();
        self.jobs
            .send(Job { changes, reply })
            .await
            .map_err(|_| Error::Unavailable)?;
        result.await.map_err(|_| {
            let error = io::Error::other("the writer thread stopped");
            Error::ResultUnknown(Arc::new(error))
        })?
    }

    /// The object of this key, or `None` if there is none. It never waits for commits.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: this can never be a key.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other keys
    ///   can still be read.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, key: &str) -> Result<Option<Object>, Error> {
        check_key(key)?;
        let search = match self.shared.get(key) {
            Answer::Known(object) => return Ok(object),
            Answer::OnDisk(search) => search,
        };
        let stopped = || Error::from(io::Error::other("the disk threads stopped"));
        let (reply, result) = oneshot::channel();
        self.reads
            .send(ReadJob { search, reply })
            .await
            .map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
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
            reads,
            closed,
            ..
        } = self;
        drop((jobs, reads));
        // It fails only if the thread panicked, and then it is gone as well.
        let _ = closed.await;
    }
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.to_owned()).spawn(run)
}

/// Starts the threads that read from the disk. They stop when nobody can send any more.
fn start_readers(
    shared: &Arc<Shared>,
    jobs: mpsc::Receiver<ReadJob>,
) -> io::Result<Vec<JoinHandle<()>>> {
    let jobs = Arc::new(Mutex::new(jobs));
    let start = |_| {
        let (shared, jobs) = (Arc::clone(shared), Arc::clone(&jobs));
        let mut reader = shared.reader()?;
        spawn("staticdb-reader", move || {
            loop {
                // One thread waits for the next job, and the others wait for their turn.
                let job = lock(&jobs).blocking_recv();
                let Some(job) = job else { return };
                if !job.reply.is_closed() {
                    let result = shared.search(&job.search, &mut reader);
                    // The caller may have stopped waiting.
                    let _ = job.reply.send(result);
                }
            }
        })
    };
    (0..READERS).map(start).collect()
}

/// Starts the thread that saves full memory tables.
fn start_saver(shared: &Arc<Shared>, merger: Signal) -> io::Result<Background> {
    let shared = Arc::clone(shared);
    Background::start("staticdb-saver", move || {
        if !shared.has_full_table() || shared.is_closing() {
            return Ok(false);
        }
        merger
            .wait_until(|| shared.has_room_for_table() || shared.is_closing())
            .map_err(|error| io::Error::new(error.kind(), error))?;
        shared.save_full_table()?;
        merger.wake();
        Ok(true)
    })
}

/// Starts the thread that merges sorted tables.
fn start_merger(shared: &Arc<Shared>) -> io::Result<Background> {
    let shared = Arc::clone(shared);
    let readers: io::Result<Vec<_>> = (0..MERGERS).map(|_| shared.reader()).collect();
    let mut readers = readers?;
    let merger = Background::start("staticdb-merger", move || {
        shared.merge_tables(&mut readers, false)
    })?;
    // The program can have ended before everything was merged.
    merger.signal.wake();
    Ok(merger)
}

/// A thread that does one kind of work whenever there is some.
struct Background {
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
    /// How many pieces of work it has finished or failed at.
    attempts: u64,
    /// Why the last attempt failed.
    error: Option<Arc<io::Error>>,
}

impl Background {
    /// `work` does one piece of work, and gives `false` if there is none. When it fails,
    /// it is tried again the next time that somebody wakes the thread.
    fn start(
        name: &str,
        mut work: impl FnMut() -> io::Result<bool> + Send + 'static,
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
                        break;
                    }
                    let mut must_stop = result.is_err();
                    signal.change(|now| {
                        now.attempts += 1;
                        now.error = result.err().map(Arc::new);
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

impl Drop for Background {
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
fn run(store: &mut store::Store, saver: &Signal, mut jobs: mpsc::Receiver<Job>) {
    // The program can have ended before a full table was saved.
    saver.wake();
    let mut waiting = Vec::new();
    while jobs.blocking_recv_many(&mut waiting, QUEUE) > 0 {
        let mut rest = waiting.drain(..).peekable();
        while let Some(first) = rest.next() {
            let mut size = ENTRY_HEAD + first.changes.size();
            let mut group = vec![first.changes];
            let mut replies = vec![first.reply];
            while let Some(job) = rest.next_if(|job| {
                size += ENTRY_HEAD + job.changes.size();
                size <= MAX_ENTRIES
            }) {
                group.push(job.changes);
                replies.push(job.reply);
            }

            let had_full_table = store.shared().has_full_table();
            let result = make_room(store, saver).and_then(|()| {
                let start = Instant::now();
                let result = store.commit(&group);
                pause(store.shared().backlog(), start.elapsed());
                result
            });
            if !had_full_table && store.shared().has_full_table() {
                saver.wake();
            }
            for (at, reply) in (0..).zip(replies) {
                let result = result.clone().map(|CommitNo(first)| CommitNo(first + at));
                // The caller may have stopped waiting.
                let _ = reply.send(result);
            }
        }
    }
}
