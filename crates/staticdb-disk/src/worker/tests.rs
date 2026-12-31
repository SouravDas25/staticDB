mod buffers;
mod clearing;
mod full;
mod listing;
mod space;
mod streams;
mod versions;

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use tokio::io::AsyncRead;
use tokio::sync::oneshot::error::TryRecvError;

use super::*;
use crate::changes::Upload;
use crate::compaction::Limits;
use crate::space::Reserve;
use crate::store::testing::with_cache;
use crate::store::{Settings, Value};
use crate::stream::ValueStream;
use staticdb_files::fake::{FakeDisk, Fault, Work};
use staticdb_files::testing::SLOT;
use staticdb_files::{Disk, RealDisk};
use staticdb_types::Key;
use staticdb_types::testing::{Random, in_group};

/// Memory tables are full after a few commits, and not all heads fit in memory.
const SMALL: Settings = Settings {
    memory_table: 100_000,
    cache: 1 << 20,
    heads: 10_000,
    growth: 16 * SLOT,
    manifest: 2000,
    merging: Limits {
        new_tables: 4,
        ratio: 4,
        smallest_level: 100,
        table: 30,
        new_together: 200,
        step: 100,
    },
    list: Settings::NORMAL.list,
    most_small: 10 * 4080,
    most_unflushed: 3 * 10 * 4080,
    reserve: Reserve {
        logs: 0,
        merging: 0,
        smallest_limit: 0,
    },
};

/// A store that is alone, with what a database adds to it.
struct Store {
    store: super::Store,
    shared: Arc<Shared>,
    largest_value: u64,
    buffers: Arc<BufferPool>,
}

/// How it is opened.
struct Options {
    limit: Option<u64>,
    largest_value: u64,
    stream_memory: usize,
    stream_buffer: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            limit: None,
            largest_value: 1 << 30,
            stream_memory: 256 << 20,
            stream_buffer: SMALL.most_small,
        }
    }
}

impl Store {
    async fn start<D: Disk>(
        disk: impl FnOnce() -> io::Result<D> + Send + 'static,
        settings: Settings,
        options: Options,
    ) -> Result<Self, Error> {
        let disk = Arc::new(disk()?);
        let (store, recovery) = store::Store::open(disk, settings, options.limit)?;
        let store = super::Store::start(store, recovery)?;
        let (memory, size) = (options.stream_memory, options.stream_buffer);
        Ok(Self {
            shared: Arc::clone(store.shared()),
            store,
            largest_value: options.largest_value,
            buffers: BufferPool::new(memory, size, settings.most_small),
        })
    }

    async fn commit(&self, changes: Changes) -> Result<(), Error> {
        self.save_if(changes, Checks::new()).await.map(drop)
    }

    /// Saves these changes if all of these checks hold, and gives the version that all of the changed
    /// objects have now. As long as the writer cannot tell, it looks again.
    async fn save_if(&self, mut changes: Changes, checks: Checks) -> Result<Version, Error> {
        if changes.largest() > self.largest_value {
            return Err(Error::TooLarge("the value is too large"));
        }
        let checks = Arc::new(checks);
        let result = async {
            self.store.prepare(&mut changes, &[], &self.buffers).await?;
            loop {
                let looked = self.store.look_up(&checks).await?;
                let place = self.store.place().await?;
                let result = self.store.send(changes, looked, place).await;
                match result.expect("the writer answers")? {
                    Tried::Saved(version) => return Ok(version),
                    Tried::LookAgain(back) => changes = back,
                }
            }
        };
        self.count_refused(result.await)
    }

    async fn upload(&self, input: impl AsyncRead, size: Option<u64>) -> Result<Upload, Error> {
        let (largest, buffers) = (self.largest_value, &self.buffers);
        let result = self.store.upload(input, size, largest, buffers).await;
        self.count_refused(result)
    }

    fn count_refused<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if matches!(result, Err(Error::StoreFull(_))) {
            self.store.was_refused();
        }
        result
    }

    async fn get(&self, key: &(impl AsRef<[u8]> + ?Sized)) -> Result<Option<Arc<[u8]>>, Error> {
        let found = self.store.get_with_version(key.as_ref()).await?;
        Ok(found.map(|(object, _)| object))
    }

    async fn get_stream(
        &self,
        key: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<Option<ValueStream>, Error> {
        self.store.get_stream(key.as_ref(), &self.buffers).await
    }

    async fn compact(&self) -> Result<(), Error> {
        self.store.compact().await.map_err(no_answer)?
    }

    fn set_limit(&self, limit: u64) -> Result<(), Error> {
        self.store.set_limit(limit)
    }

    fn status(&self) -> Status {
        self.store.status()
    }

    fn recovery(&self) -> Recovery {
        self.store.recovery()
    }

    /// Closes the store. No streams may be left, so all buffers have to be back.
    async fn close(self) {
        assert_eq!(self.close_with_streams().await.in_use(), 0);
    }

    async fn close_with_streams(self) -> Arc<BufferPool> {
        self.store.close();
        self.store.closed().await;
        self.buffers
    }
}

