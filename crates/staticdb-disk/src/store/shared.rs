//! What all threads of a store use: reading, writing large values, saving memory tables and
//! merging.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread;

use crate::cache::{Cache, Moment};
use crate::changes::Changes;
use crate::clearing::{Clearing, Marks, Questions};
use crate::compaction::{Borders, Failure, Goal, Limits, Step};
use crate::handover::{Copied, Handover, Note};
use crate::large::{LargeId, LargeValues};
use crate::levels::{Part, Tables};
use crate::manifest::{Change, MANIFEST, Manifest};
use crate::memtable::Memtable;
use crate::space::{Fill, Space};
use crate::stored::{MOST_SMALL, Stored};
use crate::table::{Builder, Entry, Heads, Table, UnflushedTable};
use crate::{compaction, wal};
use staticdb_files::{
    Disk, Flushed, OwnerId, PageFile, Pages, Place, Room, SaveError, Unflushed, WriteError,
    Writing, room_for,
};
use staticdb_joint::{JointNo, JointPart};
use staticdb_types::{
    Bound, ClearingNo, CommitNo, DataType, Error, HashedKey, Key, KeyHash, KeyHasher, KeyId,
    MoveNo, Object, Territory, Version,
};

use super::commits::Half;
use super::layers::{CHECKED, FullTable, Layers, Listed};

/// With more new tables than this, commits are slowed down, so that merging can keep up.
pub(super) const MANY_NEW_TABLES: usize = 8;

/// With this many new tables, full memory tables wait until some are merged.
pub(super) const MOST_NEW_TABLES: usize = 20;

/// Of this many steps of merging, one is for reading a table and one for writing one again without
/// what was given away, even if there is enough to merge.
const TURNS: u32 = 8;
const TURN_TO_CLEAR: u32 = 3;
const TURN_TO_CLEAN: u32 = 7;

/// What [`Shared::merge_tables`] has done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    /// There is nothing to do.
    Nothing,
    Step,
    /// There was nothing to merge, so it has read a table to see whether all of it is needed. That
    /// can wait if others need the disk.
    Cleared,
}

/// The part of a store that all of its threads use.
pub struct Shared {
    pub(super) store_no: u32,
    pub(super) disk: Arc<dyn Disk>,
    pub(super) hasher: KeyHasher,
    /// It is replaced as a whole, so a read that has started keeps what it needs. Whoever
    /// locks those of several stores starts with the lowest store number.
    pub(super) layers: RwLock<Arc<Layers>>,
    /// The last commit that readers may see. It is raised only after all of its
    /// changes are in memory, so nobody sees half a commit.
    pub(super) visible: AtomicU64,
    pub(super) pages: Pages,
    /// What reads found in the sorted tables, and what came there from memory. The layers always
    /// come first: which keys the store has, and then the memory tables.
    pub(super) cache: Cache,
    pub(super) heads: Heads,
    pub(super) manifest: Mutex<Manifest>,
    /// The current large value of every key that has one. It changes together with
    /// `visible`.
    pub(super) large: RwLock<LargeValues>,
    /// Complete copies of partitions from other stores that are not in use yet. Reading and merging
    /// know nothing about them, so if one is dropped, its room is free right away.
    pub(super) copies: Mutex<BTreeMap<MoveNo, Arc<Copied>>>,
    pub(super) most_small: usize,
    pub(super) most_unflushed: u64,
    pub(super) space: Space,
    /// Held while an upload checks for room and takes it. Otherwise several could take the
    /// same room, and there would be too little left for merging.
    pub(super) admission: Mutex<()>,
    /// Held while a memory table is saved, so that the manifest is free until the end of it.
    pub(super) saving: Mutex<()>,
    /// What the manifest says. It only changes while the manifest is locked.
    pub(super) listed: Mutex<Listed>,
    /// The same for merging tables. It counts the steps, see [`Shared::merge_tables`].
    pub(super) merging: Mutex<u32>,
    pub(super) limits: Limits,
    /// Whether tables that are partly dead are written again without the dead data.
    pub(super) cleaning: AtomicBool,
    /// What is still needed. Only the thread that makes the commits changes it.
    pub(super) clearing: RwLock<Arc<Clearing>>,
    /// A flush of the page file or manifest failed, so nothing more may be written.
    pub(super) stopped: AtomicBool,
    /// The store is being closed, so nothing long may start.
    pub(super) closing: AtomicBool,
    /// A commit has freed the slots of large values.
    pub(super) freed: AtomicBool,
}

