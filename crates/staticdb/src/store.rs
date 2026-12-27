//! The logic of a store: opening, recovery, commits and reads.
//!
//! New changes are in a memory table. When it is full, a new one is started, and the full
//! one is saved as a sorted table. Sorted tables are merged into levels in the background.
//! A read looks through all of them, newest first.
//!
//! This is plain code without threads or queues, so tests can run it step by step.
//! See `worker` for the part that programs use.

#[cfg(test)]
mod tests;

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use crate::compaction::{self, Failure, Limits};
use crate::disk::{Disk, Lock, WriteError, create_complete, delete_unfinished, random};
use crate::error::Error;
use crate::format::StoreFile;
use crate::levels::{Part, Tables};
use crate::log::SaveError;
use crate::manifest::{Change, MANIFEST, Manifest};
use crate::memtable::Memtable;
use crate::object::{Changes, CommitNo, Object};
use crate::pages::{Pages, Reader};
use crate::shard::{Bound, HashedKey, KeyHash, KeyHasher, ONLY_SHARD};
use crate::table::{Builder, Heads, Table, Unflushed};
use crate::wal::{self, Recovery, Replay, Wal, WalStart};

const STORE: &str = "STORE";
const LOCK: &str = "LOCK";
/// The number of the only store, until a database can have several.
const STORE_NO: u32 = 1;
/// How many full memory tables can wait until they are saved. Then commits wait too.
const MOST_WAITING: usize = 1;
/// With more new tables than this, commits are slowed down, so that merging can keep up.
const MANY_NEW_TABLES: usize = 8;
/// With this many new tables, full memory tables wait until some are merged.
const MOST_NEW_TABLES: usize = 20;

/// Sizes that tests make small.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    /// A memory table is full when it takes this many bytes.
    pub memory_table: usize,
    /// The most memory for the indexes and filters of sorted tables.
    pub heads: usize,
    /// The fewest slots that the page file grows by at once.
    pub growth: u32,
    /// A manifest smaller than this is not written again.
    pub manifest: u64,
    /// When and how much to merge.
    pub merging: Limits,
}

impl Settings {
    pub const NORMAL: Self = Self {
        memory_table: 128 << 20,
        heads: 512 << 20,
        growth: 1 << 10, // 64 MiB
        manifest: 1 << 20,
        merging: Limits::NORMAL,
    };
}

/// The part of a store that all of its threads use.
pub(crate) struct Shared {
    disk: Arc<dyn Disk>,
    hasher: KeyHasher,
    /// It is replaced as a whole, so a read that has started keeps what it needs.
    layers: RwLock<Arc<Layers>>,
    /// The last commit that readers may see. It is raised only after all of its
    /// changes are in memory, so nobody sees half a commit.
    visible: AtomicU64,
    pages: Pages,
    heads: Heads,
    manifest: Mutex<Manifest>,
    /// Held while a memory table is saved. The manifest is free until the end of it.
    saving: Mutex<()>,
    /// The same for merging tables.
    merging: Mutex<()>,
    limits: Limits,
    /// A flush of the page file or manifest failed, so nothing more may be written.
    stopped: AtomicBool,
    /// The store is being closed, so nothing long may start.
    closing: AtomicBool,
}

/// Where the data is.
#[derive(Clone)]
struct Layers {
    /// New changes go in here.
    memory: Arc<Memtable>,
    /// Full memory tables that are not saved as sorted tables yet, oldest first.
    full: Vec<Arc<FullTable>>,
    tables: Tables,
}

struct FullTable {
    memory: Arc<Memtable>,
    last_commit: CommitNo,
    /// Where the WAL goes on after the commits in this table.
    next_wal: WalStart,
}

/// What a store can say about a key without using the disk.
pub(crate) enum Answer {
    Known(Option<Object>),
    OnDisk(Search),
}

/// A read that needs the disk. It holds on to the tables that it has to look at.
pub(crate) struct Search {
    key: Box<str>,
    hash: KeyHash,
    whole: u64,
    limit: CommitNo,
    layers: Arc<Layers>,
}

impl Shared {
    /// The layers and the last commit in them that readers may see.
    fn now(&self) -> (Arc<Layers>, CommitNo) {
        // New layers are only started while this is not locked. So all commits up to the
        // last visible one are in the layers that are taken here.
        let layers = self.layers.read().unwrap_or_else(PoisonError::into_inner);
        (Arc::clone(&layers), self.last_commit())
    }

    fn change_layers(&self, change: impl FnOnce(&mut Layers)) {
        let mut layers = self.layers.write().unwrap_or_else(PoisonError::into_inner);
        change(Arc::make_mut(&mut layers));
    }

    pub fn last_commit(&self) -> CommitNo {
        CommitNo(self.visible.load(Ordering::Acquire))
    }

