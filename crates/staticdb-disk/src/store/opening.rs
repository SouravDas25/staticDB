//! Opening a store: reading what it has, settling joint commits with the other stores, and
//! getting ready for new commits.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use super::Settings;
use super::commits::Store;
use super::layers::{CHECKED, Doubt, Extra, FullTable, Layers, Listed, Move, Recent};
use super::shared::{Shared, lock};
use crate::cache::Cache;
use crate::clearing::{Clearing, IsNeeded};
use crate::entries::{Commit, Entry};
use crate::handover::{Copied, CopyInfo, HandoverInfo, Note, next_commit};
use crate::large::LargeValues;
use crate::levels::{Part, Tables};
use crate::manifest::{Change, MANIFEST, Manifest};
use crate::memtable::Memtable;
use crate::space::Space;
use crate::table::{Heads, Table, TableInfo};
use crate::wal;
use crate::wal::{Recovery, Replay, Wal, WalStart};
use staticdb_files::{Disk, Lock, Pages, Place, PlaceInfo, delete_unfinished};
use staticdb_joint::{JointHead, JointNo, Notes, Outcome, Settled, Standing};
use staticdb_types::{
    ClearingNo, CommitNo, Error, KeyHash, KeyHasher, KeyId, MoveNo, Moving, Problem, Ranges,
    Territory,
};

/// Makes the files of a new store that has these keys, except for its `STORE` file. That
/// has to come last. Fails if there are commits here already.
pub fn create(disk: &dyn Disk, store_no: u32, own: Ranges) -> Result<(), Error> {
    Wal::check_unused(disk)?;
    Pages::create(disk, store_no)?;
    Manifest::create(disk, store_no, own)?;
    Wal::create(disk, store_no)?;
    Ok(())
}

/// A store whose files have been read. It is not known yet which of its last joint commits
/// count.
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
    listed: Listed,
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
    /// Which WAL file that is.
    file_no: u64,
    recent: Building,
    full: Vec<(Building, FullTable)>,
    large: HashMap<KeyId, (KeyHash, PlaceInfo)>,
    territory: Territory,
    /// The copies in the territory.
    copies: BTreeMap<MoveNo, CopyInfo>,
    notes: Notes,
    /// What comes after the first joint commit that is not settled.
    held: VecDeque<Held>,
    counted: Vec<JointHead>,
    doubt: Doubt,
}

enum Held {
    File(WalStart, u64),
    Commit(Commit),
}