/// The value of a key.
#[derive(Debug, Clone)]
pub enum Value {
    Small(Object),
    Large(DataType, Arc<Place>),
}

/// What a store has for a key.
#[derive(Debug, Clone)]
pub enum Found<T = (Value, Version)> {
    Here(Option<T>),
    /// The key belongs to another store.
    Elsewhere,
}

impl<T> Found<(T, Version)> {
    pub fn without_version(self) -> Found<T> {
        match self {
            Self::Here(found) => Found::Here(found.map(|(value, _)| value)),
            Self::Elsewhere => Found::Elsewhere,
        }
    }
}

/// What a store can say about a key without using the disk.
pub enum Answer<T = (Value, Version)> {
    Known(Found<T>),
    OnDisk(Search),
}

/// A read that needs the disk. It holds on to the tables that it has to look at.
pub struct Search {
    pub(super) key: Key,
    pub(super) hash: KeyHash,
    pub(super) whole: u64,
    pub(super) view: View,
}

/// What a read can see. It stays the same whatever happens meanwhile.
#[derive(Clone)]
pub(super) struct View {
    /// It is from before the layers were taken. See [`crate::cache`].
    pub(super) moment: Moment,
    pub(super) layers: Arc<Layers>,
    /// The last commit that counts. All commits up to it are in these layers.
    pub(super) limit: CommitNo,
}

impl Shared {
    /// The layers and the last commit in them that readers may see.
    pub(super) fn now(&self) -> (Arc<Layers>, CommitNo) {
        // New layers are only started while this is not locked. So all commits up to the
        // last visible one are in the layers that are taken here.
        let layers = self.layers.read().unwrap_or_else(PoisonError::into_inner);
        (Arc::clone(&layers), self.last_commit())
    }

    /// What a read that starts now can see.
    pub(super) fn view(&self) -> View {
        // If a memory table leaves the layers in between, the read must not count as a later one.
        let moment = self.cache.now();
        let (layers, limit) = self.now();
        View {
            moment,
            layers,
            limit,
        }
    }

    /// The layers, and what the manifest says about ranges. Both change together when a memory
    /// table is saved. If they were read one after the other, a table that has just come from
    /// another store could be here without its range, and all of it would look dead.
    pub(super) fn listed_now(&self) -> (Arc<Layers>, Borders) {
        let layers = self.layers.read().unwrap_or_else(PoisonError::into_inner);
        let listed = lock(&self.listed);
        let borders = Borders {
            territory: Arc::clone(&listed.territory),
            last_commit: listed.last_commit,
            is_cleaning: self.cleaning.load(Ordering::Relaxed),
            clearing: self.clearing(),
        };
        (Arc::clone(&layers), borders)
    }

    pub(super) fn change_layers(&self, change: impl FnOnce(&mut Layers)) {
        let mut layers = self.layers.write().unwrap_or_else(PoisonError::into_inner);
        change(Arc::make_mut(&mut layers));
    }

    pub fn last_commit(&self) -> CommitNo {
        CommitNo(self.visible.load(Ordering::Acquire))
    }

    /// The current value of a key.
    pub fn get(&self, key: &[u8]) -> Result<Answer, Error> {
        self.get_after(key, None)
    }

    /// Finishes a read that needs the disk.
    pub fn search(&self, search: &Search, file: &mut PageFile) -> Result<Found, Error> {
        let stored = self.find(search, file)?;
        if let Some(value) = self.resolve(&search.key, stored) {
            return Ok(Found::Here(value));
        }
        match self.get_after(&search.key, Some(search.view.limit))? {
            Answer::Known(found) => Ok(found),
            Answer::OnDisk(again) => self.search(&again, file),
        }
    }