    pub fn get(&self, key: &str) -> Answer {
        let (layers, limit) = self.now();
        self.look(key, layers, limit)
    }

    /// Looks for a key as it was at the time of this commit. All commits up to it have to
    /// be in these layers.
    fn look(&self, key: &str, layers: Arc<Layers>, limit: CommitNo) -> Answer {
        let key = self.hasher.with_hashes(key);
        let full = layers.full.iter().rev().map(|full| &full.memory);
        for memory in std::iter::once(&layers.memory).chain(full) {
            if let Some(object) = memory.get(key.hash, key.key, limit) {
                return Answer::Known(object);
            }
        }
        let mut tables = layers.tables.with_key(&key);
        if tables.all(|table| table.rules_out(&key)) {
            return Answer::Known(None);
        }
        drop(tables);
        Answer::OnDisk(Search {
            key: key.key.into(),
            hash: key.hash,
            whole: key.whole,
            limit,
            layers,
        })
    }

    /// Finishes a read that needs the disk.
    pub fn search(&self, search: &Search, reader: &mut Reader) -> Result<Option<Object>, Error> {
        let key = HashedKey {
            key: &search.key,
            hash: search.hash,
            whole: search.whole,
        };
        for table in search.layers.tables.with_key(&key) {
            if let Some(found) = table.get(&key, &self.heads, reader)? {
                if found.commit_no > search.limit {
                    let problem = "a table has a commit that does not exist yet";
                    return Err(Error::damaged(MANIFEST, 0, problem));
                }
                return Ok(found.object);
            }
        }
        Ok(None)
    }

    pub fn reader(&self) -> io::Result<Reader> {
        Reader::open(&*self.disk)
    }

    /// Whether a full memory table waits for [`Shared::save_full_table`].
    pub fn has_full_table(&self) -> bool {
        !self.now().0.full.is_empty()
    }

