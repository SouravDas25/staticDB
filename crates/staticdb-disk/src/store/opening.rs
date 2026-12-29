//! Opening a store: reading what it has, and getting ready for new commits.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use super::Settings;
use super::commits::Store;
use super::layers::{FullTable, Layers, Recent};
use super::shared::Shared;
use crate::cache::Cache;
use crate::clearing::{Clearing, IsNeeded};
use crate::entries::Commit;
use crate::large::{LargeChanges, LargeValues};
use crate::levels::Tables;
use crate::manifest::{MANIFEST, Manifest};
use crate::memtable::Memtable;
use crate::space::Space;
use crate::table::{Heads, Table};
use crate::wal;
use crate::wal::{Recovery, Replay, Wal, WalStart};
use staticdb_files::{Disk, Lock, Pages, Place, PlaceInfo, delete_unfinished};
use staticdb_types::{ClearingNo, CommitNo, Error, KeyHasher, KeyId, Problem};

/// Makes the files of a new store, except for its `STORE` file. That has to come last. Fails if
/// there are commits here already.
pub fn create(disk: &dyn Disk, store_no: u32) -> Result<(), Error> {
    Wal::check_unused(disk)?;
    Pages::create(disk, store_no)?;
    Manifest::create(disk, store_no)?;
    Wal::create(disk, store_no)?;
    Ok(())
}

/// A store whose files have been read, but that nobody can use yet.
pub struct Opening {
    disk: Arc<dyn Disk>,
    lock: Lock,
    store_no: u32,
    settings: Settings,
    space: Space,
    manifest: Manifest,
    pages: Pages,
    tables: Tables,
    wal: Wal,
    recovery: Recovery,
    /// The last commit that is in sorted tables.
    last_sorted: CommitNo,
    clearing: Clearing,
    state: State,
}

/// What the manifest and the WAL say together.
struct State {
    hasher: KeyHasher,
    /// The last commit that was read.
    last_commit: CommitNo,
    /// The last commit before the WAL file that is being read.
    last_before: CommitNo,
    recent: Building,
    full: Vec<(Building, FullTable)>,
    large: HashMap<KeyId, PlaceInfo>,
}

/// A memory table that is being filled.
#[derive(Default)]
struct Building {
    memory: Memtable,
    large: LargeChanges,
}

impl Opening {
    /// Reads the files. Whoever has the lock may open the store. It may take as many bytes
    /// as `limit` says, or 80% of the disk.
    pub fn read(
        disk: Arc<dyn Disk>,
        lock: Lock,
        store_no: u32,
        hash_secret: [u8; 16],
        settings: Settings,
        limit: Option<u64>,
    ) -> Result<Self, Error> {
        let limit = match limit {
            Some(limit) => limit,
            None => disk.total_space()? / 10 * 8,
        };
        let space = Space::new(limit, settings.reserve)?;

        // From here on, everything that the manifest says is certain to stay.
        let (manifest, contents) = Manifest::open(Arc::clone(&disk), store_no, settings.manifest)?;
        let pages = Pages::open(Arc::clone(&disk), store_no, settings.growth)?;
        space.set_manifest(manifest.size());
        let mut tables = Tables::default();
        for info in &contents.tables {
            tables.add(info, Table::new(info, claim(&pages, &info.place)?));
        }
        tables.sort();

        // Files that a crash left behind. They do no harm if they cannot be deleted.
        let _ = delete_unfinished(&*disk, "")
            .and_then(|()| delete_unfinished(&*disk, wal::FOLDER))
            .and_then(|()| wal::delete_before(&*disk, contents.wal_start));

        let mut state = State {
            hasher: KeyHasher::new(hash_secret),
            last_commit: contents.last_commit,
            last_before: contents.last_commit,
            recent: Building::default(),
            full: Vec::new(),
            large: contents.large,
        };
        let start = contents.wal_start;
        let (wal, recovery) =
            Wal::open(Arc::clone(&disk), store_no, start, |replay| match replay {
                Replay::File(start, size) => {
                    space.wal_grew(size);
                    state.next_file(start, size);
                    Ok(())
                }
                Replay::Commit(commit) => state.apply(commit),
            })?;
        space.wal_grew(wal.size());
        Ok(Self {
            disk,
            lock,
            store_no,
            settings,
            space,
            manifest,
            pages,
            tables,
            wal,
            recovery,
            last_sorted: contents.last_commit,
            clearing: Clearing::default(),
            state,
        })
    }