fn job(key: &str, value: Vec<u8>) -> (Job, oneshot::Receiver<Result<Tried, Error>>) {
    commit_job(set(key, value))
}

fn commit_job(changes: Changes) -> (Job, oneshot::Receiver<Result<Tried, Error>>) {
    let (reply, result) = oneshot::channel();
    let waiting = Waiting::new(changes, Looked::default(), reply);
    (Job::Commit(waiting, a_place()), result)
}

/// A place in no queue at all.
fn a_place() -> QueuePlace {
    let places = Arc::new(Semaphore::new(1));
    places.try_acquire_owned().unwrap()
}

/// One check. `None` means that there has to be no object.
fn check(key: &(impl AsRef<[u8]> + ?Sized), version: Option<Version>) -> Checks {
    let mut checks = Checks::new();
    checks.add(key, version).unwrap();
    checks
}

/// Only the changes of a job.
fn set(key: &(impl AsRef<[u8]> + ?Sized), value: Vec<u8>) -> Changes {
    let mut changes = Changes::new();
    changes.set(key, value).unwrap();
    changes
}

fn open(disk: &FakeDisk, settings: Settings) -> (store::Store, Recovery) {
    store::Store::open(Arc::new(disk.clone()), settings, None).unwrap()
}

fn start(disk: &FakeDisk, settings: Settings) -> impl Future<Output = Result<Store, Error>> {
    let disk = disk.clone();
    Store::start(move || Ok(disk), settings, Options::default())
}

/// Opens a store with small tables on the real disk.
fn open_folder(folder: impl Into<PathBuf>) -> impl Future<Output = Result<Store, Error>> {
    open_folder_with(folder, SMALL)
}

fn open_folder_with(
    folder: impl Into<PathBuf>,
    settings: Settings,
) -> impl Future<Output = Result<Store, Error>> {
    let folder = folder.into();
    Store::start(move || RealDisk::new(&folder), settings, Options::default())
}

/// Waits until this is true. It fails if that takes too long.
async fn wait_for(what: &str, is_true: impl Fn() -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if is_true() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("this never happened: {what}");
}

