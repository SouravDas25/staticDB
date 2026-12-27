//! The logic of a store: opening, recovery, commits and reads.
//!
//! A commit is first saved in the WAL. Then it waits until it can be shown to readers. For most
//! commits, that is right away. A joint commit first has to be saved by other stores too, and
//! whatever comes after it waits as well, so that readers see all commits in order.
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

#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

mod opening;
mod scan;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use crate::changes::{Change as KeyChange, Changes};
use crate::compaction::{Borders, Failure, Goal, Limits, Step};
use crate::handover::{Handover, Taken};
pub use crate::large::Flushed;
use crate::large::{Large, LargeInfo, LargeValues, UnflushedValue, Uploading};
use crate::levels::{Part, Tables};
use crate::manifest::{Change, MANIFEST, Manifest};
use crate::memtable::Memtable;
use crate::space::{Fill, Reserve, Space};
use crate::stored::{MOST_SMALL, Stored};
use crate::table::{Builder, Entry, Heads, Table, Unflushed};
use crate::wal::{Wal, WalStart};
use crate::{compaction, wal};
use staticdb_disk::{Disk, Lock, OwnerId, PageFile, Pages, SLOT, SaveError, WriteError};
use staticdb_joint::{Joint, JointHead, JointNo, JointPart, Reply, Settled, Then, Verdict, Wake};
use staticdb_types::{
    Bound, CommitNo, DataType, Error, HashRange, HashedKey, KeyHash, KeyHasher, KeyId, Object,
    Ranges, Territory,
};

pub use opening::{Opening, create};

/// How many full memory tables can wait until they are saved. Then commits wait too.
const MOST_WAITING: usize = 1;
/// With more new tables than this, commits are slowed down, so that merging can keep up.
const MANY_NEW_TABLES: usize = 8;
/// With this many new tables, full memory tables wait until some are merged.
const MOST_NEW_TABLES: usize = 20;

/// Sizes that tests make small.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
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
pub struct Shared {
    store_no: u32,
    disk: Arc<dyn Disk>,
    hasher: KeyHasher,
    /// It is replaced as a whole, so a read that has started keeps what it needs. Whoever
    /// locks those of several stores starts with the lowest store number.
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
    saving: Mutex<()>,
    /// What the manifest says. It only changes while the manifest is locked.
    listed: Mutex<Listed>,
    /// The same for merging tables.
    merging: Mutex<()>,
    limits: Limits,
    /// Whether tables that are partly dead are written again without the dead data.
    cleaning: AtomicBool,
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
    recent: Arc<Recent>,
    /// Full memory tables that are not saved as sorted tables yet, oldest first.
    full: Vec<Arc<FullTable>>,
    tables: Tables,
    /// Which keys the store has.
    territory: Arc<Territory>,
    /// What only a missing store could tell.
    doubt: Arc<Doubt>,
}

impl Layers {
    /// Which keys the store has if the manifest says this, but does not know yet what is in
    /// the memory tables.
    fn territory_after(&self, listed: &Territory) -> Territory {
        let mut territory = listed.clone();
        let full = self.full.iter().map(|full| &full.recent);
        for recent in full.chain([&self.recent]) {
            for step in &lock(&recent.extra).moves {
                step.apply(&mut territory);
            }
        }
        territory
    }
}

/// The commits of one WAL file: a memory table, and what else the manifest has to know
/// about them.
#[derive(Default)]
struct Recent {
    memory: Memtable,
    extra: Mutex<Extra>,
}

#[derive(Default)]
struct Extra {
    /// The keys whose large value changed.
    large: LargeChanges,
    moves: Vec<Move>,
    /// Tables that came from other stores.
    taken: Vec<Part>,
    /// The last joint commit that is settled, for each opening.
    settled: BTreeMap<u64, u64>,
    /// Those that do not count. There is no part if it is from before a crash.
    given_up: Vec<(JointNo, Option<Arc<JointPart<Half>>>)>,
}

impl Extra {
    /// Everything up to this one is settled. They always come in order.
    fn settle(&mut self, number: JointNo) {
        if number != JointNo::default() {
            self.settled.insert(number.opening, number.count);
        }
    }

    fn last_settled(&self) -> JointNo {
        let last = self.settled.last_key_value();
        last.map_or_else(JointNo::default, |(&opening, &count)| JointNo {
            opening,
            count,
        })
    }
}

/// The new large value of a key, or `None` if it no longer has one.
type LargeChanges = HashMap<KeyId, Option<(KeyHash, LargeInfo)>>;

/// A range that went to another store, or came from one.
#[derive(Debug, Clone, Copy)]
enum Move {
    Gave(HashRange, CommitNo),
    Took(HashRange),
}

impl Move {
    fn apply(self, territory: &mut Territory) {
        let result = match self {
            Self::Gave(range, commit) => territory.give(range, commit),
            Self::Took(range) => territory.take(range),
        };
        result.expect("it was checked before");
    }
}

struct FullTable {
    recent: Arc<Recent>,
    /// The number of its WAL file.
    file_no: u64,
    last_commit: CommitNo,
    /// Where the WAL goes on after the commits in this table.
    next_wal: WalStart,
    /// How large the WAL file of this table is.
    wal_size: u64,
    /// All of its commits are settled. Only then can it be saved.
    is_complete: AtomicBool,
}

impl FullTable {
    fn is_complete(&self) -> bool {
        self.is_complete.load(Ordering::Acquire)
    }
}

