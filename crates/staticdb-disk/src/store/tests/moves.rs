//! Partitions that move from one store to another, note by note. Every step is done by hand, on
//! stores without threads.

mod clearing;
mod crashes;
mod random;
mod steps;
mod versions;

use super::clearing::{Gone, check_cleared};
use super::*;
use crate::handover::{Copied, Note};
use crate::unfinished::{Todo, unfinished_moves};
use staticdb_joint::settle;
use staticdb_types::{KeyHasher, Leaving, MoveNo, Moving, Partition, Territory};
use std::cell::Cell;
use std::sync::LazyLock;

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;
/// All stores hash keys in the same way.
const SECRET: [u8; 16] = [7; 16];

/// Some of these are neighbours, and two are at the ends.
const PARTITIONS: [Partition; 8] = [
    Partition(0),
    Partition(1000),
    Partition(1001),
    Partition(1002),
    Partition(30_000),
    Partition(40_000),
    Partition(40_001),
    Partition(65_535),
];
const KEYS_EACH: usize = 4;

/// A few keys in each of the [`PARTITIONS`]. The last two of each have the same hash.
static KEYS: LazyLock<Vec<[Key; KEYS_EACH]>> = LazyLock::new(|| {
    let hasher = KeyHasher::new(SECRET);
    let mut names = vec![Vec::new(); PARTITIONS.len()];
    for number in 0_u64.. {
        let name = number.to_string();
        let partition = Partition::of(hasher.hash(name.as_bytes()));
        if let Some(at) = PARTITIONS.iter().position(|one| *one == partition) {
            names[at].push(name);
        }
        if names.iter().all(|names| names.len() >= 3) {
            break;
        }
    }
    let keys = names.into_iter().map(|names| {
        let [one, other, group] = [0, 1, 2].map(|at| &names[at]);
        let keys = [
            one.clone(),
            other.clone(),
            format!("{{{group}}}a"),
            format!("{{{group}}}b"),
        ];
        keys.map(|key| Key::from(key.as_bytes()))
    });
    keys.collect()
});

fn keys_in(partitions: &[Partition]) -> Vec<Key> {
    let all = PARTITIONS.iter().zip(&*KEYS);
    let inside = all.filter(|(partition, _)| partitions.contains(partition));
    inside.flat_map(|(_, keys)| keys.clone()).collect()
}

fn partition_of(key: &[u8]) -> Partition {
    Partition::of(KeyHasher::new(SECRET).hash(key))
}

const fn number(count: u64) -> MoveNo {
    MoveNo { opening: 1, count }
}

fn delete(key: impl AsRef<[u8]>) -> Changes {
    let mut changes = Changes::new();
    changes.delete(key).unwrap();
    changes
}

/// Several stores, each on a disk of its own. The first one has the number 1.
struct Stores {
    disks: Vec<FakeDisk>,
    /// `None` if it is missing.
    open: Vec<Option<Store>>,
    settings: Settings,
    /// Which objects are not needed any more, and up to which number each store has said that it has
    /// none of them. That has to stay true, also after a crash.
    gone: Gone,
    said: Vec<Cell<ClearingNo>>,
}

impl Stores {
    /// New stores. All keys belong to the first one.
    fn new(count: usize, seed: u64, settings: Settings) -> Self {
        let disks = (0..count as u64).map(|at| FakeDisk::new(seed + at));
        let disks: Vec<_> = disks.collect();
        for (disk, number) in disks.iter().zip(1..) {
            let own = (number == 1).then_some(HashRange::ALL);
            create(disk, number, own.into_iter().collect()).unwrap();
            disk.flush_names("").unwrap();
        }
        let mut stores = Self::on(disks, settings);
        stores.open_all().unwrap();
        stores
    }

    /// The stores that are on these disks. None of them is open yet.
    fn on(disks: Vec<FakeDisk>, settings: Settings) -> Self {
        Self {
            open: disks.iter().map(|_| None).collect(),
            said: vec![Cell::default(); disks.len()],
            gone: Gone::default(),
            disks,
            settings,
        }
    }