    /// Looks for a key again if its large value was replaced after this commit.
    pub(super) fn get_after(
        &self,
        key: &[u8],
        mut last: Option<CommitNo>,
    ) -> Result<Answer, Error> {
        loop {
            let view = self.view();
            if last == Some(view.limit) {
                if !self.clearing().is_needed(key) {
                    // The read began before that, and the value is gone already.
                    return Ok(Answer::Known(Found::Here(None)));
                }
                let problem = "a large value is not listed";
                return Err(Error::damaged(MANIFEST, 0, problem));
            }
            last = Some(view.limit);
            match self.look(key, view)? {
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
    pub(super) fn resolve(
        &self,
        key: &[u8],
        stored: Option<(Stored, Version)>,
    ) -> Option<Option<(Value, Version)>> {
        let Some((stored, version)) = stored else {
            return Some(None);
        };
        let value = match stored {
            Stored::Small(object) => Value::Small(object),
            Stored::Large(pointer) => {
                let id = self.hasher.id(key);
                let values = self.large.read().unwrap_or_else(PoisonError::into_inner);
                Value::Large(pointer.data_type, values.get(id, pointer.owner)?)
            }
        };
        Some(Some((value, version)))
    }

    /// Looks for a key without using the disk.
    pub(super) fn look(&self, key: &[u8], view: View) -> Result<Answer<(Stored, Version)>, Error> {
        let key = self.hasher.with_hashes(key);
        let layers = &view.layers;
        let doubt = &layers.doubt;
        if !doubt.is_empty()
            && (doubt.ranges.contains(key.hash) || doubt.keys.contains(&self.hasher.id(key.key)))
        {
            return Err(Error::Unavailable);
        }
        if !layers.territory.own.contains(key.hash) {
            return Ok(Answer::Known(Found::Elsewhere));
        }
        if let Some(stored) = layers.in_memory(key.hash, key.key, view.limit) {
            return Ok(Answer::Known(Found::Here(stored)));
        }
        if let Some(found) = self.cache.get(&key, view.limit) {
            return Ok(Answer::Known(Found::Here(Some(found))));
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
            view,
        }))
    }

    /// Reads what [`Shared::look`] did not find in memory, and keeps it there.
    pub(super) fn find(
        &self,
        search: &Search,
        file: &mut PageFile,
    ) -> Result<Option<(Stored, Version)>, Error> {
        let key = HashedKey {
            key: &search.key,
            hash: search.hash,
            whole: search.whole,
        };
        let view = &search.view;
        for table in view.layers.tables.with_key(&key) {
            if let Some(found) = table.get(&key, &self.heads, file)? {
                if found.commit_no > view.limit {
                    let problem = "a table has a commit that does not exist yet";
                    return Err(Error::damaged(MANIFEST, 0, problem));
                }
                if let Some(stored) = &found.stored {
                    let since = view.moment;
                    self.cache.keep(&key, found.commit_no, stored, since);
                }
                let version = Version(found.commit_no);
                return Ok(found.stored.map(|stored| (stored, version)));
            }
        }
        Ok(None)
    }

    /// The disk, for files that do not belong to this crate.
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

    /// What to note so that the copy with this number belongs to the store.
    pub fn owning(&self, number: MoveNo) -> Result<Handover, Error> {
        let territory = self.territory();
        let copy = territory.copy(number).map_err(Error::Invalid)?;
        Ok(Handover::Note(Note::Owns(number, copy.last_commit)))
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
    pub(super) fn is_tight(&self) -> bool {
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

    pub(super) fn limit_pages(&self, is_lowered: bool) {
        self.pages.set_limit(if is_lowered {
            let used = self.pages.sizes().1;
            self.space.most_pages_after_lowering(used)
        } else {
            self.space.most_pages()
        });
    }

    /// Notes how much is free on the disk, because other programs can use it too.
    pub(super) fn check_disk(&self) {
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

    /// Whether commits have freed large values since this was called last.
    pub fn has_freed_space(&self) -> bool {
        self.freed.swap(false, Ordering::Relaxed)
    }

    /// The large value of this key, unless it was replaced since.
    pub fn large_value(&self, key: KeyId, owner: OwnerId) -> Option<Arc<Place>> {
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

    /// Whether this place is on the disk of this store.
    pub fn has(&self, place: &Place) -> bool {
        self.pages.has(place)
    }

    /// Starts to write a large value. If its size is known, all of its space is taken now.
    pub fn start_upload(&self, size: Option<u64>) -> Result<Writing, Error> {
        if self.is_stopped() {
            return Err(Error::Unavailable);
        }
        self.check_disk();
        let mut writing = self.pages.start();
        self.reserve(&mut writing, size.map_or(Room::AtLeast(1), Room::For))?;
        Ok(writing)
    }

    /// Takes the room for a part of a large value, if the store is not too full for it.
    fn reserve(&self, writing: &mut Writing, room: Room) -> Result<(), Error> {
        if self.pages.missing(writing, room) > 0 {
            let _one_at_a_time = lock(&self.admission);
            self.check_room(self.pages.missing(writing, room))?;
            let result = self.pages.reserve(writing, room);
            result.map_err(|error| self.not_written(error))?;
        }
        Ok(())
    }

    /// Writes the next part of a large value.
    pub fn write_upload(
        &self,
        upload: &mut Writing,
        file: &mut PageFile,
        bytes: &[u8],
    ) -> Result<(), Error> {
        self.reserve(upload, Room::AtLeast(bytes.len() as u64))?;
        file.write(upload, bytes)
            .map_err(|error| self.not_written(error))
    }

    pub(super) fn check_room(&self, bytes: u64) -> Result<(), Error> {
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
    ) -> Result<Vec<(Key, Unflushed)>, Error> {
        let write = |(key, bytes): (&[u8], &[u8])| {
            let mut upload = self.start_upload(Some(bytes.len() as u64))?;
            for part in bytes.chunks(MOST_SMALL) {
                self.write_upload(&mut upload, file, part)?;
            }
            Ok((key.into(), upload.finish()))
        };
        changes.large(self.most_small).map(write).collect()
    }

    pub const fn most_small(&self) -> usize {
        self.most_small
    }

    /// After how many bytes an upload starts a flush.
    pub const fn most_unflushed(&self) -> u64 {
        self.most_unflushed
    }

    /// Makes sure that everything written to the page file so far stays there.
    pub fn flush(&self) -> Result<Flushed, Error> {
        if self.is_stopped() {
            return Err(Error::Unavailable);
        }
        let result = self.pages.flush();
        result.map_err(|error| Error::NotSaved(Arc::new(self.write_failed(error))))
    }

    /// Whether the background threads have nothing left to do.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_idle(&self) -> bool {
        let (layers, borders) = self.listed_now();
        !self.has_full_table()
            && self.pick(&layers.tables, &borders, self.goal()).is_none()
            && !forget(&mut borders.territory.as_ref().clone(), &layers.tables)
            && super::clearing::next_to_clear(&layers.tables, &borders.clearing, false).is_none()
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

    /// How many objects are in the cache.
    #[cfg(any(test, feature = "testing"))]
    pub fn cached_objects(&self) -> usize {
        self.cache.objects().len()
    }

    /// How many slots are in use without belonging to a table, to the large value of a key or to a
    /// copy from another store.
    #[cfg(any(test, feature = "testing"))]
    pub fn unknown_slots(&self) -> u64 {
        use staticdb_files::testing::{slots_for, slots_in_use};
        let tables = &self.now().0.tables;
        let parts = tables.levels.iter().flatten().chain(&tables.new);
        let parts = parts.chain(&tables.taken);
        let tables = parts.map(|part| part.table.place().size());
        let values = self.large.read().unwrap();
        let sizes = tables.chain(values.iter().map(|value| value.size()));
        let copies = lock(&self.copies);
        let copies = copies.values().flat_map(|copy| copy.places());
        let sizes = sizes.chain(copies.map(Place::size));
        slots_in_use(&self.pages) - sizes.map(slots_for).sum::<u64>()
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

    pub(super) fn next_full_table(&self) -> Option<Arc<FullTable>> {
        let first = self.now().0.full.first().cloned();
        first.filter(|full| full.is_complete())
    }

    /// Whether nothing more is written until the store is opened again.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Refuses everything from now on that would change the disk.
    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.pages.close();
    }

    /// Makes long work end early, because the store is being closed.
    pub fn close(&self) {
        self.closing.store(true, Ordering::Release);
    }

    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    pub(super) fn check_running(&self) -> io::Result<()> {
        match self.is_stopped() {
            true => Err(io::Error::other("an earlier flush failed")),
            false => Ok(()),
        }
    }

    pub(super) fn write_failed(&self, error: WriteError) -> io::Error {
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
        let memory = &full.recent.memory;
        // Everything is asked for, whatever its mark says.
        let clearing = self.clearing();
        let questions = clearing.ask(ClearingNo(0));
        let mut unneeded = Vec::new();
        // Both take long, and commits may be waiting. If something fails after this, the memory
        // table stays, and has the same as the cache.
        let table = thread::scope(|scope| {
            if !self.cache.is_off() {
                scope.spawn(|| self.cache_table(memory));
            }
            self.build(
                memory,
                CommitNo(last_saved.0 + 1),
                &questions,
                &mut unneeded,
            )
        });
        let table = table.map_err(|error| self.write_failed(error))?;
        // The store had nothing left from ranges that it gave away before these commits.
        let table = table.map(|table| Part {
            table: Arc::new(table),
            start: Bound::START,
            clean: last_saved,
            marks: Marks::cleared(questions.cleared()),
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
        // Before this, the key can have had another one that is in the manifest.
        changes.extend(
            unneeded
                .iter()
                .map(|(key, _)| Change::LargeValue(*key, None)),
        );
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
        let copies = extra.copies.iter();
        changes.extend(copies.map(|(number, copy)| Change::Copy(*number, copy.clone())));
        if !extra.moves.is_empty() {
            for step in &extra.moves {
                step.apply(&mut territory).expect(CHECKED);
            }
            changes.push(Change::Territory(territory.clone()));
        }

        let mut freed = Vec::with_capacity(unneeded.len());
        self.record_in(manifest, &changes, |layers, listed| {
            self.take_large(&unneeded, &mut freed);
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
        drop(freed);
        // What cannot be deleted now is deleted later, or when the store is opened again.
        let _ = wal::delete_before(&*self.disk, full.next_wal);
        self.space.wal_shrank(full.wal_size);
        self.check_disk();
        Ok(())
    }

    /// Gives `None` if there are no changes to keys that are needed. The large values of the others
    /// are added to `unneeded`.
    pub(super) fn build(
        &self,
        memory: &Memtable,
        first_commit: CommitNo,
        questions: &Questions<'_>,
        unneeded: &mut Vec<LargeId>,
    ) -> Result<Option<Table>, WriteError> {
        let mut write = || {
            let mut builder = None;
            let mut place = [0; _];
            memory.each_newest(|key, commit_no, stored| {
                let entry = Entry::new(stored, &mut place);
                if !questions.is_needed(key) {
                    let owner = entry.large_value();
                    unneeded.extend(owner.map(|owner| (self.hasher.id(key), owner)));
                    return Ok(());
                }
                builder
                    .get_or_insert_with(|| Builder::new(&self.pages, first_commit, true))
                    .add(&self.hasher.with_hashes(key), commit_no, entry)
            })?;
            builder.map(Builder::finish).transpose()
        };
        let table = write().map_err(WriteError::Write)?;
        let tables = UnflushedTable::flush(table.into_iter().collect(), &self.pages);
        Ok(tables?.pop())
    }

    /// Lets the objects of a memory table stay in memory when it goes. It has to be done before
    /// that. See [`crate::cache`].
    fn cache_table(&self, memory: &Memtable) {
        let cache = self.cache.change();
        let Ok(()) = memory.each_newest(|key, commit_no, stored| {
            cache.set(&self.hasher.with_hashes(key), commit_no, stored);
            Ok::<_, Infallible>(())
        });
    }

    /// Saves these changes to the manifest, and then makes them in memory as well.
    pub(super) fn record(
        &self,
        changes: &[Change],
        change: impl FnOnce(&mut Layers, &mut Listed),
    ) -> io::Result<()> {
        self.record_in(lock(&self.manifest), changes, change)
    }

    /// The same with a manifest that is locked already. It is held until the end, so both
    /// change in the same order.
    pub(super) fn record_in(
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
    pub(super) fn forget_given(&self) -> io::Result<()> {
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
        // Once a range is off the list, it can come back with other objects. So its old ones have
        // to leave the cache before that. Reads that began while the store still had the range
        // are from before this moment and keep nothing after it, and later ones find that it is
        // elsewhere. So nothing has to be done in the moment when a range is given or taken, while
        // all readers wait.
        let own = &layers.territory.own;
        let cache = self.cache.change();
        cache.retain(|key| own.contains(self.hasher.hash(key)));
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

    /// Does the next step of merging sorted tables, or reads one of them to find out what is not
    /// needed. If it fails, everything can still be read, and nothing is lost.
    ///
    /// With `everything`, it only does what is needed so that no old data from commits up to
    /// this one takes up space any more, and nothing that is not needed. It uses up to one thread for
    /// each open file.
    pub fn merge_tables(
        &self,
        files: &mut [PageFile],
        everything: Option<CommitNo>,
    ) -> io::Result<Done> {
        let mut steps = lock(&self.merging);
        *steps = (*steps + 1) % TURNS;
        let (layers, borders) = self.listed_now();
        let goal = everything.map_or_else(|| self.goal(), Goal::Everything);
        let clear = |file: &mut PageFile| {
            self.clear_next(&layers.tables, &borders, everything.is_some(), file)
        };
        // While there are always more tables to merge, these two would never have their turn. If the
        // first one fails, merging goes on. It may make the room that was missing.
        if *steps == TURN_TO_CLEAR && matches!(clear(&mut files[0]), Ok(true)) {
            return Ok(Done::Step);
        }
        // A full store has to make as much room as it can first.
        let is_turn = *steps == TURN_TO_CLEAN && goal != Goal::FreeSpace;
        let step = is_turn.then(|| compaction::step_for_dirty(&layers.tables, goal, &borders));
        let step = step.flatten();
        let step = step.or_else(|| self.pick(&layers.tables, &borders, goal));
        let Some(step) = step else {
            if clear(&mut files[0])? {
                return Ok(Done::Cleared);
            }
            // A memory table can have been saved since, or the store was just opened.
            self.forget_given()?;
            return Ok(Done::Nothing);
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
            Err(Failure::Read(Error::Damaged { .. })) => return Ok(Done::Step),
            Err(failure) => return Err(self.step_failed(failure)),
        };
        let mut changes = step.changes(&merged);
        let unneeded = self.without_large(&merged.unneeded, &mut changes);
        let mut freed = Vec::with_capacity(unneeded.len());
        self.record(&changes, |layers, _| {
            self.take_large(&unneeded, &mut freed);
            step.apply(&mut layers.tables, merged);
        })?;
        drop(freed);
        self.check_disk();
        // The step is done, whatever becomes of this. If it fails, the last round tries again.
        let _ = self.forget_given();
        Ok(Done::Step)
    }

    /// The error if tables could not be written again.
    pub(super) fn step_failed(&self, failure: Failure) -> io::Error {
        match failure {
            Failure::Read(Error::Io(error)) => io::Error::new(error.kind(), error),
            Failure::Read(error) => io::Error::other(error),
            Failure::Interrupted => io::ErrorKind::Interrupted.into(),
            Failure::Write(error) => {
                let error = self.write_failed(error);
                let is_lowered = self.pages.limit() > self.space.most_pages();
                if error.kind() == io::ErrorKind::StorageFull && is_lowered {
                    // The room that was left after the limit was lowered is used up. Without
                    // some more, nothing could ever be freed again.
                    self.limit_pages(true);
                }
                error
            }
        }
    }

    pub(super) fn pick(&self, tables: &Tables, borders: &Borders, goal: Goal) -> Option<Step> {
        compaction::pick(tables, &self.limits, goal, borders)
    }

    /// A full store has to find free space sooner.
    pub(super) fn goal(&self) -> Goal {
        if self.is_tight() {
            Goal::FreeSpace
        } else {
            Goal::Normal
        }
    }

    /// Whether the deletes in memory would free much space, and the store needs it. It is also time if
    /// there can be something in memory that is not needed. See [`Store::save_early`].
    pub fn should_save_early(&self) -> bool {
        let layers = self.now().0;
        let is_worth_it = || {
            self.is_tight()
                && compaction::is_worth_saving(&layers.tables, layers.recent.memory.deletes())
        };
        layers.full.is_empty() && (self.has_unneeded_in_memory(&layers) || is_worth_it())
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
        let needed = room_for(table as u64) + self.limits.most_room();
        let has_room = self.pages.room() >= needed;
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
pub(super) fn forget(territory: &mut Territory, tables: &Tables) -> bool {
    territory.forget(|range, commit| tables.may_have(range, commit))
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic leaves at most a table that was never listed.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