    /// Whether nothing more is written until the store is opened again.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Refuses everything from now on that would change the disk.
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.pages.slots().close();
    }

    /// Makes long work end early, because the store is being closed.
    pub fn close(&self) {
        self.closing.store(true, Ordering::Release);
    }

    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    fn check_running(&self) -> io::Result<()> {
        match self.is_stopped() {
            true => Err(io::Error::other("an earlier flush failed")),
            false => Ok(()),
        }
    }

    fn write_failed(&self, error: WriteError) -> io::Error {
        if matches!(error, WriteError::Flush(_)) {
            self.stop();
        }
        error.into()
    }

    /// Saves the oldest full memory table as a sorted table, and deletes the part of the
    /// WAL that held it. If it fails, everything can still be read, and nothing is lost.
    pub fn save_full_table(&self) -> io::Result<()> {
        let _one_at_a_time = lock(&self.saving);
        let Some(full) = self.now().0.full.first().cloned() else {
            return Ok(());
        };
        self.check_running()?;
        let first_commit = CommitNo(lock(&self.manifest).contents().last_commit.0 + 1);
        let table = self
            .build(&full.memory, first_commit)
            .map_err(|error| self.write_failed(error))?;
        let changes = vec![
            Change::AddTable(table.info(0, Bound::START)),
            Change::WalStart(full.next_wal),
            Change::Shard(ONLY_SHARD, full.last_commit),
        ];
        self.record(changes, |layers| {
            layers.full.remove(0);
            layers.tables.new.push(Part {
                table: Arc::new(table),
                start: Bound::START,
            });
        })?;
        // What cannot be deleted now is deleted later, or when the store is opened again.
        let _ = wal::delete_before(&*self.disk, full.next_wal);
        Ok(())
    }

    fn build(&self, memory: &Memtable, first_commit: CommitNo) -> Result<Table, WriteError> {
        let write = || {
            let mut builder = Builder::new(&self.pages, first_commit, true);
            memory.each_newest(|key, commit_no, object| {
                let object = object.map(|object| (&object.data_type, &object.bytes[..]));
                builder.add(&self.hasher.with_hashes(key), commit_no, object)
            })?;
            builder.finish()
        };
        let table = write().map_err(WriteError::Write)?;
        let mut tables = Unflushed::flush(vec![table], &self.pages)?;
        Ok(tables.remove(0))
    }

    /// Saves these changes to the manifest, and then makes them in memory as well.
    fn record(
        &self,
        changes: Vec<Change>,
        change_layers: impl FnOnce(&mut Layers),
    ) -> io::Result<()> {
        // It is held until the end, so both change in the same order.
        let mut manifest = lock(&self.manifest);
        let result = manifest.change(changes);
        if manifest.is_stopped() {
            // The manifest may list the new tables. Their slots must not be used again,
            // although nothing here refers to them any more.
            self.stop();
        }
        match result {
            Ok(()) => self.change_layers(change_layers),
            Err(SaveError::NotSaved(error) | SaveError::Unknown(error)) => return Err(error),
            Err(SaveError::Stopped) => self.check_running()?,
        }
        Ok(())
    }

    /// Does the next step of merging sorted tables, and gives `false` if there is nothing
    /// to do. If it fails, everything can still be read, and nothing is lost.
    ///
    /// With `everything`, it goes on until no old data takes up space any more. It uses up
    /// to one thread for each reader.
    pub fn merge_tables(&self, readers: &mut [Reader], everything: bool) -> io::Result<bool> {
        let _one_at_a_time = lock(&self.merging);
        let layers = self.now().0;
        let Some(step) = compaction::pick(&layers.tables, &self.limits, everything) else {
            return Ok(false);
        };
        self.check_running()?;
        let result = step.run(
            &self.pages,
            &self.hasher,
            readers,
            self.limits.table,
            &self.closing,
        );
        let finished = match result {
            Ok(finished) => finished,
            // The damaged table is left alone from now on. Others may still be merged.
            Err(Failure::Read(Error::Damaged { .. })) => return Ok(true),
            Err(Failure::Read(Error::Io(error))) => {
                return Err(io::Error::new(error.kind(), error));
            }
            Err(Failure::Read(error)) => return Err(io::Error::other(error)),
            Err(Failure::Write(error)) => return Err(self.write_failed(error)),
            Err(Failure::Interrupted) => return Err(io::ErrorKind::Interrupted.into()),
        };
        self.record(step.changes(&finished), |layers| {
            step.apply(&mut layers.tables, finished);
        })?;
        Ok(true)
    }

    /// Whether another memory table can be saved. If not, merging makes room for it.
    pub fn has_room_for_table(&self) -> bool {
        let tables = &self.now().0.tables;
        // If damage keeps the tables from being merged, more of them are the lesser evil.
        tables.new.len() < MOST_NEW_TABLES
            || compaction::pick(tables, &self.limits, false).is_none()
    }

    /// How far merging is behind: 0 if it keeps up, and more the slower commits should be.
    pub fn backlog(&self) -> usize {
        let new = self.now().0.tables.new.len();
        new.saturating_sub(MANY_NEW_TABLES)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic leaves at most a table that was never listed.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An open store. Exactly one thread owns it and makes the commits.
pub(crate) struct Store {
    shared: Arc<Shared>,
    /// The memory table for new changes. The layers have it too.
    memory: Arc<Memtable>,
    /// How large it may get.
    memory_limit: usize,
    wal: Wal,
    last_commit: CommitNo,
    // Unlocks when everything else is gone.
    _lock: Lock,
}

impl Store {
    /// Opens the store on this disk, and makes a new one if there is none.
    pub fn open(disk: Arc<dyn Disk>, settings: Settings) -> Result<(Self, Recovery), Error> {
        let lock = disk.lock(LOCK)?.ok_or(Error::Locked)?;
        let store_file = match read_store_file(&*disk)? {
            Some(store_file) => store_file,
            None => create(&*disk)?,
        };

        // From here on, everything that the manifest says is certain to stay.
        let manifest = Manifest::open(Arc::clone(&disk), STORE_NO, settings.manifest)?;
        let contents = manifest.contents();
        let pages = Pages::open(&*disk, STORE_NO, settings.growth)?;
        let mut tables = Tables::default();
        for info in &contents.tables {
            let slots = pages.slots().claim(&info.ranges).ok_or_else(|| {
                let problem = "a table has slots that are not free or do not exist";
                Error::damaged(MANIFEST, 0, problem)
            })?;
            tables.add(info, Table::new(info, slots));
        }
        tables.sort();

        // Files that a crash left behind. They do no harm if they cannot be deleted.
        let _ = delete_unfinished(&*disk, "")
            .and_then(|()| delete_unfinished(&*disk, wal::FOLDER))
            .and_then(|()| wal::delete_before(&*disk, contents.wal_start));

        let hasher = KeyHasher::new(store_file.hash_secret);
        let mut last_commit = contents.last_commit;
        let mut memory = Memtable::default();
        let mut full = Vec::new();
        let start = contents.wal_start;
        let (wal, recovery) = Wal::open(Arc::clone(&disk), STORE_NO, start, |replay| {
            match replay {
                // Each file is one memory table.
                Replay::File(next_wal) => {
                    if !memory.is_empty() {
                        full.push(Arc::new(FullTable {
                            memory: Arc::new(std::mem::take(&mut memory)),
                            last_commit,
                            next_wal,
                        }));
                    }
                }
                Replay::Commit(commit) => {
                    if commit.shard != ONLY_SHARD {
                        return Err("a commit is for an unknown shard");
                    }
                    if commit.number.0 != last_commit.0 + 1 {
                        return Err("a commit is missing");
                    }
                    last_commit = commit.number;
                    let changes = commit
                        .changes
                        .into_iter()
                        .map(|(key, object)| (hasher.hash(&key), key.into(), object));
                    memory.add(last_commit, changes);
                }
            }
            Ok(())
        })?;

        let memory = Arc::new(memory);
        let layers = Layers {
            memory: Arc::clone(&memory),
            full,
            tables,
        };
        let shared = Shared {
            disk,
            hasher,
            layers: RwLock::new(Arc::new(layers)),
            visible: AtomicU64::new(last_commit.0),
            pages,
            heads: Heads::new(settings.heads),
            manifest: Mutex::new(manifest),
            saving: Mutex::default(),
            merging: Mutex::default(),
            limits: settings.merging,
            stopped: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        };
        let store = Self {
            shared: Arc::new(shared),
            memory,
            memory_limit: settings.memory_table,
            wal,
            last_commit,
            _lock: lock,
        };
        Ok((store, recovery))
    }

    pub const fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Whether a full memory table has to be saved before the next commit.
    pub fn must_wait(&self) -> bool {
        self.memory_is_full() && self.shared.now().0.full.len() >= MOST_WAITING
    }

    fn memory_is_full(&self) -> bool {
        self.memory.memory() >= self.memory_limit
    }

    /// Saves these commits together and gives the number of the first one. The others
    /// follow in order. If it fails, readers see none of them.
    ///
    /// Together they must fit in one group. See `format::MAX_ENTRIES`.
    pub fn commit(&mut self, group: &[Changes]) -> Result<CommitNo, Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        if self.memory_is_full() {
            assert!(!self.must_wait(), "a full table has to be saved first");
            self.start_memory_table()?;
        }
        let first = self.last_commit.0 + 1;
        let commits = || (first..).map(CommitNo).zip(group);
        self.wal
            .save(commits().map(|(number, changes)| (ONLY_SHARD, number, changes)))?;

        for (commit_no, changes) in commits() {
            let changes = changes
                .iter()
                .map(|(key, object)| (self.shared.hasher.hash(key), key.into(), object.cloned()));
            self.memory.add(commit_no, changes);
        }
        self.last_commit.0 += group.len() as u64;
        let last = self.last_commit.0;
        self.shared.visible.store(last, Ordering::Release);
        Ok(CommitNo(first))
    }

    /// Starts a new memory table and a new WAL file. They always go together, so a WAL
    /// file can be deleted once its memory table is saved.
    fn start_memory_table(&mut self) -> Result<(), SaveError> {
        let next_wal = self.wal.start_file()?;
        let memory = Arc::new(Memtable::default());
        let full = FullTable {
            memory: std::mem::replace(&mut self.memory, Arc::clone(&memory)),
            last_commit: self.last_commit,
            next_wal,
        };
        self.shared.change_layers(|layers| {
            layers.memory = memory;
            layers.full.push(Arc::new(full));
        });
        Ok(())
    }

    /// Whether every commit is refused until the store is opened again.
    #[cfg(test)]
    pub fn is_stopped(&self) -> bool {
        self.wal.is_stopped() || self.shared.is_stopped()
    }
}

