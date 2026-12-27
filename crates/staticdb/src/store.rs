//! The logic of a store: opening, recovery, commits and reads.
//!
//! This is plain code without threads or queues, so tests can run it step by step.
//! See `worker` for the part that programs use.

#[cfg(test)]
mod tests;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::disk::{Disk, Lock};
use crate::error::Error;
use crate::format::StoreFile;
use crate::memtable::Memtable;
use crate::object::{Changes, CommitNo, Object};
use crate::shard::{KeyHasher, ONLY_SHARD};
use crate::wal::{Recovery, SaveError, Wal};

const STORE: &str = "STORE";
const LOCK: &str = "LOCK";
/// The number of the only store, until a database can have several.
const STORE_NO: u32 = 1;

/// The part of a store that readers use. They never wait for the disk.
pub(crate) struct View {
    hasher: KeyHasher,
    memory: Memtable,
    /// The last commit that readers may see. It is raised only after all of its
    /// changes are in memory, so nobody sees half a commit.
    visible: AtomicU64,
}

impl View {
    pub fn get(&self, key: &str) -> Option<Object> {
        let hash = self.hasher.hash(key);
        self.memory.get(hash, key, self.last_commit())?
    }

    pub fn last_commit(&self) -> CommitNo {
        CommitNo(self.visible.load(Ordering::Acquire))
    }

    /// Only the thread that owns the store may call this.
    fn show<'a>(&self, commits: impl IntoIterator<Item = (CommitNo, &'a Changes)>) {
        let mut last = None;
        for (commit_no, changes) in commits {
            let changes = changes
                .iter()
                .map(|(key, object)| (self.hasher.hash(key), key.into(), object.cloned()));
            self.memory.add(commit_no, changes);
            last = Some(commit_no);
        }
        if let Some(CommitNo(last)) = last {
            self.visible.store(last, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub fn objects(&self) -> std::collections::BTreeMap<String, Object> {
        self.memory.objects(self.last_commit())
    }
}

/// An open store. Exactly one thread owns it and makes the commits.
pub(crate) struct Store {
    view: Arc<View>,
    wal: Wal,
    last_commit: CommitNo,
    // Unlocks when everything else is gone.
    _lock: Lock,
}

impl Store {
    /// Opens the store on this disk, and makes a new one if there is none.
    pub fn open(disk: Arc<dyn Disk>, wal_file_size: u64) -> Result<(Self, Recovery), Error> {
        let lock = disk.lock(LOCK)?.ok_or(Error::Locked)?;
        let store_file = match read_store_file(&*disk)? {
            Some(store_file) => store_file,
            None => create(&*disk)?,
        };

        let hasher = KeyHasher::new(store_file.hash_secret);
        let memory = Memtable::default();
        let mut last_commit = CommitNo(0);
        let (wal, recovery) = Wal::open(disk, STORE_NO, wal_file_size, |commit| {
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
            Ok(())
        })?;

        let view = View {
            hasher,
            memory,
            visible: AtomicU64::new(last_commit.0),
        };
        let store = Self {
            view: Arc::new(view),
            wal,
            last_commit,
            _lock: lock,
        };
        Ok((store, recovery))
    }

    pub fn view(&self) -> Arc<View> {
        Arc::clone(&self.view)
    }

    /// Saves these commits together and gives the number of the first one. The others
    /// follow in order. If it fails, readers see none of them.
    ///
    /// Together they must fit in one group. See `format::MAX_ENTRIES`.
    pub fn commit(&mut self, group: &[Changes]) -> Result<CommitNo, Error> {
        let first = self.last_commit.0 + 1;
        let commits = || (first..).map(CommitNo).zip(group);
        self.wal
            .save(commits().map(|(number, changes)| (ONLY_SHARD, number, changes)))
            .map_err(|error| match error {
                SaveError::NotSaved(error) => Error::NotSaved(Arc::new(error)),
                SaveError::Unknown(error) => Error::ResultUnknown(Arc::new(error)),
                SaveError::Stopped => Error::Unavailable,
            })?;
        self.view.show(commits());
        self.last_commit.0 += group.len() as u64;
        Ok(CommitNo(first))
    }

    /// Whether every commit is refused until the store is opened again.
    #[cfg(test)]
    pub const fn is_stopped(&self) -> bool {
        self.wal.is_stopped()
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
    Wal::create(disk, STORE_NO)?;

    let mut store_file = StoreFile {
        database_id: [0; 16],
        hash_secret: [0; 16],
    };
    for random in [&mut store_file.database_id, &mut store_file.hash_secret] {
        getrandom::fill(random).map_err(|error| io::Error::other(error.to_string()))?;
    }
    let temporary = format!("{STORE}.tmp");
    let file = disk.create(&temporary)?;
    file.write_all_at(&store_file.encode(STORE_NO), 0)?;
    file.flush()?;
    disk.rename(&temporary, STORE)?;
    disk.flush_names("")?;
    Ok(store_file)
}