/// A folder that does not exist yet.
fn temporary_folder(name: &str) -> PathBuf {
    // Several copies of the tests can run at the same time.
    let name = format!("staticdb-test-{}-{name}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

/// Runs the writer with these jobs already waiting, and gives the number of flushes.
fn save(disk: &FakeDisk, jobs: impl IntoIterator<Item = Job>) -> u64 {
    let (mut store, _) = open(disk, Settings::NORMAL);
    let queue = Arc::new(Queue::new(QUEUE));
    let background = Background::start(store.shared(), &queue).unwrap();
    let before = disk.flushes();
    for job in jobs {
        assert!(queue.send(job).is_ok());
    }
    queue.close();
    run(&mut store, &background, &Counters::default(), &queue);
    drop(background);
    disk.flushes() - before
}

#[test]
fn waiting_commits_share_one_flush() {
    let disk = FakeDisk::new(1);
    let (jobs, results): (Vec<_>, Vec<_>) = (0..500)
        .map(|i| job(&format!("key{i}"), vec![1; 100]))
        .unzip();
    assert_eq!(save(&disk, jobs), 1);
    for mut result in results {
        result.try_recv().unwrap().unwrap();
    }
    let (store, recovery) = open(&disk.after_power_cut(1), Settings::NORMAL);
    assert_eq!(recovery.commits, 500);
    for i in 0..500 {
        let key = format!("key{i}");
        assert!(matches!(
            store.shared().get(key.as_bytes()),
            Ok(Answer::Known(Some(_)))
        ));
    }
}

#[test]
fn groups_stay_under_their_limit() {
    let disk = FakeDisk::new(1);
    // Two of these fit in 64 MiB, but not three.
    let value: Arc<[u8]> = vec![1; 200 << 10].into();
    let (jobs, results): (Vec<_>, Vec<_>) = (0..5)
        .map(|i| {
            let mut changes = Changes::new();
            for number in 0..150 {
                let key = format!("key{i}-{number}");
                changes.set(&key, value.clone()).unwrap();
            }
            commit_job(changes)
        })
        .unzip();
    // Three groups. They still fit in one memory table.
    assert_eq!(save(&disk, jobs), 3);
    for mut result in results {
        result.try_recv().unwrap().unwrap();
    }
}

#[test]
fn a_failed_flush_is_reported_to_everyone_who_waits() {
    let disk = FakeDisk::new(1);
    drop(open(&disk, Settings::NORMAL));
    // Opening flushes the STORE file, the WAL file and the names of both folders, and writes
    // and flushes the last change of the manifest. Then come the write and the flush of the
    // commit.
    disk.plan(Fault::Fail(8));
    let (jobs, results): (Vec<_>, Vec<_>) =
        (0..3).map(|i| job(&format!("key{i}"), vec![1])).unzip();
    save(&disk, jobs);
    for mut result in results {
        assert!(matches!(
            result.try_recv().unwrap(),
            Err(Error::ResultUnknown { .. })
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
    result.try_recv().unwrap().unwrap();
}

#[tokio::test]
async fn a_stopped_store_can_still_be_read() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, Settings::NORMAL).await.unwrap();
    let b = set("b", vec![2]);
    store.commit(set("a", vec![1])).await.unwrap();

    disk.plan(Fault::Fail(2));
    let unknown = store.commit(b.clone()).await;
    assert!(matches!(unknown, Err(Error::ResultUnknown { .. })));
    let refused = store.commit(b).await;
    assert!(matches!(refused, Err(Error::Unavailable)));
    assert_eq!(store.get("a").await.unwrap().unwrap()[..], [1]);
    assert_eq!(store.get("b").await.unwrap(), None);
    store.close().await;

    // The data did reach this disk, so opening it again shows it.
    let store = start(&disk.after_kill(), Settings::NORMAL).await.unwrap();
    assert_eq!(store.get("b").await.unwrap().unwrap()[..], [2]);
    store.close().await;
}

/// The values of all keys after some random commits from many tasks at once.
async fn commit_from_many_tasks(store: &Arc<Store>, round: u64) -> Vec<(Key, Vec<u8>)> {
    let tasks: Vec<_> = (0..200)
        .map(|task| {
            let store = Arc::clone(store);
            tokio::spawn(async move {
                let mut random = Random(round * 1000 + task);
                let mut last = Vec::new();
                for number in 0..10 {
                    let mut changes = Changes::new();
                    let count = 1 + random.below(5);
                    last = (0..count)
                        .map(|number| {
                            let size = random.below(3000);
                            let key = in_group(task.to_string(), number.to_string());
                            (key, random.bytes(size))
                        })
                        .collect();
                    for (key, value) in &last {
                        changes.set(key, &value[..]).unwrap();
                    }
                    if number % 2 == 0 {
                        store.commit(changes).await.unwrap();
                    } else {
                        let key = &last[0].0;
                        let found = store.store.get_with_version(key).await;
                        let version = found.unwrap().map(|(_, version)| version);
                        let saved = store.save_if(changes, check(key, version)).await;
                        assert_ne!(Some(saved.unwrap()), version);
                    }
                    // Nobody else changes these keys.
                    for (key, value) in &last {
                        let object = store.get(key).await.unwrap().unwrap();
                        assert_eq!(object[..], *value);
                    }
                }
                last
            })
        })
        .collect();
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await.unwrap());
    }
    all
}

#[tokio::test(flavor = "multi_thread")]
async fn many_tasks_share_a_store_with_many_tables() {
    let folder = temporary_folder("many-tables");
    for round in 0..3 {
        let settings = with_cache(SMALL, round);
        let store = Arc::new(open_folder_with(&folder, settings).await.unwrap());
        let expected = commit_from_many_tasks(&store, round).await;
        Arc::into_inner(store).unwrap().close().await;

        let store = open_folder_with(&folder, settings).await.unwrap();
        assert!(store.recovery().commits < 2000);
        for (key, value) in &expected {
            let object = store.get(key).await.unwrap().unwrap();
            assert_eq!(object[..], *value);
        }
        assert_eq!(store.get("{1}missing").await.unwrap(), None);
        store.close().await;
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// Nobody may wait forever for a background thread that is gone.
#[test]
fn a_panic_in_the_background_ends_waiting() {
    let compactions = Compactions::default();
    let end = EndCompactions(Arc::clone(&compactions));
    let (reply, mut result) = oneshot::channel();
    lock(&compactions).replies.push((CommitNo(1), reply));
    let worker = Worker::start("test", move || {
        let _ = &end;
        panic!("this is part of the test");
    });
    let worker = worker.unwrap();
    assert!(worker.signal.wait_until(|| false).is_err());
    drop(worker);
    assert!(lock(&compactions).ended);
    let error = result.try_recv().unwrap_err();
    assert_eq!(error, TryRecvError::Closed);
}

/// The store is closed while the disk holds up the saver, so the merger is the first one that ends its
/// work. After that, the disk fails. Whoever waits is told about neither, only that nobody works on it any
/// more.
#[tokio::test]
async fn a_compaction_gets_no_disk_error_from_a_closing_store() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL);
    let shared = Arc::clone(store.shared());
    // The merger has a sorted table to work on, and the saver a full memory table.
    store.commit(&[set("a", vec![1])]).unwrap();
    store.save_early().unwrap();
    shared.save_full_table().unwrap();
    store.commit(&[set("b", vec![1])]).unwrap();
    store.save_early().unwrap();

    let compactions = Compactions::default();
    let (reply, mut result) = oneshot::channel();
    lock(&compactions).replies.push((store.last_saved(), reply));
    let merger = start_merger(&shared, &Arc::new(Queue::new(QUEUE)), &compactions).unwrap();
    let saver = start_saver(&shared, merger.signal.clone(), &compactions).unwrap();
    let error = |worker: &Worker| {
        let now = lock(&worker.signal.0.0);
        now.error.as_ref().map(|error| error.kind())
    };

    let held = disk.hold_only(&[Work::Flush]);
    saver.signal.wake();
    wait_for("it flushes", || disk.waiting() > 0).await;
    shared.close();
    merger.signal.wait_a_round();
    assert_eq!(error(&merger), Some(io::ErrorKind::Interrupted));
    assert_eq!(result.try_recv().unwrap_err(), TryRecvError::Empty);

    disk.plan(Fault::Fail(1));
    drop(held);
    wait_for("it fails", || error(&saver).is_some()).await;
    assert_eq!(result.try_recv().unwrap_err(), TryRecvError::Empty);
    drop(saver);
    assert_eq!(result.try_recv().unwrap_err(), TryRecvError::Closed);
}

/// The flush of a commit fails while somebody waits for a compaction. The store stops, and the merger fails
/// only because of that. Whoever waits gets `Unavailable`, like the next call of `compact` does, and not a
/// disk error that hides why.
#[tokio::test]
async fn a_compaction_is_told_that_the_store_stopped() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL);
    let shared = Arc::clone(store.shared());
    // The merger has a sorted table to work on, and the saver nothing to do.
    store.commit(&[set("a", vec![1])]).unwrap();
    store.save_early().unwrap();
    shared.save_full_table().unwrap();
    store.commit(&[set("b", vec![1])]).unwrap();
    store.save_early().unwrap();
    shared.save_full_table().unwrap();

    let compactions = Compactions::default();
    let (reply, result) = oneshot::channel();
    lock(&compactions).replies.push((store.last_saved(), reply));
    let merger = start_merger(&shared, &Arc::new(Queue::new(QUEUE)), &compactions).unwrap();

    // The merger is held up while it writes, and somebody is waiting. Then a flush fails, as the flush of
    // a commit can, and the store stops.
    let held = disk.hold_only(&[Work::Write]);
    merger.signal.wake();
    wait_for("it writes", || disk.waiting() > 0).await;
    disk.plan(Fault::Fail(1));
    assert!(matches!(shared.flush(), Err(Error::NotSaved { .. })));
    assert!(shared.is_stopped());
    drop(held);
    merger.signal.wait_a_round();
    let first = wait_for_answer(result).await;
    assert!(matches!(&first, Ok(Err(Error::Unavailable))), "{first:?}");
    // The next call says the same.
    let (reply, next) = oneshot::channel();
    lock(&compactions).replies.push((store.last_saved(), reply));
    merger.signal.wake();
    assert!(matches!(
        wait_for_answer(next).await,
        Ok(Err(Error::Unavailable))
    ));
    drop(merger);
}