/// What the manifest says.
#[derive(Clone)]
struct Listed {
    /// The last commit that is in sorted tables.
    last_commit: CommitNo,
    territory: Arc<Territory>,
    /// The number of the last opening of the database, and the oldest one that can have joint
    /// commits that are not settled in all stores.
    opening: u64,
    oldest: u64,
}

/// Keys and ranges with a joint commit of which nobody knows whether it counts.
#[derive(Debug, Clone, Default)]
struct Doubt {
    keys: HashSet<KeyId>,
    ranges: Ranges,
}

impl Doubt {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.ranges.is_empty()
    }

    fn add(&mut self, changes: &Changes, hasher: &KeyHasher) {
        self.keys
            .extend(changes.iter().map(|(key, _)| hasher.id(key)));
        match changes.handover() {
            None => {}
            Some(Handover::Give(range)) => self.ranges.add(*range),
            Some(Handover::Take(taken)) => self.ranges.add(taken.range),
        }
    }
}

/// The value of a key.
#[derive(Debug, Clone)]
pub enum Value {
    Small(Object),
    Large(DataType, Arc<Large>),
}

/// What a store has for a key.
#[derive(Debug, Clone)]
pub enum Found<T = Value> {
    Here(Option<T>),
    /// The key belongs to another store.
    Elsewhere,
}

/// What a store can say about a key without using the disk.
pub enum Answer<T = Value> {
    Known(Found<T>),
    OnDisk(Search),
}

/// A read that needs the disk. It holds on to the tables that it has to look at.
pub struct Search {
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