/// A memory table that is being filled.
#[derive(Default)]
struct Building {
    memory: Memtable,
    extra: Extra,
    /// Tables that came from other stores. It is not known yet whether their places are free.
    taken: Vec<(TableInfo, CommitNo)>,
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
            tables.add(info, claim_table(&pages, info)?);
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
            file_no: contents.wal_start.file_no,
            recent: Building::default(),
            full: Vec::new(),
            large: contents.large,
            territory: contents.territory.clone(),
            copies: contents.copies,
            notes: contents.notes,
            held: VecDeque::new(),
            counted: Vec::new(),
            doubt: Doubt::default(),
        };
        let (opening, oldest) = (state.notes.opening, state.notes.oldest);
        let start = contents.wal_start;
        let mut last_read = contents.last_commit;
        let (wal, recovery) = Wal::open(Arc::clone(&disk), store_no, start, |replay| {
            match replay {
                Replay::File(start, size) => {
                    space.wal_grew(size);
                    state.held.push_back(Held::File(start, size));
                }
                Replay::Entry(Entry::Commit(commit)) => {
                    let note = commit.handover.as_deref().and_then(HandoverInfo::note);
                    last_read = next_commit(last_read, note);
                    if commit.number != last_read {
                        return Err("a commit is missing");
                    }
                    state.held.push_back(Held::Commit(commit));
                }
                Replay::Entry(Entry::Settled(settled)) => state.note(&settled),
            }
            state.go_on(None)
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
            listed: Listed {
                last_commit: contents.last_commit,
                territory: Arc::new(contents.territory),
                opening,
                oldest,
            },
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

    /// What the store knows about joint commits.
    pub fn standing(&self) -> Standing {
        let held = self.state.held.iter().filter_map(|held| match held {
            Held::Commit(commit) => commit.joint.clone(),
            Held::File(..) => None,
        });
        Standing {
            store_no: self.store_no,
            notes: self.state.notes.clone(),
            held: held.collect(),
            counted: self.state.counted.clone(),
        }
    }

    /// Gets ready for new commits, now that it is known what counts. [`Store::start`] has to
    /// follow.
    pub fn finish(
        mut self,
        outcomes: &BTreeMap<JointNo, Outcome>,
    ) -> Result<(Store, Recovery), Error> {
        let was_settled = self.state.held.is_empty();
        let clearing = self.clearing;
        let last_read = self.tables.all().map(|part| part.marks.read).max();
        if last_read > Some(clearing.number) {
            // Some objects would be there again, and others not.
            let problem = "the store has cleared out more than what is not needed now";
            return Err(Error::Invalid(problem));
        }
        let damaged = |problem| Error::damaged(wal::FOLDER, 0, problem);
        self.state.go_on(Some(outcomes)).map_err(damaged)?;
        let state = self.state;

        // Only now is it known which ones are still in use. The room of the others may
        // have been given to somebody else already.
        let mut values = LargeValues::default();
        for (key, (hash, info)) in state.large {
            values.set(key, hash, Some(Arc::new(claim(&self.pages, &info)?)));
        }
        let mut copies = BTreeMap::new();
        for (number, info) in &state.copies {
            let moving = state.territory.copy(*number).expect(CHECKED).clone();
            copies.insert(*number, Arc::new(claim_copy(&self.pages, moving, info)?));
        }
        let mut tables = self.tables;
        let mut build = |building: Building| -> Result<Arc<Recent>, Error> {
            let mut extra = building.extra;
            for (info, clean) in &building.taken {
                extra.taken.push(Part {
                    table: Arc::new(claim_table(&self.pages, info)?),
                    start: info.start.clone(),
                    clean: *clean,
                    marks: info.marks,
                });
            }
            tables.taken.extend(extra.taken.iter().cloned());
            let cleared = clearing.in_memory(&building.memory);
            Ok(Arc::new(Recent::new(building.memory, extra, cleared)))
        };
        let mut full = Vec::with_capacity(state.full.len());
        for (building, table) in state.full {
            let recent = build(building)?;
            full.push(Arc::new(FullTable { recent, ..table }));
        }
        let recent = build(state.recent)?;

        let is_in_doubt = !state.doubt.is_empty();
        let layers = Layers {
            recent: Arc::clone(&recent),
            full,
            tables,
            territory: Arc::new(state.territory),
            doubt: Arc::new(state.doubt),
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
            copies: Mutex::new(copies),
            most_small: self.settings.most_small,
            most_unflushed: self.settings.most_unflushed,
            space: self.space,
            admission: Mutex::default(),
            saving: Mutex::default(),
            listed: Mutex::new(self.listed),
            merging: Mutex::default(),
            limits: self.settings.merging,
            cleaning: AtomicBool::new(true),
            clearing: RwLock::new(Arc::new(clearing)),
            stopped: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            freed: AtomicBool::new(false),
        };
        let used = shared.pages.sizes().1;
        shared.limit_pages(shared.space.was_lowered(used));
        shared.check_disk();
        let mut store = Store {
            shared: Arc::new(shared),
            recent,
            memory_limit: self.settings.memory_table,
            wal: self.wal,
            last_commit: state.last_commit,
            last_before: state.last_before,
            pending: VecDeque::new(),
            note: None,
            unnoted: Vec::new(),
            closed: Vec::new(),
            last_closed: None,
            _lock: self.lock,
        };
        if !is_in_doubt && !was_settled {
            // From now on, this store no longer needs the others to know what counts.
            let given_up = outcomes
                .iter()
                .filter(|(_, outcome)| **outcome == Outcome::GivenUp);
            let given_up = given_up.map(|(number, _)| *number);
            store.note = Some(Settled {
                up_to: last_settled(&store),
                given_up: given_up.collect(),
            });
            store.save_note()?;
        }
        Ok((store, self.recovery))
    }
}

/// The last joint commit that was settled, whichever memory table it is in.
fn last_settled(store: &Store) -> JointNo {
    let full = &store.shared.now().0.full;
    let recents = full.iter().map(|full| &full.recent).chain([&store.recent]);
    let settled = recents.map(|recent| lock(&recent.extra).last_settled());
    settled.max().unwrap_or_default()
}

fn claim_table(pages: &Pages, info: &TableInfo) -> Result<Table, Error> {
    Ok(Table::new(info, claim(pages, &info.place)?))
}

fn claim_copy(pages: &Pages, moving: Moving, info: &CopyInfo) -> Result<Copied, Error> {
    let table = info.table.as_ref().map(|table| claim_table(pages, table));
    let mut large = Vec::with_capacity(info.large.len());
    let cleared = info.cleared();
    for (key, hash, place) in &info.large {
        large.push((*key, *hash, Arc::new(claim(pages, place)?)));
    }
    Ok(Copied {
        moving,
        table: table.transpose()?.map(Arc::new),
        large,
        cleared,
    })
}

fn claim(pages: &Pages, place: &PlaceInfo) -> Result<Place, Error> {
    pages.claim(place).ok_or_else(|| {
        let problem = "a place is listed that is not free or does not exist";
        Error::damaged(MANIFEST, 0, problem)
    })
}

impl Store {
    /// The number of the last opening that this store knows.
    pub fn last_opening(&self) -> u64 {
        lock(&self.shared.listed).opening
    }

    /// Notes the number of this opening, which no joint commit may get before. If everything
    /// from before `oldest` is settled in all stores, and written down, that is noted as well.
    ///
    /// A store with something in doubt has to note it too. Otherwise the number could be used
    /// again when others are missing, and two joint commits would look like one.
    pub fn start_opening(&mut self, opening: u64, oldest: Option<u64>) -> Result<(), Error> {
        let oldest = oldest.unwrap_or(lock(&self.shared.listed).oldest);
        let change = Change::Opening(opening, oldest);
        self.shared.record(&[change], |_, listed| {
            listed.opening = opening;
            listed.oldest = oldest;
        })?;
        Ok(())
    }

    /// Lets the store be used. If something is in doubt, it can only be read.
    pub fn start(&self) {
        if !self.shared.now().0.doubt.is_empty() {
            self.shared.stop();
        }
    }
}

impl State {
    fn note(&mut self, settled: &Settled) {
        self.notes.add(settled);
        // The manifest has to know it before the WAL file is deleted. Earlier does no harm.
        let extra = &mut self.recent.extra;
        extra.settle(settled.up_to);
        let given_up = settled.given_up.iter();
        extra
            .given_up
            .extend(given_up.map(|number| (*number, None)));
    }

    /// Goes on up to the next joint commit that is not settled. With the outcomes, nothing
    /// is left.
    fn go_on(&mut self, outcomes: Option<&BTreeMap<JointNo, Outcome>>) -> Result<(), &'static str> {
        while let Some(held) = self.held.front() {
            let mut counts = true;
            if let Held::Commit(Commit {
                joint: Some(head), ..
            }) = held
            {
                match (self.notes.counts(head.number), outcomes) {
                    (Some(true), _) => self.counted.push(head.clone()),
                    (Some(false), _) => counts = false,
                    (None, None) => break,
                    (None, Some(outcomes)) => {
                        let number = head.number;
                        let outcome = *outcomes.get(&number).ok_or("nobody decided about it")?;
                        if outcome == Outcome::InDoubt {
                            let Some(Held::Commit(commit)) = self.held.pop_front() else {
                                unreachable!("it was just there");
                            };
                            self.doubt(&commit);
                            continue;
                        }
                        counts = outcome == Outcome::Counts;
                        let extra = &mut self.recent.extra;
                        extra.settle(number);
                        if !counts {
                            extra.given_up.push((number, None));
                        }
                    }
                }
            }
            match self.held.pop_front().expect("it was just there") {
                Held::File(start, size) => self.next_file(start, size),
                Held::Commit(commit) if counts => self.apply(commit)?,
                Held::Commit(commit) => self.last_commit = commit.number,
            }
        }
        Ok(())
    }

    /// Each file is one memory table.
    fn next_file(&mut self, start: WalStart, size: u64) {
        if self.last_commit != self.last_before {
            let table = FullTable {
                recent: Arc::default(),
                file_no: self.file_no,
                last_commit: self.last_commit,
                next_wal: start,
                wal_size: size,
                is_complete: AtomicBool::new(true),
            };
            self.full.push((std::mem::take(&mut self.recent), table));
        }
        self.last_before = self.last_commit;
        self.file_no = start.file_no;
    }

    /// Does the same as when the commit was made. See [`super::Half`].
    fn apply(&mut self, commit: Commit) -> Result<(), &'static str> {
        self.last_commit = commit.number;
        let mut changes = Vec::with_capacity(commit.changes.len());
        for (key, stored, place) in commit.changes {
            let hash = self.hasher.hash(&key);
            let info = place.map(|place| (hash, place));
            if info.is_some() || !self.large.is_empty() || !self.doubt.is_empty() {
                let id = self.hasher.id(&key);
                self.set_large(id, info);
                // It has a new value now, so the one before no longer matters.
                self.doubt.keys.remove(&id);
            }
            changes.push((hash, key, stored));
        }
        self.recent.memory.add(commit.number, changes);
        match commit.handover {
            Some(handover) => self.hand_over(*handover, commit.number),
            None => Ok(()),
        }
    }

    /// Does the same as when keys moved. See [`super::commits::Half`].
    fn hand_over(&mut self, handover: HandoverInfo, number: CommitNo) -> Result<(), Problem> {
        let step = Move::read(&handover, number);
        match handover {
            HandoverInfo::Give(range) => self.give_away(&[range].into_iter().collect()),
            HandoverInfo::Take { copy, .. } => self.take_in(copy, number),
            HandoverInfo::Copied(moving, copy) => {
                self.recent.extra.add_copy(moving.number, copy.clone());
                self.copies.insert(moving.number, copy);
            }
            HandoverInfo::Note(Note::Given(_)) => {}
            HandoverInfo::Note(Note::Owns(copy, _)) => {
                let copy = self.end_copy(copy)?;
                self.take_in(copy, number);
            }
            HandoverInfo::Note(Note::Dropped(copy)) => drop(self.end_copy(copy)?),
            HandoverInfo::Note(Note::Released(leaving)) => {
                let ranges = self.territory.leaving(leaving)?.ranges.clone();
                self.give_away(&ranges);
            }
        }
        step.apply(&mut self.territory)?;
        self.recent.extra.moves.push(step);
        Ok(())
    }

    fn end_copy(&mut self, number: MoveNo) -> Result<CopyInfo, Problem> {
        self.recent.extra.remove_copy(number);
        let copy = self.copies.remove(&number);
        copy.ok_or("a copy from another store is used that is not there")
    }

    fn give_away(&mut self, ranges: &Ranges) {
        let large = self.large.iter();
        let gone = large.filter(|(_, (hash, _))| ranges.contains(*hash));
        let gone: Vec<_> = gone.map(|(id, _)| *id).collect();
        for id in gone {
            self.set_large(id, None);
        }
    }

    fn take_in(&mut self, copy: CopyInfo, number: CommitNo) {
        for (id, hash, info) in copy.large {
            self.set_large(id, Some((hash, info)));
        }
        let taken = copy.table.map(|table| (table, number));
        self.recent.taken.extend(taken);
    }

    fn set_large(&mut self, id: KeyId, info: Option<(KeyHash, PlaceInfo)>) {
        let before = match info.clone() {
            Some(info) => self.large.insert(id, info),
            None => self.large.remove(&id),
        };
        if info.is_some() || before.is_some() {
            self.recent.extra.large.insert(id, info);
        }
    }

    /// Notes that nobody knows whether this commit counts.
    fn doubt(&mut self, commit: &Commit) {
        self.last_commit = commit.number;
        for (key, ..) in &commit.changes {
            let id = self.hasher.id(key);
            self.doubt.keys.insert(id);
            // If it counts, the old value was replaced, and something else can have its place.
            // Nobody can read it now anyway, and the store writes nothing until this is clear.
            self.large.remove(&id);
        }
        if let Some(HandoverInfo::Give(range) | HandoverInfo::Take { range, .. }) =
            commit.handover.as_deref()
        {
            let range = *range;
            self.doubt.ranges.add(range);
            // It must not claim the range either. It may have gone on to another store since,
            // which then knows for certain that it has it.
            self.territory.own.remove(range);
            self.large.retain(|_, (hash, _)| !range.contains(*hash));
        }
    }
}