/// The flush of the compaction itself fails. Then whoever waits gets that error, because it is the only place
/// where the reason is told. The next call says that the store has stopped.
#[tokio::test]
async fn a_compaction_keeps_the_error_of_its_own_flush() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL);
    let shared = Arc::clone(store.shared());
    // The merger has a sorted table to work on.
    store.commit(&[set("a", vec![1])]).unwrap();
    store.save_early().unwrap();
    shared.save_full_table().unwrap();
    store.commit(&[set("b", vec![1])]).unwrap();
    store.save_early().unwrap();
    shared.save_full_table().unwrap();

    let compactions = Compactions::default();
    let (reply, result) = oneshot::channel();
    lock(&compactions).replies.push((store.last_saved(), reply));
    let merger = start_merger(&shared, &Arc::new(Queue::new(QUEUE)), &compactions).unwrap();

    // The merger is held up at its flush, so that the flush of its own tables is the one that fails.
    let held = disk.hold_only(&[Work::Flush]);
    merger.signal.wake();
    wait_for("it flushes", || disk.waiting() > 0).await;
    disk.plan(Fault::Fail(1));
    drop(held);
    wait_for("the store has stopped", || shared.is_stopped()).await;
    let first = wait_for_answer(result).await;
    assert!(matches!(&first, Ok(Err(Error::Io { .. }))), "{first:?}");
    // The next call says that the store has stopped.
    let (reply, next) = oneshot::channel();
    lock(&compactions).replies.push((store.last_saved(), reply));
    merger.signal.wake();
    assert!(matches!(
        wait_for_answer(next).await,
        Ok(Err(Error::Unavailable))
    ));
    drop(merger);
}