    /// The layers, and what the manifest says about ranges. Both change together when a memory
    /// table is saved. If they were read one after the other, a table that has just come from
    /// another store could be here without its range, and all of it would look dead.
    fn listed_now(&self) -> (Arc<Layers>, Borders) {
        let layers = self.layers.read().unwrap_or_else(PoisonError::into_inner);
        let listed = lock(&self.listed);
        let borders = Borders {
            territory: Arc::clone(&listed.territory),
            last_commit: listed.last_commit,
            is_cleaning: self.cleaning.load(Ordering::Relaxed),
        };
        (Arc::clone(&layers), borders)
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
    pub fn search(&self, search: &Search, file: &mut PageFile) -> Result<Found, Error> {
        let stored = self.find(search, file)?;
        if let Some(value) = self.resolve(&search.key, stored) {
            return Ok(Found::Here(value));
        }
        match self.get_after(&search.key, Some(search.limit))? {
            Answer::Known(found) => Ok(found),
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
            match self.look(key, layers, limit)? {
                Answer::OnDisk(search) => return Ok(Answer::OnDisk(search)),
                Answer::Known(Found::Elsewhere) => return Ok(Answer::Known(Found::Elsewhere)),
                Answer::Known(Found::Here(stored)) => {
                    if let Some(value) = self.resolve(key, stored) {
                        return Ok(Answer::Known(Found::Here(value)));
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
    fn look(
        &self,
        key: &str,
        layers: Arc<Layers>,
        limit: CommitNo,
    ) -> Result<Answer<Stored>, Error> {
        let key = self.hasher.with_hashes(key);
        let doubt = &layers.doubt;
        if !doubt.is_empty()
            && (doubt.ranges.contains(key.hash) || doubt.keys.contains(&self.hasher.id(key.key)))
        {
            return Err(Error::Unavailable);
        }
        if !layers.territory.own.contains(key.hash) {
            return Ok(Answer::Known(Found::Elsewhere));
        }
        let full = layers.full.iter().rev().map(|full| &full.recent);
        for recent in std::iter::once(&layers.recent).chain(full) {
            if let Some(stored) = recent.memory.get(key.hash, key.key, limit) {
                return Ok(Answer::Known(Found::Here(stored)));
            }
        }
        let mut tables = layers.tables.with_key(&key);
        if tables.all(|table| table.rules_out(&key)) {
            return Ok(Answer::Known(Found::Here(None)));
        }
        drop(tables);
        Ok(Answer::OnDisk(Search {
            key: key.key.into(),
            hash: key.hash,
            whole: key.whole,
            limit,
            layers,
        }))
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

    /// The disk, for files that do not belong to the engine.
    pub const fn disk(&self) -> &Arc<dyn Disk> {
        &self.disk
    }

    pub const fn store_no(&self) -> u32 {
        self.store_no
    }

    pub const fn hasher(&self) -> &KeyHasher {
        &self.hasher
    }

    /// Which keys the store has now.
    pub fn territory(&self) -> Arc<Territory> {
        Arc::clone(&self.now().0.territory)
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

    /// The large value of this key, unless it was replaced since.
    pub fn large_value(&self, key: KeyId, owner: OwnerId) -> Option<Arc<Large>> {
        let values = self.large.read().unwrap_or_else(PoisonError::into_inner);
        values.get(key, owner)
    }

    /// For a sorted table that comes from another store.
    pub fn builder(&self, first_commit: CommitNo) -> Builder<'_> {
        Builder::new(&self.pages, first_commit, true)
    }

    /// How many tables are not merged yet, or came from other stores and are not even in the
    /// manifest.
    pub fn waiting_tables(&self) -> usize {
        let tables = &self.now().0.tables;
        tables.new.len() + tables.taken.len()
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
        Uploading::start(&self.pages, size).map_err(|error| self.not_written(error))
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
            result.map_err(|error| self.not_written(error))?;
        }
        upload
            .write(file, bytes)
            .map_err(|error| self.not_written(error))
    }

    fn check_room(&self, bytes: u64) -> Result<(), Error> {
        match self.space.free(self.used()) {
            free if free < bytes => {
                self.space.want(bytes);
                Err(Error::StoreFull(self.store_no))
            }
            _ => Ok(()),
        }
    }

    /// The error if new data could not be written.
    pub fn not_written(&self, error: io::Error) -> Error {
        match error.kind() {
            io::ErrorKind::StorageFull => Error::StoreFull(self.store_no),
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
    #[cfg(any(test, feature = "testing"))]
    pub fn is_idle(&self) -> bool {
        let (layers, borders) = self.listed_now();
        !self.has_full_table()
            && self.pick(&layers.tables, &borders, self.goal()).is_none()
            && !forget(&mut borders.territory.as_ref().clone(), &layers.tables)
            && !self.should_save_early()
    }

    /// How many objects the sorted tables have, older versions and deletes included.
    #[cfg(any(test, feature = "testing"))]
    pub fn saved_objects(&self) -> u32 {
        let tables = &self.now().0.tables;
        let parts = tables.levels.iter().flatten().chain(&tables.new);
        let parts = parts.chain(&tables.taken);
        parts.map(|part| part.table.objects()).sum()
    }

    /// How many slots are in use without belonging to a table or to the large value of a
    /// key.
    #[cfg(any(test, feature = "testing"))]
    pub fn unknown_slots(&self) -> u32 {
        let slots = self.pages.slots();
        let tables = &self.now().0.tables;
        let parts = tables.levels.iter().flatten().chain(&tables.new);
        let parts = parts.chain(&tables.taken);
        let tables = parts.map(|part| part.table.blocks().div_ceil(16));
        let values = self.large.read().unwrap();
        let count = |value: &Arc<Large>| staticdb_disk::count_slots(value.ranges()).unwrap();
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
        self.next_full_table().is_some()
    }

    fn next_full_table(&self) -> Option<Arc<FullTable>> {
        let first = self.now().0.full.first().cloned();
        first.filter(|full| full.is_complete())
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
        let Some(full) = self.next_full_table() else {
            return Ok(());
        };
        self.check_running()?;
        let (last_saved, oldest) = {
            let listed = lock(&self.listed);
            (listed.last_commit, listed.oldest)
        };
        let table = self
            .build(&full.recent.memory, CommitNo(last_saved.0 + 1))
            .map_err(|error| self.write_failed(error))?;
        // The store had nothing left from ranges that it gave away before these commits.
        let table = table.map(|table| Part {
            table: Arc::new(table),
            start: Bound::START,
            clean: last_saved,
        });

        // From here on, nobody else can change what is listed. It has to be locked before the
        // other one, as in `forget_given`.
        let manifest = lock(&self.manifest);
        let extra = lock(&full.recent.extra);
        let mut territory = lock(&self.listed).territory.as_ref().clone();
        // The tables from other stores are older than any change to their keys here.
        let mut changes: Vec<_> = extra
            .taken
            .iter()
            .chain(&table)
            .map(|part| Change::AddTable(part.info(0)))
            .collect();
        changes.push(Change::WalStart(full.next_wal));
        changes.push(Change::Saved(full.last_commit));
        let large = extra.large.iter();
        changes.extend(large.map(|(key, value)| Change::LargeValue(*key, value.clone())));
        // Older ones are settled in all stores, so nobody asks any more.
        for (&opening, &count) in extra.settled.range(oldest..) {
            changes.push(Change::Settled(JointNo { opening, count }));
        }
        let given_up = extra.given_up.iter();
        // Usually all stores have written down by now that it is over.
        let given_up = given_up.filter(|(number, part)| {
            let is_over = |part: &Arc<JointPart<Half>>| part.is_noted_everywhere();
            number.opening >= oldest && !part.as_ref().is_some_and(is_over)
        });
        changes.extend(given_up.map(|(number, _)| Change::GivenUp(*number)));
        if !extra.moves.is_empty() {
            for step in &extra.moves {
                step.apply(&mut territory);
            }
            changes.push(Change::Territory(territory.clone()));
        }

        self.record_in(manifest, &changes, |layers, listed| {
            layers.full.remove(0);
            let is_listed_now = |part: &Part| {
                let mut taken = extra.taken.iter();
                taken.any(|other| Arc::ptr_eq(&other.table, &part.table))
            };
            layers.tables.taken.retain(|part| !is_listed_now(part));
            layers
                .tables
                .new
                .extend(extra.taken.iter().cloned().chain(table));
            listed.last_commit = full.last_commit;
            listed.territory = Arc::new(territory);
        })?;
        // What cannot be deleted now is deleted later, or when the store is opened again.
        let _ = wal::delete_before(&*self.disk, full.next_wal);
        self.space.wal_shrank(full.wal_size);
        self.check_disk();
        Ok(())
    }

    /// Gives `None` if there are no changes to keys.
    fn build(
        &self,
        memory: &Memtable,
        first_commit: CommitNo,
    ) -> Result<Option<Table>, WriteError> {
        if memory.is_empty() {
            return Ok(None);
        }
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
        Ok(tables.pop())
    }

    /// Saves these changes to the manifest, and then makes them in memory as well.
    fn record(
        &self,
        changes: &[Change],
        change: impl FnOnce(&mut Layers, &mut Listed),
    ) -> io::Result<()> {
        self.record_in(lock(&self.manifest), changes, change)
    }

    /// The same with a manifest that is locked already. It is held until the end, so both
    /// change in the same order.
    fn record_in(
        &self,
        mut manifest: MutexGuard<'_, Manifest>,
        changes: &[Change],
        change: impl FnOnce(&mut Layers, &mut Listed),
    ) -> io::Result<()> {
        let result = manifest.change(changes);
        self.space.set_manifest(manifest.size());
        if manifest.is_stopped() {
            // The manifest may list the new tables. Their slots must not be used again,
            // although nothing here refers to them any more.
            self.stop();
        }
        match result {
            Ok(()) => self.change_layers(|layers| change(layers, &mut lock(&self.listed))),
            Err(SaveError::NotSaved(error) | SaveError::Unknown(error)) => return Err(error),
            Err(SaveError::Stopped) => self.check_running()?,
        }
        Ok(())
    }

    /// Takes ranges that were given away off the list once no table in the manifest can have
    /// old data from them. After that, the store can take them again. Memory tables only have
    /// newer commits, so they do not matter.
    fn forget_given(&self) -> io::Result<()> {
        if lock(&self.listed).territory.given.is_empty() {
            return Ok(());
        }
        let manifest = lock(&self.manifest);
        let (layers, borders) = self.listed_now();
        let mut territory = borders.territory.as_ref().clone();
        if !forget(&mut territory, &layers.tables) {
            return Ok(());
        }
        self.check_running()?;
        let change = Change::Territory(territory.clone());
        self.record_in(manifest, &[change], |layers, listed| {
            layers.territory = Arc::new(layers.territory_after(&territory));
            listed.territory = Arc::new(territory);
        })
    }

    /// Whether tables that are partly dead are written again without the dead data. It is
    /// better to wait with that while more and more is given away. A full store does it in any
    /// case. Whoever switches it on has to wake the merger.
    pub fn set_cleaning(&self, is_wanted: bool) {
        self.cleaning.store(is_wanted, Ordering::Relaxed);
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
        let (layers, borders) = self.listed_now();
        let goal = everything.map_or_else(|| self.goal(), Goal::Everything);
        let Some(step) = self.pick(&layers.tables, &borders, goal) else {
            // A memory table can have been saved since, or the store was just opened.
            self.forget_given()?;
            return Ok(false);
        };
        self.check_running()?;
        let result = step.run(
            &borders,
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
            Err(Failure::Write(error)) => {
                let error = self.write_failed(error);
                let is_lowered = self.pages.limit() > self.space.most_pages();
                if error.kind() == io::ErrorKind::StorageFull && is_lowered {
                    // The room that was left after the limit was lowered is used up. Without
                    // some more, nothing could ever be freed again.
                    self.limit_pages(true);
                }
                return Err(error);
            }
            Err(Failure::Interrupted) => return Err(io::ErrorKind::Interrupted.into()),
        };
        self.record(&step.changes(&merged), |layers, _| {
            step.apply(&mut layers.tables, merged);
        })?;
        self.check_disk();
        // The step is done, whatever becomes of this. If it fails, the last round tries again.
        let _ = self.forget_given();
        Ok(true)
    }

    fn pick(&self, tables: &Tables, borders: &Borders, goal: Goal) -> Option<Step> {
        compaction::pick(tables, &self.limits, goal, borders)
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
            && compaction::is_worth_saving(&layers.tables, layers.recent.memory.deletes())
    }

    /// Whether another memory table can be saved. If not, merging makes room for it.
    pub fn has_room_for_table(&self) -> bool {
        let (layers, borders) = self.listed_now();
        // Merging needs some room itself. If tables took the last of it, nothing could ever be
        // freed again.
        let table = layers
            .full
            .first()
            .map_or(0, |full| full.recent.memory.memory());
        let needed = table.div_ceil(SLOT) as u64 + u64::from(self.limits.most_room());
        let has_room = u64::from(self.pages.room()) >= needed;
        // If damage keeps the tables from being merged, more of them are the lesser evil.
        (has_room && layers.tables.new.len() < MOST_NEW_TABLES)
            || self.pick(&layers.tables, &borders, self.goal()).is_none()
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

/// Takes ranges off the list if no table can have old data from them, and gives whether there
/// were any.
fn forget(territory: &mut Territory, tables: &Tables) -> bool {
    territory.forget(|range, commit| tables.may_have(range, commit))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic leaves at most a table that was never listed.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a store shows to its readers when a commit becomes visible.
pub struct Half {
    shared: Arc<Shared>,
    /// Readers may see everything up to this commit.
    number: CommitNo,
    recent: Arc<Recent>,
    /// The new large value of each key that is changed, or `None` if it has none.
    large: Vec<(KeyId, KeyHash, Option<Arc<Large>>)>,
    handover: Option<Handover>,
}

impl staticdb_joint::Half for Half {
    fn show_together(halves: Vec<Self>, then: Option<Then>) {
        make_visible(halves, then);
    }
}

/// Shows a joint commit to the readers of all of its stores at the same moment, and does
/// `then` while nobody can look.
fn make_visible(mut halves: Vec<Half>, then: Option<Then>) {
    halves.sort_by_key(|half| half.shared.store_no);
    let mut old = Vec::new();
    let mut locked: Vec<_> = halves
        .iter()
        .map(|half| {
            let layers = half.shared.layers.write();
            layers.unwrap_or_else(PoisonError::into_inner)
        })
        .collect();
    for (half, layers) in halves.iter().zip(&mut locked) {
        if let Some(handover) = &half.handover {
            half.hand_over(handover, Arc::make_mut(layers), &mut old);
        }
        half.show(&mut old);
    }
    if let Some(then) = then {
        then();
    }
    drop(locked);
    // The slots of the old values are free from here on, unless someone still reads them.
    if !old.is_empty() {
        drop(old);
        for half in &halves {
            half.shared.freed.store(true, Ordering::Relaxed);
        }
    }
}

impl Half {
    /// Lets readers see the changes, and collects the large values that they replace.
    fn show(&self, old: &mut Vec<Arc<Large>>) {
        let shared = &self.shared;
        let values = shared.large.write();
        let mut values = values.unwrap_or_else(PoisonError::into_inner);
        let mut extra = lock(&self.recent.extra);
        for (id, hash, new) in &self.large {
            let info = new.as_ref().map(|large| (*hash, large.info()));
            let before = values.set(*id, *hash, new.clone());
            if info.is_some() || before.is_some() {
                extra.large.insert(*id, info);
            }
            old.extend(before);
        }
        // Whoever finds that a value was replaced can see the commit that did it.
        shared.visible.store(self.number.0, Ordering::Release);
    }

    /// Changes which keys the store has. Nobody reads meanwhile.
    fn hand_over(&self, handover: &Handover, layers: &mut Layers, old: &mut Vec<Arc<Large>>) {
        let values = self.shared.large.write();
        let mut values = values.unwrap_or_else(PoisonError::into_inner);
        let mut extra = lock(&self.recent.extra);
        let step = match handover {
            Handover::Give(range) => {
                for (id, hash) in values.in_range(*range) {
                    old.extend(values.set(id, hash, None));
                    extra.large.insert(id, None);
                }
                Move::Gave(*range, self.number)
            }
            Handover::Take(taken) => {
                for (id, hash, large) in &taken.large {
                    let before = values.set(*id, *hash, Some(Arc::clone(large)));
                    assert!(before.is_none(), "the store had none of these keys");
                    extra.large.insert(*id, Some((*hash, large.info())));
                }
                if let Some(part) = taken_part(taken, self.number) {
                    layers.tables.taken.push(part.clone());
                    extra.taken.push(part);
                }
                Move::Took(taken.range)
            }
        };
        step.apply(Arc::make_mut(&mut layers.territory));
        extra.moves.push(step);
    }
}

/// It has nothing that the store ever gave away, or the store could not have taken it.
fn taken_part(taken: &Taken, number: CommitNo) -> Option<Part> {
    let table = Arc::clone(taken.table.as_ref()?);
    Some(Part {
        table,
        start: Bound::START,
        clean: number,
    })
}

/// A commit that somebody wants to be saved.
pub struct Waiting {
    pub changes: Changes,
    pub ticket: Ticket,
    /// Set if it is certain already that it will not be saved.
    pub refused: Option<Error>,
}

/// Who has to know what becomes of a commit.
pub enum Ticket {
    /// All of it is in this store.
    Own(Reply),
    /// Other stores have parts of it too.
    Part(Arc<JointPart<Half>>),
}

impl Ticket {
    /// One for each store that has a part of this joint commit, in the same order. `wake` makes
    /// the writer of each store look again at what it waits for. See [`crate::Store::wake`].
    pub fn joint(head: JointHead, wake: Vec<Wake>, reply: Reply, then: Option<Then>) -> Vec<Self> {
        let parts = Joint::start(head, wake, reply, then).into_iter();
        parts.map(Self::Part).collect()
    }
}

/// A commit that is saved, but not shown to readers yet.
struct Pending {
    /// `None` if it was not saved after all, because it is a joint commit that was given up.
    number: Option<CommitNo>,
    changes: Changes,
    ticket: Ticket,
    /// The WAL file that it is in, and where its changes go.
    file_no: u64,
    recent: Arc<Recent>,
    /// It is written down that it was given up, or it will be with the next group.
    is_noted: bool,
}

/// An open store. Exactly one thread owns it and makes the commits.
pub struct Store {
    shared: Arc<Shared>,
    /// Where new changes go. The layers have it too.
    recent: Arc<Recent>,
    /// How large its memory table may get.
    memory_limit: usize,
    wal: Wal,
    /// The last commit that is saved.
    last_commit: CommitNo,
    /// The last commit in the WAL file before this one.
    last_before: CommitNo,
    /// What is saved, but not shown to readers yet, in order.
    pending: VecDeque<Pending>,
    /// What has to be written down about joint commits with the next group.
    note: Option<Settled>,
    /// Those in the note that were given up.
    unnoted: Vec<Arc<JointPart<Half>>>,
    // Unlocks when everything else is gone.
    _lock: Lock,
}

impl Store {
    pub const fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Which keys the store has.
    pub fn territory(&self) -> Arc<Territory> {
        self.shared.territory()
    }

    pub fn hasher(&self) -> &KeyHasher {
        &self.shared.hasher
    }

    /// The last commit that is saved. Readers may not see it yet.
    pub const fn last_saved(&self) -> CommitNo {
        self.last_commit
    }

    /// Whether a full memory table has to be saved before the next commit.
    pub fn must_wait(&self) -> bool {
        self.memory_is_full() && self.shared.now().0.full.len() >= MOST_WAITING
    }

    /// Whether that also has to wait for other stores, because the table has joint commits
    /// that are not settled.
    pub fn must_wait_for_others(&self) -> bool {
        if !self.memory_is_full() {
            return false;
        }
        // Both have to be true at the same moment. Another thread may save the table right now,
        // and after that, nobody wakes this one.
        let full = &self.shared.now().0.full;
        full.len() >= MOST_WAITING && !full[0].is_complete()
    }

    fn memory_is_full(&self) -> bool {
        // The WAL is usually smaller, but the slots of large values are listed only there.
        let size = self
            .recent
            .memory
            .memory()
            .max(usize::try_from(self.wal.size()).unwrap_or(0));
        size >= self.memory_limit && !self.recent_is_empty()
    }

    fn recent_is_empty(&self) -> bool {
        self.last_commit == self.last_before
    }

    /// Whether there are commits that readers do not see yet.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether something about joint commits should be written down soon.
    pub const fn has_note(&self) -> bool {
        self.note.is_some()
    }

    /// Saves these commits with one flush. Everybody gets an answer as soon as it is known
    /// what becomes of their commit.
    ///
    /// Together they must fit in one group. See `format::MAX_ENTRIES`. Large values have to
    /// be on the disk already.
    pub fn save(&mut self, group: Vec<Waiting>) {
        // Joint commits that are not saved stay in their place. See `Store::skip`.
        let mut admitted: Vec<(Waiting, bool)> = Vec::with_capacity(group.len());
        for mut waiting in group {
            let refused = waiting.refused.take().or_else(|| {
                let before = admitted.iter().map(|(before, _)| &before.changes);
                let can_have = self.can_have(&waiting.changes, before);
                let wrong = || Error::Invalid("the keys do not belong to this store");
                (!can_have).then(wrong)
            });
            match (refused, &waiting.ticket) {
                (Some(error), Ticket::Own(_)) => self.refuse_one(waiting, &error),
                (Some(error), Ticket::Part(part)) => {
                    part.failed(error);
                    self.note_skipped(&Arc::clone(part));
                    admitted.push((waiting, false));
                }
                // There is no point in saving a part if another one is missing.
                (None, Ticket::Part(part)) if part.verdict() == Verdict::GivenUp => {
                    self.note_skipped(&Arc::clone(part));
                    admitted.push((waiting, false));
                }
                (None, _) => admitted.push((waiting, true)),
            }
        }
        let has_any = admitted.iter().any(|(_, is_saved)| *is_saved);
        let result = if has_any {
            self.write(&admitted)
        } else {
            Ok(())
        };
        for (waiting, is_saved) in admitted {
            if !is_saved {
                self.skip(waiting);
                continue;
            }
            if let Err(error) = &result {
                self.refuse_one(waiting, error);
                continue;
            }
            self.last_commit.0 += 1;
            if let Ticket::Part(part) = &waiting.ticket {
                part.saved();
            }
            let pending = self.pending(Some(self.last_commit), waiting);
            self.pending.push_back(pending);
        }
        self.settle();
    }

    /// Writes those that are to be saved to the WAL.
    fn write(&mut self, group: &[(Waiting, bool)]) -> Result<(), Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        if self.memory_is_full() {
            assert!(!self.must_wait(), "a full table has to be saved first");
            self.start_memory_table()?;
        }
        let first = self.last_commit.0 + 1;
        let commits = group.iter().filter(|(_, is_saved)| *is_saved);
        let commits = (first..).map(CommitNo).zip(commits);
        let commits = commits.map(|(number, (waiting, _))| {
            let joint = match &waiting.ticket {
                Ticket::Own(_) => None,
                Ticket::Part(part) => Some(part.head()),
            };
            (number, joint, &waiting.changes)
        });
        let size = self.wal.size();
        let result = self.wal.save(self.note.as_ref(), commits);
        self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size() - size);
        self.note_is_saved();
        Ok(())
    }

    /// Checks whether these keys belong to this store, or can be given away or taken. The
    /// database makes sure of it, but if it was ever wrong, data would be lost.
    fn can_have<'a>(
        &'a self,
        changes: &Changes,
        before: impl Iterator<Item = &'a Changes>,
    ) -> bool {
        let territory = self.shared.territory();
        let pending = self.pending.iter().map(|pending| &pending.changes);
        let is_moving = pending.chain(before).find_map(Changes::handover);
        if let Some(handover) = changes.handover() {
            // One after another.
            return is_moving.is_none()
                && match handover {
                    Handover::Give(range) => territory.can_give(*range).is_ok(),
                    Handover::Take(taken) => territory.can_take(taken.range).is_ok(),
                };
        }
        if is_moving.is_none() && territory.own.covers(HashRange::ALL) {
            return true;
        }
        let gone = match is_moving {
            Some(Handover::Give(range)) => Some(*range),
            _ => None,
        };
        let mut hashes = changes.iter().map(|(key, _)| self.shared.hasher.hash(key));
        hashes.all(|hash| {
            territory.own.contains(hash) && gone.is_none_or(|gone| !gone.contains(hash))
        })
    }

    /// Tells everybody that their commit was not saved.
    pub fn refuse(&mut self, group: Vec<Waiting>, error: &Error) {
        for waiting in group {
            self.refuse_one(waiting, error);
        }
        self.settle();
    }

    fn refuse_one(&mut self, waiting: Waiting, error: &Error) {
        match waiting.ticket {
            Ticket::Own(reply) => {
                // The caller may have stopped waiting.
                let _ = reply.send(Err(error.clone()));
            }
            Ticket::Part(ref part) => {
                part.failed(error.clone());
                self.note_skipped(&Arc::clone(part));
                self.skip(waiting);
            }
        }
    }

    /// Remembers to write down that this part will never be there. Otherwise it would later
    /// look as if it had been settled like those before and after it. That is why it has to
    /// be written at the latest together with the next part.
    fn note_skipped(&mut self, part: &Arc<JointPart<Half>>) {
        let note = self.note.get_or_insert_default();
        note.given_up.push(part.number());
        self.unnoted.push(Arc::clone(part));
    }

    /// Keeps the place of a part that is not saved in the order of all others.
    fn skip(&mut self, waiting: Waiting) {
        let mut pending = self.pending(None, waiting);
        pending.is_noted = true;
        self.pending.push_back(pending);
    }

    fn pending(&self, number: Option<CommitNo>, waiting: Waiting) -> Pending {
        Pending {
            number,
            changes: waiting.changes,
            ticket: waiting.ticket,
            file_no: self.wal.file_no(),
            recent: Arc::clone(&self.recent),
            is_noted: false,
        }
    }

    /// Stops the whole store together with the WAL. The WAL may already say that new large
    /// values are in use, so nobody else may get their slots.
    fn check_wal<T>(&self, result: Result<T, SaveError>) -> Result<T, Error> {
        if self.wal.is_stopped() {
            self.shared.stop();
        }
        result.map_err(Error::from)
    }

    /// Shows readers everything that is settled by now, and answers those who wait for it.
    /// Another store may have settled something since.
    pub fn settle(&mut self) {
        self.give_up_together();
        while let Some(first) = self.pending.front() {
            let is_done = match &first.ticket {
                Ticket::Own(_) => self.show_own(),
                Ticket::Part(part) => match part.verdict() {
                    Verdict::Open => false,
                    Verdict::GivenUp => self.drop_part(),
                    Verdict::Counts => self.show_part(),
                    Verdict::InDoubt => self.doubt_part(),
                },
            };
            if !is_done {
                break;
            }
        }
        // Whatever belongs to a full table comes before everything that is newer.
        let next = self.pending.front().map(|pending| pending.file_no);
        for full in &self.shared.now().0.full {
            if next.is_none_or(|next| next > full.file_no) {
                full.is_complete.store(true, Ordering::Release);
            }
        }
    }

    /// Writes down that commits are given up, if that has to be certain before anybody is
    /// told. See [`JointPart::has_to_give_up`].
    fn give_up_together(&mut self) {
        let mut given_up = Vec::new();
        for (at, pending) in self.pending.iter().enumerate() {
            if let Ticket::Part(part) = &pending.ticket
                && part.has_to_give_up()
            {
                given_up.push((at, part.number()));
            }
        }
        if given_up.is_empty() {
            return;
        }
        let mut note = self.note.clone().unwrap_or_default();
        let numbers = given_up.iter().map(|(_, number)| *number);
        note.given_up.extend(numbers);
        let is_saved = !self.shared.is_stopped() && {
            let size = self.wal.size();
            let result = self.wal.save(Some(&note), []);
            self.shared.space.wal_grew(self.wal.size() - size);
            self.check_wal(result).is_ok()
        };
        if is_saved {
            self.note_is_saved();
        }
        for (at, _) in given_up {
            let pending = &mut self.pending[at];
            pending.is_noted = is_saved;
            let Ticket::Part(part) = &pending.ticket else {
                unreachable!("only joint commits can be given up");
            };
            if is_saved {
                part.noted();
                part.gave_up();
            } else {
                part.could_not_give_up();
            }
        }
    }

    /// Shows the commits at the front that are only in this store.
    fn show_own(&mut self) -> bool {
        let recent = Arc::clone(&self.pending[0].recent);
        let is_next = |pending: &Pending| {
            matches!(pending.ticket, Ticket::Own(_)) && Arc::ptr_eq(&pending.recent, &recent)
        };
        let count = self.pending.iter().take_while(|next| is_next(next)).count();
        let group: Vec<_> = self.pending.drain(..count).collect();
        let mut old = Vec::new();
        self.half(&group).show(&mut old);
        if !old.is_empty() {
            drop(old);
            self.shared.freed.store(true, Ordering::Relaxed);
        }
        for pending in group {
            if let Ticket::Own(reply) = pending.ticket {
                let _ = reply.send(Ok(()));
            }
        }
        true
    }

    /// Adds these changes to the memory table. Readers do not see them yet.
    fn half(&self, group: &[Pending]) -> Half {
        let last = group.last().expect("there is at least one");
        let hasher = &self.shared.hasher;
        for pending in group {
            let changes = pending.changes.iter();
            let changes =
                changes.map(|(key, change)| (hasher.hash(key), key.into(), change.stored()));
            let number = pending.number.expect("it is saved");
            pending.recent.memory.add(number, changes);
        }
        let changes = || group.iter().map(|pending| &pending.changes);
        let new = |change: &KeyChange| match change {
            KeyChange::SetLarge(_, large) => Some(Arc::clone(large)),
            KeyChange::Set(_) | KeyChange::Delete => None,
        };
        let large = if changes().any(Changes::has_uploaded) || self.shared.large_values() > 0 {
            let changes = changes().flat_map(Changes::iter);
            let changes =
                changes.map(|(key, change)| (hasher.id(key), hasher.hash(key), new(change)));
            changes.collect()
        } else {
            // Then there is nothing to replace either.
            Vec::new()
        };
        self.certain_again(group);
        Half {
            shared: Arc::clone(&self.shared),
            number: last.number.expect("it is saved"),
            recent: Arc::clone(&last.recent),
            large,
            handover: last.changes.handover().cloned(),
        }
    }

    /// Whatever was in doubt about these keys no longer matters.
    fn certain_again(&self, group: &[Pending]) {
        if self.shared.now().0.doubt.is_empty() {
            return;
        }
        let keys = group.iter().flat_map(|pending| pending.changes.iter());
        let keys: Vec<_> = keys.map(|(key, _)| self.shared.hasher.id(key)).collect();
        self.shared.change_layers(|layers| {
            let doubt = Arc::make_mut(&mut layers.doubt);
            for key in &keys {
                doubt.keys.remove(key);
            }
        });
    }

    /// The first pending commit counts. It is shown once all of its stores got this far.
    fn show_part(&mut self) -> bool {
        let first = &self.pending[0];
        let Ticket::Part(part) = &first.ticket else {
            unreachable!("only joint commits get here");
        };
        if !part.has_arrived() {
            part.arrive(self.half(std::slice::from_ref(first)));
        }
        if !part.is_visible() {
            return false;
        }
        let number = part.number();
        self.end_part(number, None);
        true
    }

    /// The first pending commit was given up.
    fn drop_part(&mut self) -> bool {
        let first = self.pending.front().expect("there is one");
        let is_noted = first.is_noted;
        if let Some(number) = first.number {
            // It keeps its number, but has no changes.
            self.shared.visible.store(number.0, Ordering::Release);
        }
        let Ticket::Part(part) = &first.ticket else {
            unreachable!("only joint commits get here");
        };
        self.end_part(part.number(), Some(is_noted));
        true
    }

    /// Removes the first pending commit, and remembers how it ended. `given_up` says
    /// whether that is written down already.
    fn end_part(&mut self, number: JointNo, given_up: Option<bool>) {
        let first = self.pending.pop_front().expect("there is one");
        let mut extra = lock(&first.recent.extra);
        extra.settle(number);
        let note = self.note.get_or_insert_default();
        note.up_to = number;
        if let Some(is_noted) = given_up
            && let Ticket::Part(part) = first.ticket
        {
            extra.given_up.push((number, Some(Arc::clone(&part))));
            if !is_noted {
                note.given_up.push(number);
                self.unnoted.push(part);
            }
        }
    }

    /// Nobody can tell whether the first pending commit counts. Its keys cannot be read any
    /// more, and the store has stopped.
    fn doubt_part(&mut self) -> bool {
        self.shared.stop();
        let first = self.pending.pop_front().expect("there is one");
        self.shared.change_layers(|layers| {
            let doubt = Arc::make_mut(&mut layers.doubt);
            doubt.add(&first.changes, &self.shared.hasher);
        });
        if let Some(number) = first.number {
            self.shared.visible.store(number.0, Ordering::Release);
        }
        true
    }

    /// Writes down what is known about joint commits. It is also done with every group.
    pub fn save_note(&mut self) -> Result<(), Error> {
        if self.note.is_none() || self.shared.is_stopped() {
            return Ok(());
        }
        let size = self.wal.size();
        let result = self.wal.save(self.note.as_ref(), []);
        self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size() - size);
        self.note_is_saved();
        Ok(())
    }

    fn note_is_saved(&mut self) {
        self.note = None;
        for part in self.unnoted.drain(..) {
            part.noted();
        }
    }

    /// Makes the memory table count as full, so that it is saved. It does nothing if there
    /// are no commits in it.
    pub fn save_early(&mut self) -> Result<(), Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        if !self.recent_is_empty() {
            self.start_memory_table()?;
            self.settle();
        }
        Ok(())
    }

    /// Starts a new memory table and a new WAL file. They always go together, so a WAL
    /// file can be deleted once its memory table is saved.
    fn start_memory_table(&mut self) -> Result<(), Error> {
        let (file_no, wal_size) = (self.wal.file_no(), self.wal.size());
        let result = self.wal.start_file();
        let next_wal = self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size());
        let recent = Arc::new(Recent::default());
        let next = self.pending.front().map(|pending| pending.file_no);
        let full = FullTable {
            recent: std::mem::replace(&mut self.recent, Arc::clone(&recent)),
            file_no,
            last_commit: self.last_commit,
            next_wal,
            wal_size,
            is_complete: AtomicBool::new(next.is_none_or(|next| next > file_no)),
        };
        self.last_before = self.last_commit;
        self.shared.change_layers(|layers| {
            layers.recent = recent;
            layers.full.push(Arc::new(full));
        });
        Ok(())
    }

    /// Whether every commit is refused until the store is opened again.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_stopped(&self) -> bool {
        assert!(self.shared.is_stopped() || !self.wal.is_stopped());
        self.shared.is_stopped()
    }
}
