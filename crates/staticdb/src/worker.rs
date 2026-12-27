//! A store's thread and queue.
//!
//! Callers wait in async code, which does not hold a thread. One ordinary thread owns
//! the store and does all of its disk work.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use tokio::sync::{mpsc, oneshot};

use crate::disk::{Disk, RealDisk};
use crate::error::Error;
use crate::format::{ENTRY_HEAD, MAX_ENTRIES};
use crate::object::{Changes, CommitNo, Object, check_key};
use crate::store::{self, View};
use crate::wal::{self, Recovery};

/// How many commits can wait. Past that, callers wait for room in the queue.
const QUEUE: usize = 1024;

/// An open store: one folder with its own write-ahead log.
///
/// For now, all of its data has to fit in memory. It works with any async runtime. To
/// use it from several tasks, put it in an [`Arc`].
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
    view: Arc<View>,
    recovery: Recovery,
    /// Ends when the thread has finished and the folder is unlocked.
    closed: oneshot::Receiver<()>,
}

/// A commit that waits for the writer thread.
struct Job {
    changes: Changes,
    reply: oneshot::Sender<Result<CommitNo, Error>>,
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
        Self::start(move || RealDisk::new(&folder), wal::FILE_SIZE).await
    }

    async fn start<D: Disk>(
        disk: impl FnOnce() -> io::Result<D> + Send + 'static,
        wal_file_size: u64,
    ) -> Result<Self, Error> {
        let (jobs, waiting) = mpsc::channel(QUEUE);
        let (opened, result) = oneshot::channel();
        let (finished, closed) = oneshot::channel();
        thread::Builder::new()
            .name("staticdb-writer".to_owned())
            .spawn(move || {
                let store = disk()
                    .map_err(Error::from)
                    .and_then(|disk| store::Store::open(Arc::new(disk), wal_file_size));
                match store {
                    Ok((store, recovery)) => {
                        // If nobody waits for this any more, the queue is closed too.
                        let _ = opened.send(Ok((store.view(), recovery)));
                        run(store, waiting);
                    }
                    Err(error) => {
                        let _ = opened.send(Err(error));
                    }
                }
                // The store is gone by now, so its folder is unlocked.
                let _ = finished.send(());
            })?;

        let (view, recovery) = result
            .await
            .map_err(|_| io::Error::other("the writer thread stopped"))??;
        Ok(Self {
            jobs,
            view,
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
            return Ok(self.view.last_commit());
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
    /// Fails if this can never be a key: it is empty or over 65,535 bytes.
    #[expect(
        clippy::unused_async,
        reason = "it will wait for the disk once data can be larger than memory"
    )]
    pub async fn get(&self, key: &str) -> Result<Option<Object>, Error> {
        check_key(key)?;
        Ok(self.view.get(key))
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
        let Self { jobs, closed, .. } = self;
        drop(jobs);
        // It fails only if the thread panicked, and then it is gone as well.
        let _ = closed.await;
    }
}

/// The writer thread: saves commits until nobody can send any more.
fn run(mut store: store::Store, mut jobs: mpsc::Receiver<Job>) {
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

            let result = store.commit(&group);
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

    /// Runs the writer with these jobs already waiting, and gives the number of flushes.
    fn save(disk: &FakeDisk, jobs: impl IntoIterator<Item = Job>) -> u64 {
        let (store, _) = store::Store::open(Arc::new(disk.clone()), wal::FILE_SIZE).unwrap();
        let before = disk.flushes();
        let (sender, receiver) = mpsc::channel(QUEUE);
        for job in jobs {
            assert!(sender.try_send(job).is_ok());
        }
        drop(sender);
        run(store, receiver);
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
        let (store, recovery) =
            store::Store::open(Arc::new(disk.after_power_cut(1)), wal::FILE_SIZE).unwrap();
        assert_eq!(recovery.commits, 500);
        assert_eq!(store.view().objects().len(), 500);
    }

    #[test]
    fn groups_stay_under_their_limit() {
        let disk = FakeDisk::new(1);
        // Two of these fit in 64 MiB, but not three.
        let (jobs, results): (Vec<_>, Vec<_>) = (0..5)
            .map(|i| job(&format!("key{i}"), vec![1; 30 << 20]))
            .unzip();
        // Three groups, and the last one starts a new file, which is flushed too.
        assert_eq!(save(&disk, jobs), 4);
        for (expected, mut result) in (1..).zip(results) {
            assert_eq!(result.try_recv().unwrap().unwrap(), CommitNo(expected));
        }
    }

    #[test]
    fn a_failed_flush_is_reported_to_everyone_who_waits() {
        let disk = FakeDisk::new(1);
        drop(store::Store::open(Arc::new(disk.clone()), wal::FILE_SIZE).unwrap());
        // Opening flushes the names of both folders. Then come the write and the flush.
        disk.plan(Fault::Fail(4));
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
        let start = |disk: &FakeDisk| {
            let disk = disk.clone();
            Store::start(move || Ok(disk), wal::FILE_SIZE)
        };
        let store = start(&disk).await.unwrap();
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
        let store = start(&disk.after_kill()).await.unwrap();
        assert_eq!(store.get("b").await.unwrap().unwrap().bytes[..], [2]);
        store.close().await;
    }
}
