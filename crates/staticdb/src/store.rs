//! The logic of a store: opening, recovery, commits and reads.
//!
//! New changes are in a memory table. When it is full, a new one is started, and the full
//! one is saved as a sorted table. Sorted tables are merged into levels in the background.
//! A read looks through all of them, newest first.
//!
//! Large values are written to slots of their own before the commit. The store knows the
//! current one of every key, so its slots are free again as soon as a commit replaces it.
//!
//! This is plain code without threads or queues, so tests can run it step by step.
//! See `worker` for the part that programs use.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use crate::compaction::{self, Failure, Goal, Limits};
use crate::disk::{Disk, Lock, WriteError, create_complete, delete_unfinished, random};
use crate::error::Error;
use crate::format::StoreFile;
pub(crate) use crate::large::Flushed;
use crate::large::{Large, LargeInfo, LargeValues, UnflushedValue, Uploading};
use crate::levels::{Part, Tables};
use crate::log::SaveError;
use crate::manifest::{Change, MANIFEST, Manifest};
use crate::memtable::Memtable;
use crate::object::{Change as KeyChange, Changes, CommitNo, DataType, MOST_SMALL, Object, Stored};
use crate::pages::{PageFile, Pages, SLOT};
use crate::shard::{Bound, HashedKey, KeyHash, KeyHasher, KeyId, ONLY_SHARD};
use crate::space::{Fill, Reserve, Space};
use crate::table::{Builder, Entry, Heads, Table, Unflushed};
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
    /// Larger values get slots of their own.
    pub most_small: usize,
    /// How much space is kept free.
    pub reserve: Reserve,
}

impl Settings {
    pub const NORMAL: Self = Self {
        memory_table: 128 << 20,
        heads: 512 << 20,
        growth: 1 << 10, // 64 MiB
        manifest: 1 << 20,
        merging: Limits::NORMAL,
        most_small: MOST_SMALL,
        reserve: Reserve::NORMAL,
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
    /// The current large value of every key that has one. It changes together with
    /// `visible`.
    large: RwLock<LargeValues>,
    most_small: usize,
    space: Space,
    /// Held while an upload checks for room and takes it. Otherwise several could take the
    /// same room, and there would be too little left for merging.
    admission: Mutex<()>,
    /// Held while a memory table is saved, so that the manifest is free until the end of it.
    /// It has the last commit that is in sorted tables.
    saving: Mutex<CommitNo>,
    /// The same for merging tables.
    merging: Mutex<()>,
    limits: Limits,
    /// A flush of the page file or manifest failed, so nothing more may be written.
    stopped: AtomicBool,
    /// The store is being closed, so nothing long may start.
    closing: AtomicBool,
    /// A commit has freed the slots of large values.
    freed: AtomicBool,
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
    /// How large the WAL file of this table is.
    wal_size: u64,
    /// The keys whose large value changed.
    large: LargeChanges,
}

/// The new large value of a key, or `None` if it no longer has one.
type LargeChanges = HashMap<KeyId, Option<LargeInfo>>;

/// The value of a key.
#[derive(Debug, Clone)]
pub(crate) enum Value {
    Small(Object),
    Large(DataType, Arc<Large>),
}

/// What a store can say about a key without using the disk.
pub(crate) enum Answer<T = Value> {
    Known(Option<T>),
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

    /// The current value of a key.
    pub fn get(&self, key: &str) -> Result<Answer, Error> {
        self.get_after(key, None)
    }

    /// Finishes a read that needs the disk.
    pub fn search(&self, search: &Search, file: &mut PageFile) -> Result<Option<Value>, Error> {
        let stored = self.find(search, file)?;
        if let Some(value) = self.resolve(&search.key, stored) {
            return Ok(value);
        }
        match self.get_after(&search.key, Some(search.limit))? {
            Answer::Known(value) => Ok(value),
            Answer::OnDisk(again) => self.search(&again, file),
        }
    }