    /// The same stores on other disks. They still have to keep what they have said.
    fn after(&self, next: impl Fn(&FakeDisk) -> FakeDisk) -> Self {
        let disks = self.disks.iter().map(next).collect();
        Self {
            gone: self.gone.clone(),
            said: self.said.clone(),
            ..Self::on(disks, self.settings)
        }
    }

    fn open_one(&mut self, at: usize) -> Result<(), Error> {
        let disk = Arc::new(self.disks[at].clone());
        let lock = disk.lock("LOCK")?.ok_or(Error::Locked)?;
        disk.flush_names("")?;
        let number = at as u32 + 1;
        let opening = Opening::read(disk, lock, number, SECRET, self.settings, NO_LIMIT)?;
        let opening = self.gone.tell(opening);
        let outcomes = settle(&[opening.standing()]).unwrap();
        let (store, _) = opening.finish(&outcomes)?;
        store.start();
        self.open[at] = Some(store);
        Ok(())
    }

    fn open_all(&mut self) -> Result<(), Error> {
        (0..self.disks.len()).try_for_each(|at| self.open_one(at))
    }

    /// The program ends. Each disk goes on as this says.
    fn restart(&mut self, mut next: impl FnMut(&FakeDisk) -> FakeDisk) {
        self.open.fill_with(|| None);
        for disk in &mut self.disks {
            *disk = next(disk);
        }
    }

    fn at(&self, at: usize) -> &Store {
        self.open[at].as_ref().expect("it is open")
    }

    fn at_mut(&mut self, at: usize) -> &mut Store {
        self.open[at].as_mut().expect("it is open")
    }

    /// Says to one of them what is still needed.
    fn tell(&mut self, at: usize) {
        self.gone
            .tell_store(self.open[at].as_mut().expect("it is open"));
    }

    /// The highest number that this one has said.
    fn said(&self, at: usize) -> u64 {
        self.said[at].get().0
    }

    /// What those that are open say about their keys. One that has stopped counts as missing.
    fn territories(&self) -> Vec<(u32, Arc<Territory>)> {
        let running = self.open.iter().flatten();
        let running = running.filter(|store| !store.is_stopped());
        let territories = running.map(|store| (store.shared().store_no, store.territory()));
        territories.collect()
    }

    /// Goes on with all moves that were not finished, as far as that is possible. Gives how many
    /// steps that took.
    fn go_on(&mut self) -> Result<Vec<Todo>, Error> {
        let mut done = Vec::new();
        loop {
            let todo = unfinished_moves(&self.territories());
            let Some(&(store_no, number, what)) = todo.first() else {
                return Ok(done);
            };
            let store = self.at_mut(store_no as usize - 1);
            match what {
                Todo::Drop => drop_copy(store, number)?,
                Todo::Own => own(store, number)?,
                Todo::Release => release(store, number)?,
            }
            done.push(what);
        }
    }
}

fn close(store: &mut Store, number: MoveNo, partitions: &[Partition]) -> Result<Moving, Error> {
    let partitions = partitions.iter().copied();
    let (waiting, mut result) = Waiting::closing(number, partitions, store.shared().store_no);
    store.save(vec![waiting]);
    result.try_recv().expect("nothing has to be waited for")
}

fn open_again(store: &mut Store, number: MoveNo) -> Result<(), Error> {
    let (waiting, mut result) = Waiting::reopening(number);
    store.save(vec![waiting]);
    result.try_recv().expect("nothing has to be waited for")
}

/// Saves a note like the writer thread does.
fn note(store: &mut Store, handover: Handover) -> Result<(), Error> {
    let changes = Changes::handing_over(handover)?;
    match save_table_if_full(store) {
        Ok(()) => store.commit(&[changes]).map(drop),
        Err(error) => {
            let (reply, mut result) = oneshot::channel();
            store.refuse(vec![waiting(changes, Ticket::Own(reply))], &error);
            result.try_recv().expect("nothing has to be waited for")
        }
    }
}

