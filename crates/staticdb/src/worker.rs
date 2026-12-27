//! A store's threads and queues.
//!
//! Callers wait in async code, which does not hold a thread. Ordinary threads do all of
//! the disk work: one makes the commits, one saves full memory tables, and several read.

use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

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
                    let saver = Saver::start(store.shared())?;
                    Ok((store, recovery, readers, saver))
                });
            match store {
                Ok((mut store, recovery, readers, saver)) => {
                    // If nobody waits for this any more, the queues are closed too.
                    let _ = opened.send(Ok((Arc::clone(store.shared()), recovery)));
                    run(&mut store, &saver, waiting);
                    drop(saver);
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

/// The thread that saves full memory tables.
struct Saver {
    state: Arc<(Mutex<SaverState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct SaverState {
    wanted: bool,
    /// The thread has to stop, or has stopped.
    ended: bool,
    /// How many times it has tried to save a table.
    attempts: u64,
    /// Why the last attempt failed.
    error: Option<Arc<io::Error>>,
}

impl Saver {
    fn start(shared: &Arc<Shared>) -> io::Result<Self> {
        /// Lets nobody wait for a thread that is gone, even if it panicked.
        struct End(Arc<(Mutex<SaverState>, Condvar)>);
        impl Drop for End {
            fn drop(&mut self) {
                lock(&self.0.0).ended = true;
                self.0.1.notify_all();
            }
        }

        let state = Arc::<(Mutex<SaverState>, Condvar)>::default();
        let (shared, end) = (Arc::clone(shared), End(Arc::clone(&state)));
        let thread = spawn("staticdb-saver", move || {
            let (state, changed) = &*end.0;
            loop {
                let mut now = wait_while(changed, lock(state), |now| !now.wanted && !now.ended);
                if now.ended {
                    return;
                }
                now.wanted = false;
                drop(now);
                while shared.has_full_table() {
                    let result = shared.save_full_table();
                    let mut now = lock(state);
                    now.attempts += 1;
                    now.error = result.err().map(Arc::new);
                    changed.notify_all();
                    if now.error.is_some() || now.ended {
                        break;
                    }
                }
            }
        })?;
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    /// Asks for all full tables to be saved, without waiting for it.
    fn wake(&self) {
        lock(&self.state.0).wanted = true;
        self.state.1.notify_all();
    }

    /// Waits until the store can take the next commit, or until saving a table fails.
    fn make_room(&self, store: &store::Store) -> Result<(), Error> {
        // A stopped store refuses the commit by itself.
        if !store.must_wait() || store.shared().is_stopped() {
            return Ok(());
        }
        let (state, changed) = &*self.state;
        let mut now = lock(state);
        let before = now.attempts;
        now.wanted = true;
        changed.notify_all();
        let now = wait_while(changed, now, |now| {
            store.must_wait() && !now.ended && now.attempts == before
        });
        if !store.must_wait() {
            return Ok(());
        }
        let stopped = || Arc::new(io::Error::other("the thread that saves tables stopped"));
        Err(Error::NotSaved(now.error.clone().unwrap_or_else(stopped)))
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        lock(&self.state.0).ended = true;
        self.state.1.notify_all();
        if let Some(thread) = self.thread.take() {
            // It fails only if the thread panicked, and then it is gone.
            let _ = thread.join();
        }
    }
}

/// Nothing in this module panics while it holds a lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_while<'a, T>(
    changed: &Condvar,
    guard: MutexGuard<'a, T>,
    condition: impl FnMut(&mut T) -> bool,
) -> MutexGuard<'a, T> {
    changed
        .wait_while(guard, condition)
        .unwrap_or_else(PoisonError::into_inner)
}

/// The writer thread: saves commits until nobody can send any more.
fn run(store: &mut store::Store, saver: &Saver, mut jobs: mpsc::Receiver<Job>) {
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
            let result = saver.make_room(store).and_then(|()| store.commit(&group));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::fake::{FakeDisk, Fault};
    use crate::object::DataType;

    fn job(key: &str, value: Vec<u8>) -> (Job, oneshot::Receiver<Result<CommitNo, Error>>) {
        let mut changes = Changes::new();
        changes.set(key, value, DataType::Block).unwrap();
        let (reply, result) = oneshot::channel();
        (Job { changes, reply }, result)
    }

    fn open(disk: &FakeDisk, settings: Settings) -> (store::Store, Recovery) {
        store::Store::open(Arc::new(disk.clone()), settings).unwrap()
    }

    fn start(disk: &FakeDisk, settings: Settings) -> impl Future<Output = Result<Store, Error>> {
        let disk = disk.clone();
        Store::start(move || Ok(disk), settings)
    }

    /// Runs the writer with these jobs already waiting, and gives the number of flushes.
    fn save(disk: &FakeDisk, jobs: impl IntoIterator<Item = Job>) -> u64 {
        let (mut store, _) = open(disk, Settings::NORMAL);
        let saver = Saver::start(store.shared()).unwrap();
        let before = disk.flushes();
        let (sender, receiver) = mpsc::channel(QUEUE);
        for job in jobs {
            assert!(sender.try_send(job).is_ok());
        }
        drop(sender);
        run(&mut store, &saver, receiver);
        drop(saver);
        disk.flushes() - before
    }

    #[test]
    fn waiting_commits_share_one_flush() {
        let disk = FakeDisk::new(1);
        let (jobs, results): (Vec<_>, Vec<_>) = (0..500)
            .map(|i| job(&format!("key{i}"), vec![1; 100]))
            .unzip();
        assert_eq!(save(&disk, jobs), 1);
        for (expected, mut result) in (1..).zip(results) {
            assert_eq!(result.try_recv().unwrap().unwrap(), CommitNo(expected));
        }
        let (store, recovery) = open(&disk.after_power_cut(1), Settings::NORMAL);
        assert_eq!(recovery.commits, 500);
        assert_eq!(store.shared().objects().len(), 500);
    }

    #[test]
    fn groups_stay_under_their_limit() {
        let disk = FakeDisk::new(1);
        // Two of these fit in 64 MiB, but not three.
        let (jobs, results): (Vec<_>, Vec<_>) = (0..5)
            .map(|i| job(&format!("key{i}"), vec![1; 30 << 20]))
            .unzip();
        // Three groups. They still fit in one memory table.
        assert_eq!(save(&disk, jobs), 3);
        for (expected, mut result) in (1..).zip(results) {
            assert_eq!(result.try_recv().unwrap().unwrap(), CommitNo(expected));
        }
    }

    #[test]
    fn a_failed_flush_is_reported_to_everyone_who_waits() {
        let disk = FakeDisk::new(1);
        drop(open(&disk, Settings::NORMAL));
        // Opening flushes the names of both folders, and writes and flushes the last
        // change of the manifest. Then come the write and the flush of the commit.
        disk.plan(Fault::Fail(6));
        let (jobs, results): (Vec<_>, Vec<_>) =
            (0..3).map(|i| job(&format!("key{i}"), vec![1])).unzip();
        save(&disk, jobs);
        for mut result in results {
            assert!(matches!(
                result.try_recv().unwrap(),
                Err(Error::ResultUnknown(_))
            ));
        }
    }

    #[test]
    fn a_caller_can_stop_waiting() {
        let disk = FakeDisk::new(1);
        let (first, result) = job("a", vec![1]);
        drop(result);
        let (second, mut result) = job("b", vec![2]);
        save(&disk, [first, second]);
        assert_eq!(result.try_recv().unwrap().unwrap(), CommitNo(2));
    }

    #[tokio::test]
    async fn a_stopped_store_can_still_be_read() {
        let disk = FakeDisk::new(1);
        let store = start(&disk, Settings::NORMAL).await.unwrap();
        let (a, _) = job("a", vec![1]);
        let (b, _) = job("b", vec![2]);
        store.commit(a.changes).await.unwrap();

        disk.plan(Fault::Fail(2));
        let unknown = store.commit(b.changes.clone()).await;
        assert!(matches!(unknown, Err(Error::ResultUnknown(_))));
        let refused = store.commit(b.changes).await;
        assert!(matches!(refused, Err(Error::Unavailable)));
        assert_eq!(store.get("a").await.unwrap().unwrap().bytes[..], [1]);
        assert_eq!(store.get("b").await.unwrap(), None);
        store.close().await;

        // The data did reach this disk, so opening it again shows it.
        let store = start(&disk.after_kill(), Settings::NORMAL).await.unwrap();
        assert_eq!(store.get("b").await.unwrap().unwrap().bytes[..], [2]);
        store.close().await;
    }
}