    /// Looks for a key again if its large value was replaced after this commit.
    fn get_after(&self, key: &str, mut last: Option<CommitNo>) -> Result<Answer, Error> {
        loop {
            let (layers, limit) = self.now();
            if last == Some(limit) {
                let problem = "a large value is not listed";
                return Err(Error::damaged(MANIFEST, 0, problem));
            }
            last = Some(limit);
            match self.look(key, layers, limit) {
                Answer::OnDisk(search) => return Ok(Answer::OnDisk(search)),
                Answer::Known(stored) => {
                    if let Some(value) = self.resolve(key, stored) {
                        return Ok(Answer::Known(value));
                    }
                }
            }
        }
    }

    /// Gives `None` if it was a large value that has been replaced since. Its slots may
    /// already have other data. Then a newer commit is visible by now, so looking again
    /// helps.
    #[expect(clippy::option_option, reason = "there can be no value, or no answer")]
    fn resolve(&self, key: &str, stored: Option<Stored>) -> Option<Option<Value>> {
        Some(Some(match stored {
            None => return Some(None),
            Some(Stored::Small(object)) => Value::Small(object),
            Some(Stored::Large(pointer)) => {
                let id = self.hasher.id(key);
                let values = self.large.read().unwrap_or_else(PoisonError::into_inner);
                Value::Large(pointer.data_type, values.get(id, pointer.owner)?)
            }
        }))
    }