    /// Says what is still needed now. See [`Store::clear_out`]. After such a call, every later opening
    /// needs the same number or a higher one.
    #[must_use]
    pub fn clearing(mut self, number: ClearingNo, is_needed: IsNeeded) -> Self {
        self.clearing = Clearing::new(number, is_needed);
        self
    }

    pub const fn store_no(&self) -> u32 {
        self.store_no
    }

    /// Gets ready for new commits.
    pub fn finish(self) -> Result<(Store, Recovery), Error> {
        let clearing = self.clearing;
        let last_read = self.tables.all().map(|part| part.marks.read).max();
        if last_read > Some(clearing.number) {
            // Some objects would be there again, and others not.
            let problem = "the store has cleared out more than what is not needed now";
            return Err(Error::Invalid(problem));
        }
        let state = self.state;

        // Only now is it known which ones are still in use. The room of the others may
        // have been given to somebody else already.
        let mut values = LargeValues::default();
        for (key, info) in state.large {
            values.set(key, Some(Arc::new(claim(&self.pages, &info)?)));
        }
        let build = |building: Building| {
            let cleared = clearing.in_memory(&building.memory);
            Arc::new(Recent::new(building.memory, building.large, cleared))
        };
        let full = state.full.into_iter().map(|(building, table)| {
            let recent = build(building);
            Arc::new(FullTable { recent, ..table })
        });
        let full = full.collect();
        let recent = build(state.recent);

        let layers = Layers {
            recent: Arc::clone(&recent),
            full,
            tables: self.tables,
            last_sorted: self.last_sorted,
        };
        let shared = Shared {
            store_no: self.store_no,
            disk: self.disk,
            hasher: state.hasher,
            layers: RwLock::new(Arc::new(layers)),
            visible: AtomicU64::new(state.last_commit.0),
            pages: self.pages,
            cache: Cache::new(self.settings.cache),
            heads: Heads::new(self.settings.heads),
            manifest: Mutex::new(self.manifest),
            large: RwLock::new(values),
            most_small: self.settings.most_small,
            most_unflushed: self.settings.most_unflushed,
            space: self.space,
            admission: Mutex::default(),
            saving: Mutex::default(),
            merging: Mutex::default(),
            limits: self.settings.merging,
            list_limits: self.settings.list,
            clearing: RwLock::new(Arc::new(clearing)),
            stopped: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            freed: AtomicBool::new(false),
        };
        let used = shared.pages.sizes().1;
        shared.limit_pages(shared.space.was_lowered(used));
        shared.check_disk();
        let store = Store {
            shared: Arc::new(shared),
            recent,
            memory_limit: self.settings.memory_table,
            wal: self.wal,
            last_before: state.last_before,
            _lock: self.lock,
        };
        Ok((store, self.recovery))
    }
}

fn claim(pages: &Pages, place: &PlaceInfo) -> Result<Place, Error> {
    pages.claim(place).ok_or_else(|| {
        let problem = "a place is listed that is not free or does not exist";
        Error::damaged(MANIFEST, 0, problem)
    })
}

impl State {
    /// Each file is one memory table.
    fn next_file(&mut self, start: WalStart, size: u64) {
        if self.last_commit != self.last_before {
            let table = FullTable {
                recent: Arc::default(),
                last_commit: self.last_commit,
                next_wal: start,
                wal_size: size,
            };
            self.full.push((std::mem::take(&mut self.recent), table));
        }
        self.last_before = self.last_commit;
    }

    /// Does the same as when the commit was made. See [`Store::save`].
    fn apply(&mut self, commit: Commit) -> Result<(), Problem> {
        if commit.number.0 != self.last_commit.0 + 1 {
            return Err("a commit is missing");
        }
        self.last_commit = commit.number;
        let mut changes = Vec::with_capacity(commit.changes.len());
        for (key, stored, place) in commit.changes {
            if place.is_some() || !self.large.is_empty() {
                let id = self.hasher.id(&key);
                let before = match place.clone() {
                    Some(place) => self.large.insert(id, place),
                    None => self.large.remove(&id),
                };
                if place.is_some() || before.is_some() {
                    self.recent.large.insert(id, place);
                }
            }
            changes.push((self.hasher.hash(&key), key, stored));
        }
        self.recent.memory.add(commit.number, changes);
        Ok(())
    }
}