fn save_copy(store: &mut Store, copy: Copied) -> Result<(), Error> {
    note(store, Handover::Copied(Arc::new(copy)))
}

fn give(store: &mut Store, moving: &Moving, to: u32) -> Result<(), Error> {
    let leaving = Leaving {
        number: moving.number,
        to,
        ranges: moving.ranges.clone(),
    };
    note(store, Handover::Note(Note::Given(leaving)))
}

fn own(store: &mut Store, number: MoveNo) -> Result<(), Error> {
    let handover = store.shared().owning(number)?;
    note(store, handover)
}

fn drop_copy(store: &mut Store, number: MoveNo) -> Result<(), Error> {
    note(store, Handover::Note(Note::Dropped(number)))
}

fn release(store: &mut Store, number: MoveNo) -> Result<(), Error> {
    note(store, Handover::Note(Note::Released(number)))
}

/// A move, and how far it has come.
struct Trip {
    number: MoveNo,
    from: usize,
    to: usize,
    partitions: Vec<Partition>,
    state: State,
}

enum State {
    New,
    /// The large values are copied, as far as they were there.
    Prepared(Box<Transfer>),
    Closed(Moving, Box<Transfer>),
    /// The copy is on the disk, but the new store knows nothing about it.
    Written(Moving, Copied),
    /// The new store has saved that it has a complete copy.
    Complete(Moving),
    Given,
    Owned,
    /// The end.
    Released,
    /// It was given up, but the stores do not all know that yet.
    GivingUp,
    /// The end.
    GivenUp,
    /// Only opening the stores again can tell how to go on.
    Unclear,
}

impl Trip {
    fn new(number: MoveNo, from: usize, to: usize, partitions: &[Partition]) -> Self {
        Self {
            number,
            from,
            to,
            partitions: partitions.to_vec(),
            state: State::New,
        }
    }

    /// Whether nothing is left to do without opening the stores again.
    const fn has_ended(&self) -> bool {
        matches!(
            self.state,
            State::Released | State::GivenUp | State::Unclear
        )
    }

    /// Does the next step, as whoever moves partitions has to. It gives the error if that failed.
    fn go_on(&mut self, stores: &mut Stores) -> Result<(), Error> {
        let (from, to, number) = (self.from, self.to, self.number);
        let to_no = to as u32 + 1;
        let (state, result) = match std::mem::replace(&mut self.state, State::Unclear) {
            State::New => {
                let prepare = || {
                    let (old, new) = (stores.at(from).shared(), stores.at(to).shared());
                    let mut transfer = Transfer::new(old, new)?;
                    transfer.prepare_partitions(self.partitions.iter().copied())?;
                    Ok(transfer)
                };
                match prepare() {
                    Ok(transfer) => (State::Prepared(Box::new(transfer)), Ok(())),
                    Err(error) => (State::GivenUp, Err(error)),
                }
            }
            State::Prepared(transfer) => {
                match close(stores.at_mut(from), number, &self.partitions) {
                    Ok(moving) => (State::Closed(moving, transfer), Ok(())),
                    Err(error) => (State::GivenUp, Err(error)),
                }
            }
            State::Closed(moving, transfer) => match transfer.copy_closed(&moving) {
                Ok(copy) => (State::Written(moving, copy), Ok(())),
                Err(error) => (State::GivingUp, Err(error)),
            },
            State::Written(moving, copy) => match save_copy(stores.at_mut(to), copy) {
                Ok(()) => (State::Complete(moving), Ok(())),
                Err(error) => (State::GivingUp, Err(error)),
            },
            State::Complete(moving) => match give(stores.at_mut(from), &moving, to_no) {
                Ok(()) => (State::Given, Ok(())),
                Err(error @ Error::ResultUnknown(_)) => (State::Unclear, Err(error)),
                Err(error) => (State::GivingUp, Err(error)),
            },
            State::Given => match own(stores.at_mut(to), number) {
                Ok(()) => (State::Owned, Ok(())),
                Err(error @ Error::NotSaved(_)) if !stores.at(to).is_stopped() => {
                    (State::Given, Err(error))
                }
                Err(error) => (State::Unclear, Err(error)),
            },
            State::Owned => match release(stores.at_mut(from), number) {
                Ok(()) => (State::Released, Ok(())),
                Err(error @ Error::NotSaved(_)) if !stores.at(from).is_stopped() => {
                    (State::Owned, Err(error))
                }
                Err(error) => (State::Unclear, Err(error)),
            },
            State::GivingUp => {
                let old = stores.at_mut(from);
                if old.closed.iter().any(|moving| moving.number == number) && !old.is_stopped() {
                    open_again(old, number).unwrap();
                }
                let new = stores.at_mut(to);
                let has_copy = new.territory().copy(number).is_ok();
                if !has_copy || new.is_stopped() {
                    (State::GivenUp, Ok(()))
                } else {
                    match drop_copy(new, number) {
                        Ok(()) => (State::GivenUp, Ok(())),
                        Err(error) if new.is_stopped() => (State::GivenUp, Err(error)),
                        Err(error) => (State::GivingUp, Err(error)),
                    }
                }
            }
            state @ (State::Released | State::GivenUp | State::Unclear) => (state, Ok(())),
        };
        self.state = state;
        result
    }