    /// Looks for a key as it was at the time of this commit. All commits up to it have to
    /// be in these layers.
    fn look(&self, key: &str, layers: Arc<Layers>, limit: CommitNo) -> Answer<Stored> {
        let key = self.hasher.with_hashes(key);
        let full = layers.full.iter().rev().map(|full| &full.memory);
        for memory in std::iter::once(&layers.memory).chain(full) {
            if let Some(stored) = memory.get(key.hash, key.key, limit) {
                return Answer::Known(stored);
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

    /// Reads what [`Shared::look`] did not find in memory.
    fn find(&self, search: &Search, file: &mut PageFile) -> Result<Option<Stored>, Error> {
        let key = HashedKey {
            key: &search.key,
            hash: search.hash,
            whole: search.whole,
        };
        for table in search.layers.tables.with_key(&key) {
            if let Some(found) = table.get(&key, &self.heads, file)? {
                if found.commit_no > search.limit {
                    let problem = "a table has a commit that does not exist yet";
                    return Err(Error::damaged(MANIFEST, 0, problem));
                }
                return Ok(found.stored);
            }
        }
        Ok(None)
    }

    /// The page file for one more thread.
    pub fn open_file(&self) -> io::Result<PageFile> {
        self.pages.open_file()
    }

    /// How many bytes the store uses. Free slots do not count.
    pub fn used(&self) -> u64 {
        self.pages.sizes().1 + self.space.logs()
    }

    pub const fn space(&self) -> &Space {
        &self.space
    }

    pub fn is_full(&self) -> bool {
        self.space.fill(self.used()) == Fill::Full
    }

    /// Whether free space is needed soon: the store is full, or an upload was refused.
    fn is_tight(&self) -> bool {
        self.space.is_tight(self.used())
    }

    /// Changes the size limit.
    pub fn set_limit(&self, limit: u64) -> Result<(), Error> {
        let before = self.space.limit();
        let was_lowered = self.pages.limit() > self.space.most_pages();
        self.space.set_limit(limit)?;
        // Setting the same limit again must not give it more room.
        self.limit_pages(limit < before || was_lowered);
        Ok(())
    }

    fn limit_pages(&self, is_lowered: bool) {
        self.pages.set_limit(if is_lowered {
            let used = self.pages.sizes().1;
            self.space.most_pages_after_lowering(used)
        } else {
            self.space.most_pages()
        });
    }

    /// Notes how much is free on the disk, because other programs can use it too.
    fn check_disk(&self) {
        // If nobody can tell, writing will.
        let free = self.disk.free_space().unwrap_or(u64::MAX);
        self.space.set_free(self.pages.sizes().0, free);

        // The more is freed after the limit was lowered, the less room is needed.
        let used = self.pages.sizes().1;
        if self.space.most_pages_after_lowering(used) < self.pages.limit() {
            self.limit_pages(true);
        }
    }

    /// Gives free space at the end of the page file back to the disk.
    pub fn shrink(&self) {
        // If it fails, the space can still be used by this store.
        while self.pages.shrink().unwrap_or(false) {}
        self.check_disk();
    }

    /// Whether commits have freed slots since this was called last.
    pub fn has_freed_slots(&self) -> bool {
        self.freed.swap(false, Ordering::Relaxed)
    }

    /// How many keys have a large value.
    pub fn large_values(&self) -> usize {
        let values = self.large.read();
        values.unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether this large value is in this store.
    pub fn has(&self, large: &Large) -> bool {
        large.is_in(&self.pages)
    }

    /// Starts to write a large value. If its size is known, all of its space is taken now.
    pub fn start_upload(&self, size: Option<u64>) -> Result<Uploading, Error> {
        if self.is_stopped() {
            return Err(Error::Unavailable);
        }
        self.check_disk();
        let _one_at_a_time = lock(&self.admission);
        self.check_room(Uploading::first_size(size))?;
        Uploading::start(&self.pages, size).map_err(Self::not_uploaded)
    }

    /// Writes the next part of a large value.
    pub fn write_upload(
        &self,
        upload: &mut Uploading,
        file: &mut PageFile,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let missing = upload.missing_slots(bytes.len());
        if missing > 0 {
            let _one_at_a_time = lock(&self.admission);
            self.check_room(u64::from(missing) * SLOT as u64)?;
            let result = upload.reserve(&self.pages, bytes.len());
            result.map_err(Self::not_uploaded)?;
        }
        upload.write(file, bytes).map_err(Self::not_uploaded)
    }

    fn check_room(&self, bytes: u64) -> Result<(), Error> {
        match self.space.free(self.used()) {
            free if free < bytes => {
                self.space.want(bytes);
                Err(Error::StoreFull)
            }
            _ => Ok(()),
        }
    }

    fn not_uploaded(error: io::Error) -> Error {
        match error.kind() {
            io::ErrorKind::StorageFull => Error::StoreFull,
            _ => Error::NotSaved(Arc::new(error)),
        }
    }

    /// Writes the values that are too large for sorted tables. They are given back with
    /// [`Changes::set_large`] once the page file is flushed.
    pub fn write_large(
        &self,
        changes: &Changes,
        file: &mut PageFile,
    ) -> Result<Vec<(String, UnflushedValue)>, Error> {
        let write = |(key, bytes): (&str, &[u8])| {
            let mut upload = self.start_upload(Some(bytes.len() as u64))?;
            for part in bytes.chunks(MOST_SMALL) {
                self.write_upload(&mut upload, file, part)?;
            }
            Ok((key.to_owned(), upload.finish()))
        };
        changes.large(self.most_small).map(write).collect()
    }

    pub const fn most_small(&self) -> usize {
        self.most_small
    }

    /// Makes sure that everything written to the page file so far stays there.
    pub fn flush(&self) -> Result<Flushed, Error> {
        if self.is_stopped() {
            return Err(Error::Unavailable);
        }
        let result = Flushed::new(&self.pages);
        result.map_err(|error| Error::NotSaved(Arc::new(self.write_failed(error))))
    }

    /// Whether the background threads have nothing left to do.
    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        let tables = &self.now().0.tables;
        !self.has_full_table()
            && compaction::pick(tables, &self.limits, self.goal()).is_none()
            && !self.should_save_early()
    }

    /// How many objects the sorted tables have, older versions and deletes included.
    #[cfg(test)]
    pub fn saved_objects(&self) -> u32 {
        let tables = &self.now().0.tables;
        let parts = tables.levels.iter().flatten().chain(&tables.new);
        parts.map(|part| part.table.objects()).sum()
    }

    /// How many slots are in use without belonging to a table or to the large value of a
    /// key.
    #[cfg(test)]
    pub fn unknown_slots(&self) -> u32 {
        let slots = self.pages.slots();
        let tables = &self.now().0.tables;
        let parts = tables.levels.iter().flatten().chain(&tables.new);
        let tables = parts.map(|part| part.table.blocks().div_ceil(16));
        let values = self.large.read().unwrap();
        let count = |value: &Arc<Large>| crate::slots::count_slots(value.ranges()).unwrap();
        let values = values.iter().map(count);
        slots.total() - slots.free() - 1 - tables.sum::<u32>() - values.sum::<u32>()
    }

    /// Whether all commits up to this one are in sorted tables, if their memory table was
    /// started before.
    pub fn is_saved(&self, commit: CommitNo) -> bool {
        let full = self.now().0.full.first().cloned();
        full.is_none_or(|full| full.last_commit > commit)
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
        let mut last_saved = lock(&self.saving);
        let Some(full) = self.now().0.full.first().cloned() else {
            return Ok(());
        };
        self.check_running()?;
        let first_commit = CommitNo(last_saved.0 + 1);
        let table = self
            .build(&full.memory, first_commit)
            .map_err(|error| self.write_failed(error))?;
        let mut changes = vec![
            Change::AddTable(table.info(0, Bound::START)),
            Change::WalStart(full.next_wal),
            Change::Shard(ONLY_SHARD, full.last_commit),
        ];
        let large = full.large.iter();
        changes.extend(large.map(|(key, info)| Change::LargeValue(*key, info.clone())));
        self.record(&changes, |layers| {
            layers.full.remove(0);
            layers.tables.new.push(Part {
                table: Arc::new(table),
                start: Bound::START,
            });
        })?;
        *last_saved = full.last_commit;
        // What cannot be deleted now is deleted later, or when the store is opened again.
        let _ = wal::delete_before(&*self.disk, full.next_wal);
        self.space.wal_shrank(full.wal_size);
        self.check_disk();
        Ok(())
    }

    fn build(&self, memory: &Memtable, first_commit: CommitNo) -> Result<Table, WriteError> {
        let write = || {
            let mut builder = Builder::new(&self.pages, first_commit, true);
            let mut place = [0; _];
            memory.each_newest(|key, commit_no, stored| {
                let entry = Entry::new(stored, &mut place);
                builder.add(&self.hasher.with_hashes(key), commit_no, entry)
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
        changes: &[Change],
        change_layers: impl FnOnce(&mut Layers),
    ) -> io::Result<()> {
        // It is held until the end, so both change in the same order.
        let mut manifest = lock(&self.manifest);
        let result = manifest.change(changes);
        self.space.set_manifest(manifest.size());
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
    /// With `everything`, it only does what is needed so that no old data from commits up to
    /// this one takes up space any more. It uses up to one thread for each open file.
    pub fn merge_tables(
        &self,
        files: &mut [PageFile],
        everything: Option<CommitNo>,
    ) -> io::Result<bool> {
        let _one_at_a_time = lock(&self.merging);
        let layers = self.now().0;
        let goal = everything.map_or_else(|| self.goal(), Goal::Everything);
        let Some(step) = compaction::pick(&layers.tables, &self.limits, goal) else {
            return Ok(false);
        };
        self.check_running()?;
        let result = step.run(
            &self.pages,
            &self.hasher,
            files,
            self.limits.table,
            &self.closing,
        );
        let merged = match result {
            Ok(merged) => merged,
            // The damaged table is left alone from now on. Others may still be merged.
            Err(Failure::Read(Error::Damaged { .. })) => return Ok(true),
            Err(Failure::Read(Error::Io(error))) => {
                return Err(io::Error::new(error.kind(), error));
            }
            Err(Failure::Read(error)) => return Err(io::Error::other(error)),
            Err(Failure::Write(error)) => return Err(self.write_failed(error)),
            Err(Failure::Interrupted) => return Err(io::ErrorKind::Interrupted.into()),
        };
        self.record(&step.changes(&merged), |layers| {
            step.apply(&mut layers.tables, merged);
        })?;
        self.check_disk();
        Ok(true)
    }

    /// A full store has to find free space sooner.
    fn goal(&self) -> Goal {
        if self.is_tight() {
            Goal::FreeSpace
        } else {
            Goal::Normal
        }
    }

    /// Whether the deletes in memory would free much space, and the store needs it. See
    /// [`Store::save_early`].
    pub fn should_save_early(&self) -> bool {
        let layers = self.now().0;
        self.is_tight()
            && layers.full.is_empty()
            && compaction::is_worth_saving(&layers.tables, layers.memory.deletes())
    }

    /// Whether another memory table can be saved. If not, merging makes room for it.
    pub fn has_room_for_table(&self) -> bool {
        let tables = &self.now().0.tables;
        // If damage keeps the tables from being merged, more of them are the lesser evil.
        tables.new.len() < MOST_NEW_TABLES
            || compaction::pick(tables, &self.limits, self.goal()).is_none()
    }

    /// How many tables came from memory and are not merged yet.
    pub fn new_tables(&self) -> usize {
        self.now().0.tables.new.len()
    }

    /// How far merging is behind: 0 if it keeps up, and more the slower commits should be.
    pub fn backlog(&self) -> usize {
        self.new_tables().saturating_sub(MANY_NEW_TABLES)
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
    /// The keys whose large value changed since the memory table was started.
    large: LargeChanges,
    // Unlocks when everything else is gone.
    _lock: Lock,
}

impl Store {
    /// Opens the store on this disk, and makes a new one if there is none. It may take as
    /// many bytes as `limit` says, or 80% of the disk.
    pub fn open(
        disk: Arc<dyn Disk>,
        settings: Settings,
        limit: Option<u64>,
    ) -> Result<(Self, Recovery), Error> {
        let limit = match limit {
            Some(limit) => limit,
            None => disk.total_space()? / 10 * 8,
        };
        let space = Space::new(limit, settings.reserve)?;
        let lock = disk.lock(LOCK)?.ok_or(Error::Locked)?;
        let store_file = match read_store_file(&*disk)? {
            Some(store_file) => store_file,
            None => create(&*disk)?,
        };

        // From here on, everything that the manifest says is certain to stay.
        let (manifest, contents) = Manifest::open(Arc::clone(&disk), STORE_NO, settings.manifest)?;
        let pages = Pages::open(Arc::clone(&disk), STORE_NO, settings.growth)?;
        space.set_manifest(manifest.size());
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
        let (mut large, mut large_changes) = (contents.large, LargeChanges::new());
        let start = contents.wal_start;
        let (wal, recovery) = Wal::open(Arc::clone(&disk), STORE_NO, start, |replay| {
            match replay {
                // Each file is one memory table.
                Replay::File(next_wal, wal_size) => {
                    space.wal_grew(wal_size);
                    if !memory.is_empty() {
                        full.push(Arc::new(FullTable {
                            memory: Arc::new(std::mem::take(&mut memory)),
                            last_commit,
                            next_wal,
                            wal_size,
                            large: std::mem::take(&mut large_changes),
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
                    let mut changes = Vec::with_capacity(commit.changes.len());
                    for (key, stored, ranges) in commit.changes {
                        // The same as when the commit was made. See `Store::publish`.
                        let info = match &stored {
                            Some(Stored::Large(new)) => {
                                Some(LargeInfo::new(new.owner, new.size, ranges)?)
                            }
                            _ => None,
                        };
                        if info.is_some() || !large.is_empty() {
                            let id = hasher.id(&key);
                            let before = match info.clone() {
                                Some(info) => large.insert(id, info),
                                None => large.remove(&id),
                            };
                            if info.is_some() || before.is_some() {
                                large_changes.insert(id, info);
                            }
                        }
                        changes.push((hasher.hash(&key), key.into(), stored));
                    }
                    memory.add(last_commit, changes);
                }
            }
            Ok(())
        })?;

        space.wal_grew(wal.size());

        // Only now is it known which ones are still in use. The slots of the others may
        // have been given to somebody else already.
        let mut values = LargeValues::default();
        for (key, info) in large {
            let slots = pages.slots().claim(&info.ranges).ok_or_else(|| {
                let problem = "a large value has slots that are not free or do not exist";
                Error::damaged(MANIFEST, 0, problem)
            })?;
            values.set(key, Some(Arc::new(Large::new(&info, slots))));
        }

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
            large: RwLock::new(values),
            most_small: settings.most_small,
            space,
            admission: Mutex::default(),
            saving: Mutex::new(contents.last_commit),
            merging: Mutex::default(),
            limits: settings.merging,
            stopped: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            freed: AtomicBool::new(false),
        };
        let used = shared.pages.sizes().1;
        shared.limit_pages(shared.space.was_lowered(used));
        shared.check_disk();
        let store = Self {
            shared: Arc::new(shared),
            memory,
            memory_limit: settings.memory_table,
            wal,
            last_commit,
            large: large_changes,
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
        // The WAL is usually smaller, but the slots of large values are listed only there.
        let size = self
            .memory
            .memory()
            .max(usize::try_from(self.wal.size()).unwrap_or(0));
        size >= self.memory_limit && !self.memory.is_empty()
    }

    /// Saves these commits together and gives the number of the first one. The others
    /// follow in order. If it fails, readers see none of them.
    ///
    /// Together they must fit in one group. See `format::MAX_ENTRIES`. Large values have to
    /// be on the disk already.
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
        let size = self.wal.size();
        let commits_to_save = commits().map(|(number, changes)| (ONLY_SHARD, number, changes));
        let result = self.wal.save(commits_to_save);
        self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size() - size);

        for (commit_no, changes) in commits() {
            let hasher = &self.shared.hasher;
            let changes = changes
                .iter()
                .map(|(key, change)| (hasher.hash(key), key.into(), change.stored()));
            self.memory.add(commit_no, changes);
        }
        self.last_commit.0 += group.len() as u64;
        self.publish(group);
        Ok(CommitNo(first))
    }

    /// Stops the whole store together with the WAL. The WAL may already say that new large
    /// values are in use, so nobody else may get their slots.
    fn check_wal<T>(&self, result: Result<T, SaveError>) -> Result<T, Error> {
        if self.wal.is_stopped() {
            self.shared.stop();
        }
        result.map_err(Error::from)
    }

    /// Lets readers see these commits, and frees the large values that they replace.
    fn publish(&mut self, group: &[Changes]) {
        let shared = &self.shared;
        // Only this thread changes it.
        let values = shared.large.read().unwrap_or_else(PoisonError::into_inner);
        let is_empty = values.is_empty();
        drop(values);
        let large = |change: &KeyChange| match change {
            KeyChange::SetLarge(_, large) => Some(Arc::clone(large)),
            KeyChange::Set(_) | KeyChange::Delete => None,
        };
        let changes = group.iter().flat_map(Changes::iter);
        let changes: Vec<_> = if is_empty && !group.iter().any(Changes::has_uploaded) {
            Vec::new()
        } else {
            let ids = changes.map(|(key, change)| (shared.hasher.id(key), large(change)));
            ids.collect()
        };

        let mut old = Vec::new();
        let mut values = shared.large.write().unwrap_or_else(PoisonError::into_inner);
        for (id, new) in changes {
            let info = new.as_ref().map(|large| large.info());
            let before = values.set(id, new);
            if info.is_some() || before.is_some() {
                self.large.insert(id, info);
            }
            old.extend(before);
        }
        // Whoever finds that a value was replaced can see the commit that did it.
        shared.visible.store(self.last_commit.0, Ordering::Release);
        drop(values);
        // The slots of the old values are free from here on, unless someone still reads them.
        if !old.is_empty() {
            drop(old);
            shared.freed.store(true, Ordering::Relaxed);
        }
    }

    /// Makes the memory table count as full, so that it is saved. It does nothing if there
    /// are no commits in it.
    pub fn save_early(&mut self) -> Result<(), Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        if !self.memory.is_empty() {
            self.start_memory_table()?;
        }
        Ok(())
    }

    /// Starts a new memory table and a new WAL file. They always go together, so a WAL
    /// file can be deleted once its memory table is saved.
    fn start_memory_table(&mut self) -> Result<(), Error> {
        let wal_size = self.wal.size();
        let result = self.wal.start_file();
        let next_wal = self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size());
        let memory = Arc::new(Memtable::default());
        let full = FullTable {
            memory: std::mem::replace(&mut self.memory, Arc::clone(&memory)),
            last_commit: self.last_commit,
            next_wal,
            wal_size,
            large: std::mem::take(&mut self.large),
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
        assert!(self.shared.is_stopped() || !self.wal.is_stopped());
        self.shared.is_stopped()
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