/// Waits until the one who waits for a compaction gets an answer.
async fn wait_for_answer(
    mut result: oneshot::Receiver<Result<(), Error>>,
) -> Result<Result<(), Error>, TryRecvError> {
    let answer = RefCell::new(result.try_recv());
    let result = RefCell::new(result);
    wait_for("it answers", || {
        // The answer may have come before this looked, and then there is nothing left to get.
        if matches!(&*answer.borrow(), Err(TryRecvError::Empty)) {
            *answer.borrow_mut() = result.borrow_mut().try_recv();
        }
        !matches!(&*answer.borrow(), Err(TryRecvError::Empty))
    })
    .await;
    answer.into_inner()
}

/// Trying again makes no sense until something has changed. The background threads must not keep each other
/// busy until then.
#[tokio::test]
async fn nothing_goes_on_by_itself_on_a_full_disk() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    disk.fail_growth(true);
    let mut number = 0;
    let commit = |number: u32| store.commit(set(&format!("key{number}"), vec![1; 30_000]));
    while commit(number).await.is_ok() {
        number += 1;
        assert!(number < 100);
    }
    let mut tries = 0;
    loop {
        let before = disk.steps();
        tokio::time::sleep(Duration::from_millis(100)).await;
        if disk.steps() == before {
            break;
        }
        tries += 1;
        assert!(tries < 20, "it never stops");
    }
    // The next commit tries again.
    disk.fail_growth(false);
    commit(number).await.unwrap();
    store.close().await;
}

/// A disk that is full or broken for a while must not lose anything or need a restart.
#[tokio::test]
async fn commits_work_again_after_the_disk_does() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let commit = |number: u32| store.commit(set(&format!("key{number}"), vec![1; 30_000]));
    let mut number = 0;
    let mut refused = 0;
    while refused < 3 {
        // Only making the page file longer fails, as on a full disk.
        disk.fail_growth(number > 5);
        match commit(number).await {
            Ok(_) => number += 1,
            Err(Error::NotSaved { .. }) => refused += 1,
            Err(error) => panic!("{error}"),
        }
        assert!(number < 100);
    }
    // One full table waits, and the next one is full as well. Each holds four commits.
    assert!(number >= 8, "{number}");
    disk.fail_growth(false);
    // This one can still get the error of an attempt from before.
    let _ = commit(number).await;
    for _ in 0..20 {
        commit(number).await.unwrap();
        number += 1;
    }
    for number in 0..number {
        assert!(store.get(&format!("key{number}")).await.unwrap().is_some());
    }
    store.close().await;
    let store = start(&disk.after_power_cut(1), SMALL).await.unwrap();
    for number in 0..number {
        assert!(store.get(&format!("key{number}")).await.unwrap().is_some());
    }
    store.close().await;
}