    /// Goes on until the end.
    fn finish(&mut self, stores: &mut Stores) -> Result<(), Error> {
        while !self.has_ended() {
            self.go_on(stores)?;
        }
        Ok(())
    }
}

/// Moves these partitions, without anything going wrong.
fn move_all(stores: &mut Stores, count: u64, from: usize, to: usize, partitions: &[Partition]) {
    let mut trip = Trip::new(number(count), from, to, partitions);
    trip.finish(stores).unwrap();
    assert!(matches!(trip.state, State::Released));
}

/// The objects in a part of all keys.
fn only(objects: &Versioned, is_wanted: impl Fn(Partition) -> bool) -> Versioned {
    let all = objects.iter();
    let wanted = all.filter(|(key, _)| is_wanted(partition_of(key)));
    wanted
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Checks everything that has to be true at every moment: a partition has at most one owner, each
/// owner has exactly these objects with these versions. Gives which keys have an owner.
fn check(stores: &Stores, expected: &Versioned) -> Ranges {
    let mut all = Ranges::default();
    for store in stores.open.iter().flatten() {
        let kept = store.territory().kept();
        for range in kept.iter() {
            assert!(!all.overlaps(range), "two stores have {range:?}");
        }
        kept.iter().for_each(|range| all.add(range));
        let is_kept = |partition: Partition| kept.covers(partition.range());
        let mut found = only(&versioned_objects(store), is_kept);
        // A store can be told later than others.
        found.retain(|key, _| stores.gone.is_needed(key));
        assert_eq!(found, only(expected, is_kept));
        check_ranges(store);
        let said = &stores.said[store.shared().store_no as usize - 1];
        said.set(check_cleared(store, &stores.gone, said.get()));
    }
    all
}

/// No slot is lost and none has two owners. While a copy is being made, only the trip knows it.
fn check_room(stores: &Stores, trips: &[Trip]) {
    for (at, store) in stores.open.iter().enumerate() {
        let mut trips = trips.iter().filter(|trip| trip.to == at);
        let is_known = trips.all(|trip| {
            !matches!(
                trip.state,
                State::Prepared(_) | State::Closed(..) | State::Written(..)
            )
        });
        if let Some(store) = store
            && is_known
            && !store.is_stopped()
        {
            check_slots(store);
        }
    }
}

/// The same, and every partition has an owner.
fn check_all(stores: &Stores, expected: &Versioned) {
    let owned = check(stores, expected);
    assert!(owned.covers(HashRange::ALL), "nobody has some keys");
    check_room(stores, &[]);
    for store in stores.open.iter().flatten() {
        let territory = store.territory();
        assert!(territory.leaving.is_empty() && territory.copies.is_empty());
    }
}

/// Which of the stores has this partition for itself.
fn owner(stores: &Stores, partition: Partition) -> Option<usize> {
    let mut all = stores.open.iter();
    all.position(|store| {
        let kept = store.as_ref().map(|store| store.territory().kept());
        kept.is_some_and(|kept| kept.covers(partition.range()))
    })
}

/// Whether the store that has this partition for itself has not closed it.
fn can_be_changed(stores: &Stores, partition: Partition) -> bool {
    owner(stores, partition).is_some_and(|at| {
        let mut closed = stores.at(at).closed.iter();
        !closed.any(|moving| moving.ranges.covers(partition.range()))
    })
}

/// What all stores together have to say.
#[derive(Clone, Default)]
struct Story {
    /// What is certain.
    sure: Versioned,
    /// Groups of commits of which nobody knows whether they are saved.
    unknown: Vec<Unknown>,
    /// The highest version that each key ever had.
    highest: BTreeMap<Key, Version>,
}

/// What was looked up for some checks, and the last commit at that time.
type Early = (Looked, Wanted, CommitNo);

/// What some keys have if a group of commits counts.
#[derive(Clone)]
struct Unknown {
    keys: Vec<Key>,
    after: Versioned,
}

impl Story {
    /// Saves these commits together, and checks what everybody was told. All of their keys have to
    /// belong to this store. What was looked up can be from long ago.
    fn save(
        &mut self,
        store: &mut Store,
        group: Vec<(Changes, Option<Early>)>,
    ) -> Result<Vec<Told>, Error> {
        let last = store.last_saved();
        let (mut commits, mut wanted) = (Vec::new(), Vec::new());
        for (changes, checks) in group {
            let (looked, checks) = match checks {
                Some((looked, wanted, since)) => (Some(looked), Some((wanted, since))),
                None => (None, None),
            };
            commits.push((changes.clone(), looked));
            wanted.push((changes, checks));
        }
        let told = commit_checked(store, commits)?;
        let last_sorted = store.shared().listed_now().1.last_commit;
        let after = judge(&self.sure, last, &wanted, &told, last_sorted);
        let keys = wanted.iter().flat_map(|(changes, _)| changes.keys());
        let after = Unknown {
            keys: keys.map(Key::from).collect(),
            after,
        };
        if told.contains(&Told::Unknown) {
            self.unknown.push(after);
        } else if told.iter().any(|told| matches!(told, Told::Saved(_))) {
            self.count(&after);
        }
        Ok(told)
    }

    /// From now on, this is certain.
    fn count(&mut self, group: &Unknown) {
        for key in &group.keys {
            let Some((object, version)) = group.after.get(key) else {
                self.sure.remove(key);
                continue;
            };
            let before = self.sure.insert(key.clone(), (object.clone(), *version));
            if before.is_none_or(|(_, before)| before != *version) {
                let before = self.highest.insert(key.clone(), *version);
                let is_higher = before.is_none_or(|before| before.0 < version.0);
                assert!(is_higher, "{} had this version before", key.escape_ascii());
            }
        }
    }

    /// Finds out what became of the commits whose result was unknown, if their store is there.
    fn settle(&mut self, stores: &Stores) {
        for group in std::mem::take(&mut self.unknown) {
            let Some(at) = owner(stores, partition_of(&group.keys[0])) else {
                self.unknown.push(group);
                continue;
            };
            let found = versioned_objects(stores.at(at));
            let mut keys = group.keys.iter();
            if keys.all(|key| found.get(key) == group.after.get(key)) {
                self.count(&group);
            }
        }
    }

    /// Nobody needs this collection any more. No store has been told yet.
    fn delete_all(&mut self, stores: &mut Stores, collection: &str) {
        stores.gone.delete(collection);
        self.sure.retain(|key, _| stores.gone.is_needed(key));
        for group in &mut self.unknown {
            group.keys.retain(|key| stores.gone.is_needed(key));
        }
        self.unknown.retain(|group| !group.keys.is_empty());
    }

    /// Saves this in the store that has the key, if one has it.
    fn put(&mut self, stores: &mut Stores, key: &Key, value: Option<&[u8]>) -> Result<(), Told> {
        let at = owner(stores, partition_of(key)).ok_or(Told::Unavailable)?;
        let changes = value.map_or_else(|| delete(key), |value| set(key, value));
        let told = self.save(stores.at_mut(at), vec![(changes, None)]);
        match told.map_err(Told::failed)?[0] {
            Told::Saved(_) => Ok(()),
            told => Err(told),
        }
    }
}

/// Saves something that has to work, and gives its number.
fn put(stores: &mut Stores, story: &mut Story, key: &Key, value: Option<&[u8]>) -> CommitNo {
    story.put(stores, key, value).unwrap();
    let at = owner(stores, partition_of(key)).unwrap();
    stores.at(at).last_saved()
}

/// Something for every key: small and large values, some of them replaced and some deleted.
fn fill(stores: &mut Stores, story: &mut Story, seed: u64) {
    let mut random = Random(seed);
    for round in 0..2 {
        for key in KEYS.iter().flatten() {
            match random.below(10) {
                0 | 1 if round > 0 => {}
                2 if round > 0 => drop(put(stores, story, key, None)),
                3 => {
                    let value = random.bytes(BIG);
                    put(stores, story, key, Some(&value));
                }
                _ => {
                    let size = random.below(700);
                    let value = random.bytes(size);
                    put(stores, story, key, Some(&value));
                }
            }
        }
    }
}

/// Saves everything as sorted tables. Unlike [`save_all`], it never makes a second table wait. That
/// matters if it fails.
fn save_memory(store: &mut Store) -> Result<(), Error> {
    while store.shared().has_full_table() {
        store.shared().save_full_table()?;
    }
    save_all(store)
}

/// What the stores do on their own between two steps: nothing, or start new memory tables, or save
/// them as well, or also merge everything.
fn work_between(stores: &mut Stores, kind: usize) -> Result<(), Error> {
    for store in stores.open.iter_mut().flatten() {
        match kind {
            0 => {}
            1 if store.shared().has_full_table() => {}
            1 => store.save_early()?,
            _ => save_memory(store)?,
        }
        while kind == 3 && merge(store, true)? {}
    }
    Ok(())
}

const MOVED: [Partition; 3] = [Partition(1000), Partition(1001), Partition(40_000)];

/// Two stores that both have some partitions, and what is in them. [`MOVED`] are in the first one.
fn two_stores(settings: Settings) -> (Stores, Story) {
    let mut stores = Stores::new(2, 1, settings);
    let mut story = Story::default();
    fill(&mut stores, &mut story, 1);
    move_all(&mut stores, 1, 0, 1, &[Partition(0), Partition(30_000)]);
    check_all(&stores, &story.sure);
    (stores, story)
}

/// Runs all of these on many threads, and adds up what they count.
fn on_threads<T: Send + Sync + std::fmt::Debug, const N: usize>(
    cases: &[T],
    test: impl Fn(&T) -> [usize; N] + Sync,
) -> [usize; N] {
    const THREADS: usize = 24;
    let test = |case: &T| {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(case)));
        result.unwrap_or_else(|_| panic!("{case:?} failed, see above"))
    };
    let sum = |a: [usize; N], b: [usize; N]| std::array::from_fn(|at| a[at] + b[at]);
    std::thread::scope(|scope| {
        let start = |thread: usize| {
            let cases = cases.iter().skip(thread).step_by(THREADS);
            scope.spawn(move || cases.map(test).fold([0; N], sum))
        };
        let threads: Vec<_> = (0..THREADS).map(start).collect();
        let counts = threads.into_iter().map(|thread| thread.join().unwrap());
        counts.fold([0; N], sum)
    })
}
