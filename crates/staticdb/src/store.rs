//! The logic of a store: opening, recovery, commits and reads.
//!
//! New changes are in a memory table. When it is full, a new one is started, and the full
//! one is saved as a sorted table. A read looks through all of them, newest first.
//!
//! This is plain code without threads or queues, so tests can run it step by step.
//! See `worker` for the part that programs use.

#[cfg(test)]
mod tests;

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use crate::disk::{Disk, Lock, WriteError, create_complete, delete_unfinished, random};
use crate::error::Error;
use crate::format::StoreFile;
use crate::log::SaveError;
use crate::manifest::{Change, MANIFEST, Manifest};
use crate::memtable::Memtable;
use crate::object::{Changes, CommitNo, Object};
use crate::pages::{Pages, Reader};
use crate::shard::{HashedKey, KeyHash, KeyHasher, ONLY_SHARD};
use crate::table::{Builder, Heads, Table};
use crate::wal::{self, Recovery, Replay, Wal, WalStart};

const STORE: &str = "STORE";
const LOCK: &str = "LOCK";
/// The number of the only store, until a database can have several.
const STORE_NO: u32 = 1;
/// How many full memory tables can wait until they are saved. Then commits wait too.
const MOST_WAITING: usize = 1;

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
}

impl Settings {
    pub const NORMAL: Self = Self {
        memory_table: 128 << 20,
        heads: 512 << 20,
        growth: 1 << 10, // 64 MiB
        manifest: 1 << 20,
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
    /// A flush of the page file or manifest failed, so nothing more may be written.
    stopped: AtomicBool,
}

/// Where the data is.
#[derive(Clone)]
struct Layers {
    /// New changes go in here.
    memory: Arc<Memtable>,
    /// Full memory tables that are not saved as sorted tables yet, oldest first.
    full: Vec<Arc<FullTable>>,
    /// Oldest first.
    tables: Vec<Arc<Table>>,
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
        if layers.tables.iter().all(|table| table.rules_out(&key)) {
            return Answer::Known(None);
        }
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
        for table in search.layers.tables.iter().rev() {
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

    /// Every key and its object, read from everywhere.
    #[cfg(test)]
    pub fn objects(&self) -> std::collections::BTreeMap<String, Object> {
        let (layers, _) = self.now();
        let mut reader = self.reader().unwrap();
        let mut objects = std::collections::BTreeMap::new();
        for table in &layers.tables {
            for (key, found) in table.scan(&self.heads, &mut reader).unwrap() {
                objects.insert(key, found.object);
            }
        }
        let full = layers.full.iter().map(|full| &full.memory);
        for memory in full.chain([&layers.memory]) {
            let result: Result<(), ()> = memory.each_newest(|key, _, object| {
                objects.insert(key.to_owned(), object.cloned());
                Ok(())
            });
            result.unwrap();
        }
        objects
            .into_iter()
            .filter_map(|(key, object)| Some((key, object?)))
            .collect()
    }

    /// Whether a full memory table waits for [`Shared::save_full_table`].
    pub fn has_full_table(&self) -> bool {
        !self.now().0.full.is_empty()
    }

    /// Whether nothing more is written until the store is opened again.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Saves the oldest full memory table as a sorted table, and deletes the part of the
    /// WAL that held it. If it fails, everything can still be read, and nothing is lost.
    pub fn save_full_table(&self) -> io::Result<()> {
        // One at a time.
        let mut manifest = self.manifest.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(full) = self.now().0.full.first().cloned() else {
            return Ok(());
        };
        if self.is_stopped() {
            return Err(io::Error::other("an earlier flush failed"));
        }
        let first_commit = CommitNo(manifest.contents().last_commit.0 + 1);
        let table = self.build(&full.memory, first_commit).map_err(|error| {
            if matches!(error, WriteError::Flush(_)) {
                self.stopped.store(true, Ordering::Release);
            }
            io::Error::from(error)
        })?;
        let changes = vec![
            Change::AddTable(table.info()),
            Change::WalStart(full.next_wal),
            Change::Shard(ONLY_SHARD, full.last_commit),
        ];
        let result = manifest.change(changes);
        if manifest.is_stopped() {
            self.stopped.store(true, Ordering::Release);
        }
        match result {
            Ok(()) => {}
            Err(SaveError::NotSaved(error)) => return Err(error),
            Err(SaveError::Unknown(error)) => {
                // The manifest may list this table, so its slots can never be free again.
                std::mem::forget(table);
                return Err(error);
            }
            Err(SaveError::Stopped) => return Err(io::Error::other("an earlier flush failed")),
        }
        self.change_layers(|layers| {
            layers.full.remove(0);
            layers.tables.push(Arc::new(table));
        });
        // What cannot be deleted now is deleted later, or when the store is opened again.
        let _ = wal::delete_before(&*self.disk, full.next_wal);
        Ok(())
    }

    fn build(&self, memory: &Memtable, first_commit: CommitNo) -> Result<Table, WriteError> {
        let mut builder = Builder::new(&self.pages, first_commit).map_err(WriteError::Write)?;
        memory
            .each_newest(|key, commit_no, object| {
                builder.add(&self.hasher.with_hashes(key), commit_no, object)
            })
            .map_err(WriteError::Write)?;
        builder.finish()
    }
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
        let mut tables = Vec::with_capacity(contents.tables.len());
        for table in &contents.tables {
            let slots = pages.slots().claim(&table.ranges).ok_or_else(|| {
                let problem = "a table has slots that are not free or do not exist";
                Error::damaged(MANIFEST, 0, problem)
            })?;
            tables.push(Arc::new(Table::new(table.owner, table.blocks, slots)));
        }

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
            stopped: AtomicBool::new(false),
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
        database_id: random()?,
        hash_secret: random()?,
    };
    create_complete(disk, STORE, &store_file.encode(STORE_NO)).map_err(io::Error::from)?;
    Ok(store_file)
}