/// Saving a table fails for good. Commits must be refused, and nobody may wait forever.
#[tokio::test]
async fn a_broken_disk_refuses_commits() {
    for step in 1..60 {
        let disk = FakeDisk::new(step);
        let store = start(&disk, SMALL).await.unwrap();
        disk.plan(Fault::Broken(step));
        let mut saved = 0;
        let mut errors = 0;
        while errors < 3 {
            match store
                .commit(set(&format!("key{saved}"), vec![1; 30_000]))
                .await
            {
                Ok(_) => saved += 1,
                Err(_) => errors += 1,
            }
        }
        for number in 0..saved {
            assert!(store.get(&format!("key{number}")).await.unwrap().is_some());
        }
        store.close().await;
        let store = start(&disk.after_power_cut(step), SMALL).await.unwrap();
        for number in 0..saved {
            assert!(store.get(&format!("key{number}")).await.unwrap().is_some());
        }
        store.close().await;
    }
}

/// Two keys of one group. Every commit of [`endless_writer`] sets both.
fn pair() -> [Key; 2] {
    ["a", "b"].map(|half| in_group("pair", half))
}

/// Not a test of its own. `kill_while_writing` starts it as another program, which
/// commits without end and prints the number of each confirmed commit.
#[tokio::test]
#[ignore = "started by kill_while_writing"]
async fn endless_writer() {
    let Some(folder) = std::env::var_os("STATICDB_TEST_FOLDER") else {
        return;
    };
    let store = open_folder(folder).await.unwrap();
    let mut out = std::io::stdout().lock();
    writeln!(out, "\nready").unwrap();
    let pair = pair();
    let read_version = async || {
        let found = store.store.get_with_version(&pair[0]).await.unwrap();
        found.map(|(_, version)| version)
    };
    let mut version = read_version().await;
    for round in 0..=u64::MAX {
        let mut changes = Changes::new();
        for key in &pair {
            changes.set(key, round.to_le_bytes()).unwrap();
        }
        // A memory table is full after a few commits.
        let filler = vec![7; usize::try_from(round % 50).unwrap() * 1000];
        changes.set("filler", filler).unwrap();
        // This one has slots of its own. Many commits replace it.
        if round % 4 == 0 {
            let large = vec![round.to_le_bytes()[0]; 100_000];
            changes.set("large", large).unwrap();
        }
        // Every second one is based on the one before.
        if round % 2 == 0 {
            store.commit(changes).await.unwrap();
            version = read_version().await;
        } else {
            let saved = store.save_if(changes, check(&pair[0], version)).await;
            version = Some(saved.unwrap());
        }
        writeln!(out, "saved {round}").unwrap();
    }
}

/// Kills a real program in the middle of its commits, again and again.
#[tokio::test]
async fn kill_while_writing() {
    let folder = temporary_folder("kill");
    for attempt in 0..15 {
        let mut program = Command::new(std::env::current_exe().unwrap())
            .args([
                "worker::tests::endless_writer",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("STATICDB_TEST_FOLDER", &folder)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(program.stdout.take().unwrap()).lines();
        let mut confirmed = None;
        let wanted = 5 + attempt * 7;
        for line in lines.by_ref().map(Result::unwrap) {
            confirmed = line
                .strip_prefix("saved ")
                .map(|round| round.parse::<u64>().unwrap());
            if confirmed >= Some(wanted) {
                break;
            }
        }
        program.kill().unwrap();
        program.wait().unwrap();
        // It may have confirmed more before it was gone.
        for line in lines.map(Result::unwrap) {
            if let Some(round) = line.strip_prefix("saved ").and_then(|n| n.parse().ok()) {
                confirmed = Some(round);
            }
        }
        let confirmed = confirmed.expect("the program confirmed something");

        let store = open_folder(&folder).await.unwrap();
        let mut rounds = Vec::new();
        for key in &pair() {
            let object = store.get(key).await.unwrap().unwrap();
            rounds.push(u64::from_le_bytes(object[..].try_into().unwrap()));
        }
        // Both keys are from the same commit. It is the last confirmed one or the next.
        assert_eq!(rounds[0], rounds[1]);
        assert!(
            (confirmed..=confirmed + 1).contains(&rounds[0]),
            "{rounds:?}"
        );
        let large = store.get("large").await.unwrap().unwrap();
        let round = rounds[0] / 4 * 4;
        assert!(large[..] == vec![round.to_le_bytes()[0]; 100_000]);
        // A table may just be saved in the background.
        wait_for("free slots", || store.shared.unknown_slots() == 0).await;
        store.close().await;
    }
    assert!(!folder.join("wal").join("000001.wal").exists());
    std::fs::remove_dir_all(folder).unwrap();
}