impl From<SaveError> for Error {
    fn from(error: SaveError) -> Self {
        match error {
            SaveError::NotSaved(error) => Self::NotSaved(Arc::new(error)),
            SaveError::Unknown(error) => Self::ResultUnknown(Arc::new(error)),
            SaveError::Stopped => Self::Unavailable,
        }
    }
}

fn read_store_file(disk: &dyn Disk) -> Result<Option<StoreFile>, Error> {
    // A program that was killed can leave a name that is visible but not yet safe.
    disk.flush_names("")?;
    let file = match disk.open(STORE) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    StoreFile::read(&file.read_all()?, STORE_NO)
        .map(Some)
        .map_err(|problem| Error::damaged(STORE, 0, problem))
}

/// Makes a new store. The `STORE` file comes last, so a store that has one is
/// complete, and making one that was interrupted starts over.
fn create(disk: &dyn Disk) -> Result<StoreFile, Error> {
    Wal::check_unused(disk)?;
    Pages::create(disk, STORE_NO)?;
    Manifest::create(disk, STORE_NO)?;
    Wal::create(disk, STORE_NO)?;

    let store_file = StoreFile {
        database_id: random(disk)?,
        hash_secret: random(disk)?,
    };
    create_complete(disk, STORE, &store_file.encode(STORE_NO)).map_err(io::Error::from)?;
    Ok(store_file)
}
