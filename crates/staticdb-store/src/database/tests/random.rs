//! A whole database against a simple model: collections are created and deleted, commits change
//! several objects in several of them, disks are left out or nearly full, and every life ends in a
//! crash. In most of them, a disk fails before that.

use std::collections::{BTreeMap, BTreeSet};

use super::collections::{Quiet, Story};
use super::*;
use crate::address::read_back;
use crate::collections::CollectionNo;
use staticdb_disk::testing::{Reserve, check_slots, everything, objects};
use staticdb_types::testing::{ODD_GROUP, Random, odd_key};
use staticdb_types::{Key, Version};

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

/// What the disks have to have: the bytes for each key that a disk knows.
type Model = BTreeMap<Key, Vec<u8>>;
/// The same for one commit. `None` means that the object was deleted.
type Changed = BTreeMap<Key, Option<Vec<u8>>>;

/// Compared to a step of merging, the disks keep about as much free as in a real database. Without
/// that, not even deletes could be saved any more once they are full.
const WITH_RESERVE: Settings = Settings {
    disk: staticdb_disk::Settings {
        reserve: Reserve {
            logs: 700 << 10,
            merging: 3 << 20,
            smallest_limit: 0,
        },
        ..SMALL
    },
    placement: &ByRoom,
};
/// What is left of this for data is as much as 10 to 20 large values take.
const NEARLY_FULL: u64 = 4_800_000;

/// How often something has happened.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Seen {
    pub(super) saved: usize,
    pub(super) refused: usize,
    unknown: usize,
    unknown_but_there: usize,
    created: usize,
    pub(super) deleted: usize,
    left_out: usize,
    /// Commits to a collection of which nobody can tell whether it is deleted.
    pub(super) unclear: usize,
    /// Large values that were saved, and how many of them were copied to another disk before.
    pub(super) large: usize,
    copied: usize,
    /// Commits that were refused because a disk was full, and lives in which that has happened.
    full: usize,
    full_lives: usize,
    /// Commits with a check that were saved, and those whose object had changed.
    checked: usize,
    changed: usize,
}

impl Seen {
    const fn all(self) -> [usize; 14] {
        [
            self.saved,
            self.refused,
            self.unknown,
            self.unknown_but_there,
            self.created,
            self.deleted,
            self.left_out,
            self.unclear,
            self.large,
            self.copied,
            self.full,
            self.full_lives,
            self.checked,
            self.changed,
        ]
    }
}

pub(super) struct World {
    pub(super) disks: Vec<FakeDisk>,
    limits: Vec<Option<u64>>,
    seed: u64,
    random: Random,
    pub(super) collections: Story,
    sure: Model,
    /// Nobody knows whether these commits were saved. No two of them have the same keys, because a
    /// store with such a commit takes no others.
    maybe: Vec<Changed>,
    /// Versions that somebody has read once, and the values that belong to them.
    versions: BTreeMap<Key, (Version, Vec<u8>)>,
    /// Goes into every value, so that no two are the same.
    count: u64,
    pub(super) seen: Seen,
}

/// The number of the store on this disk, if there is one.
pub(super) fn store_no(disk: &FakeDisk) -> Option<u32> {
    let names = disk.list("").unwrap();
    names.iter().any(|name| name == "STORE").then(|| {
        let bytes = disk.read("STORE");
        u32::from_le_bytes(bytes[32..36].try_into().unwrap())
    })
}

/// The power goes off for all disks. One may lose it a moment before the others, but none of them
/// goes on after the first one was looked at.
pub(super) fn pull_the_plug(disks: &[FakeDisk], random: &mut Random) -> Vec<FakeDisk> {
    for disk in disks {
        if !disk.power_is_off() {
            disk.plan(Fault::PowerCut(1));
        }
    }
    let cut = |disk: &FakeDisk| disk.after_power_cut(random.next());
    disks.iter().map(cut).collect()
}

pub(super) fn partition_key(number: usize) -> Key {
    match number {
        0..12 => format!("user{number}").into_bytes(),
        12 => ODD_GROUP.into(),
        _ => odd_key(number - 13),
    }
}

pub(super) const GROUPS: usize = 24;
const NAMES: usize = 6;

impl World {
    /// In every second one, the disks are nearly full.
    pub(super) fn new(seed: u64, count: usize) -> Self {
        let mut random = Random(seed);
        let limit = |_| match seed % 2 {
            0 => NO_LIMIT,
            _ => Some(NEARLY_FULL + random.below(1 << 20) as u64),
        };
        Self {
            limits: (0..count).map(limit).collect(),
            disks: (0..count as u64)
                .map(|at| FakeDisk::new(seed * 100 + at))
                .collect(),
            seed,
            random,
            collections: Story::default(),
            sure: Model::new(),
            maybe: Vec::new(),
            versions: BTreeMap::new(),
            count: 0,
            seen: Seen::default(),
        }
    }

    /// The same on copies of the disks, which nobody may have open.
    pub(super) fn copy(&self) -> Self {
        Self {
            disks: self.disks.iter().map(FakeDisk::after_kill).collect(),
            limits: self.limits.clone(),
            random: self.random.clone(),
            collections: self.collections.clone(),
            sure: self.sure.clone(),
            maybe: self.maybe.clone(),
            versions: self.versions.clone(),
            seen: Seen::default(),
            ..*self
        }
    }

    pub(super) async fn open(&self) -> Database {
        let options = some_cache(self.seed);
        let database = open_with(&self.disks, &self.limits, WITH_RESERVE, options).await;
        database.unwrap()
    }

    fn name(&mut self) -> String {
        format!("collection {}", self.random.below(NAMES))
    }

    pub(super) async fn create(&mut self, database: &Database) {
        let name = self.name();
        let keys = [Keys::Plain, Keys::WithPartition, Keys::WithPartition][self.random.below(3)];
        let result = self.collections.create_in(database, &name, keys).await;
        self.seen.created += usize::from(result.is_ok());
    }

    pub(super) async fn delete(&mut self, database: &Database) -> Result<bool, Error> {
        let name = self.name();
        let result = self.collections.delete_in(database, &name).await;
        self.seen.deleted += usize::from(matches!(result, Ok(true)));
        result
    }

    /// One commit with one partition key, in all of the collections that there are.
    pub(super) async fn commit(&mut self, database: &Database) {
        let group = self.random.below(GROUPS);
        self.commit_to(database, group).await;
    }

    /// The same with the partition key that has this number.
    pub(super) async fn commit_to(&mut self, database: &Database, group: usize) {
        let all = database.collections();
        if all.is_empty() {
            return;
        }
        let first = partition_key(group);
        let mut changes = Changes::new();
        let mut changed = Changed::new();
        let mut copied = BTreeSet::new();
        for _ in 0..=self.random.below(6) {
            let collection = &all[self.random.below(all.len())];
            let second = odd_key(self.random.below(5));
            let address = address_in(collection, &first, &second);
            let key = address.key_in(collection.entry()).unwrap();
            copied.remove(&key);
            if self.random.chance(25) {
                changes.delete(collection, address).unwrap();
                changed.insert(key, None);
                continue;
            }
            self.count += 1;
            let most = [40, 700, 3000, 3 * BIG][self.random.below(4)];
            let size = self.random.below(most);
            let mut value = format!("{} {}", self.count, collection.name()).into_bytes();
            value.resize(value.len().max(size), self.count as u8);
            let result = if self.random.chance(25) {
                // It can be uploaded for another address first, which may be on another disk.
                let other = partition_key(self.random.below(GROUPS));
                let for_other = address_in(collection, &other, &second);
                let Ok(upload) = collection.upload(for_other, &value[..], None).await else {
                    continue;
                };
                let [here, there] = [&first, &other].map(|key| store_of(database, key).ok());
                if here != there && value.len() >= SMALL.most_small {
                    copied.insert(key.clone());
                }
                changes.set_uploaded(collection, address, upload)
            } else {
                changes.set(collection, address, value.clone())
            };
            result.unwrap();
            changed.insert(key, Some(value));
        }
        if changed.is_empty() {
            return;
        }
        let check = match self.random.chance(40) {
            true => self.check(&all, &first, &mut changes).await,
            false => None,
        };
        let holds = check.as_ref().is_none_or(|(_, holds)| *holds);
        let mut unclear = all.iter().filter(|one| one.entry().is_closing);
        let is_unclear = unclear.any(|one| {
            let mut keys = changed.keys().chain(check.as_ref().map(|(key, _)| key));
            keys.any(|key| number_in(key) == one.entry().number)
        });
        let needs_room = changed.values().any(Option::is_some);
        match database.commit(changes).await {
            Err(Error::Unavailable) if is_unclear => self.seen.unclear += 1,
            Ok(()) | Err(Error::ResultUnknown(_)) if is_unclear => {
                panic!("the collection can be deleted already")
            }
            Err(Error::Changed) if !holds => self.seen.changed += 1,
            Ok(()) | Err(Error::ResultUnknown(_)) if !holds => {
                panic!("it was based on something else")
            }
            Ok(()) => {
                self.seen.saved += 1;
                self.seen.checked += usize::from(check.is_some());
                self.seen.copied += copied.len();
                let values = changed.values().flatten();
                let large = values.filter(|value| value.len() >= SMALL.most_small);
                self.seen.large += large.count();
                apply(&mut self.sure, changed);
            }
            Err(Error::ResultUnknown(_)) => {
                self.seen.unknown += 1;
                self.maybe.push(changed);
            }
            // Nothing has changed. Deleting always works.
            Err(Error::StoreFull(_)) if needs_room => self.seen.full += 1,
            Err(Error::NotSaved(_) | Error::Io(_)) => self.seen.refused += 1,
            Err(Error::Unavailable) => {
                self.seen.refused += 1;
                // Its disk is missing or has failed before.
                let store = store_of(database, &first).ok();
                let mut stores = database.stores().into_iter();
                let store = store.and_then(|number| stores.find(|store| store.store == number));
                assert!(store.is_none_or(|store| store.is_stopped));
            }
            Err(error) => panic!("{error}"),
        }
    }

    /// Adds a check for one object with this partition key. Its version is the current one, or was read
    /// some time ago. Gives its key and whether the check holds.
    async fn check(
        &mut self,
        all: &[Collection],
        first: &Key,
        changes: &mut Changes,
    ) -> Option<(Key, bool)> {
        let known = self.versions.iter().filter_map(|(key, seen)| {
            let (number, address) = read_back(key)?;
            let collection = all.iter().find(|one| one.entry().number == number)?;
            (address.partition_key() == *first).then_some((collection, address, key, seen))
        });
        let known: Vec<_> = known.collect();
        if known.is_empty() {
            return None;
        }
        let (collection, address, key, seen) = known[self.random.below(known.len())];
        let now = collection.get_with_version(address).await.ok()?;
        let now = now.map(|(value, version)| (version, value.to_vec()));
        let holds = now.as_ref().is_some_and(|(version, _)| *version == seen.0);
        assert!(
            !holds || now.as_ref() == Some(seen),
            "a version of two values"
        );
        let (version, holds) = match now {
            Some((version, _)) if self.random.chance(50) => (version, true),
            _ => (seen.0, holds),
        };
        changes.check(collection, address, version).unwrap();
        Some((key.clone(), holds))
    }

    /// Reads one object. A commit that is not certain cannot be seen.
    pub(super) async fn read(&mut self, database: &Database, can_be_missing: bool) {
        let first = partition_key(self.random.below(GROUPS));
        let second = odd_key(self.random.below(5));
        for collection in database.collections() {
            let address = address_in(&collection, &first, &second);
            let key = address.key_in(collection.entry()).unwrap();
            let found = match collection.get_with_version(address).await {
                Ok(Some((value, version))) => {
                    let value = value.to_vec();
                    self.versions.insert(key.clone(), (version, value.clone()));
                    Some(value)
                }
                Ok(None) => None,
                Err(Error::Unavailable) if can_be_missing => continue,
                Err(error) => panic!("{error}"),
            };
            let is_right = found.as_ref() == self.sure.get(&key);
            // If this opening is the first one after an unknown result, both are possible.
            let mut maybe = self.maybe.iter().filter_map(|changed| changed.get(&key));
            let is_possible = can_be_missing && maybe.any(|value| *value == found);
            assert!(
                is_right || is_possible,
                "{} {}",
                collection.name(),
                key.escape_ascii()
            );
        }
    }

    /// Opens the database without threads and compares everything that is on the disks with the
    /// model.
    pub(super) fn inspect(&mut self) {
        let quiet = Quiet::open(&self.disks, false).unwrap();
        self.collections.after_opening(&quiet.collections());
        let numbers: BTreeSet<_> = quiet.collections().iter().map(|one| one.number).collect();
        // Only what was deleted is gone. The list was compared before.
        self.sure.retain(|key, _| numbers.contains(&number_in(key)));
        for changed in &mut self.maybe {
            changed.retain(|key, _| numbers.contains(&number_in(key)));
        }
        let mut found = Model::new();
        for (at, (store, _)) in quiet.stores.iter().enumerate() {
            check_slots(store);
            for (key, object) in objects(store) {
                let (number, address) = read_back(&key).expect("only addresses are saved");
                assert!(numbers.contains(&number), "a collection is not in the list");
                let expected = quiet.table.find(address.partition_key()).unwrap();
                assert_eq!(at, expected, "an object is on the wrong disk");
                found.insert(key, object.to_vec());
            }
        }
        for changed in std::mem::take(&mut self.maybe) {
            let is_new = |(key, value): (&Key, &Option<Vec<u8>>)| found.get(key) == value.as_ref();
            // If not all of it is there, nothing of it can be. That is checked below.
            if changed.iter().all(is_new) {
                self.seen.unknown_but_there += 1;
                apply(&mut self.sure, changed);
            }
        }
        let keys: BTreeSet<_> = found.keys().chain(self.sure.keys()).collect();
        for key in keys {
            let [found, expected] = [&found, &self.sure].map(|model| model.get(key));
            // The values are too long for a message.
            let start = |value: Option<&Vec<u8>>| {
                value.map(|value| value[..value.len().min(20)].escape_ascii().to_string())
            };
            assert!(
                found == expected,
                "{} is {:?} instead of {:?}",
                key.escape_ascii(),
                start(found),
                start(expected)
            );
        }
    }

    /// Opens the database without one of its disks. What can be read is right, and it can be changed.
    async fn leave_one_out(&mut self) {
        let left_out = self.random.below(self.disks.len());
        self.leave_out(left_out).await;
    }

    pub(super) async fn leave_out(&mut self, left_out: usize) {
        let (mut some, mut limits) = (self.disks.clone(), self.limits.clone());
        some.remove(left_out);
        limits.remove(left_out);
        let options = Options {
            without_missing: true,
            ..some_cache(self.seed)
        };
        let database = open_with(&some, &limits, WITH_RESERVE, options).await;
        let database = database.unwrap();
        self.seen.left_out += 1;
        assert_eq!(database.missing().len(), 1);
        self.collections
            .after_opening_some(&database.router.collections().all());
        for _ in 0..10 {
            self.read(&database, true).await;
            // What is not certain can be there or not, so nothing is changed on top of it.
            if self.maybe.is_empty() {
                self.commit(&database).await;
            }
        }
        let result = database.create_collection("too early", Keys::Plain).await;
        assert!(matches!(result, Err(Error::Missing(_))));
        let result = self.delete(&database).await;
        assert!(matches!(result, Err(Error::Missing(_))));
        database.close().await;
    }

    /// After some time, nothing of the deleted collections is on any disk.
    pub(super) async fn clear_out(&mut self) {
        let database = self.open().await;
        database.compact().await.unwrap();
        database.close().await;
        let quiet = Quiet::open(&self.disks, false).unwrap();
        let numbers: BTreeSet<_> = quiet.collections().iter().map(|one| one.number).collect();
        for (store, _) in &quiet.stores {
            let all = everything(store.shared()).into_iter();
            for (key, _) in all {
                assert!(numbers.contains(&number_in(&key)), "a deleted object");
            }
        }
        drop(quiet);
        self.inspect();
    }

    /// One of the disks fails in one of the next steps.
    fn plan_fault(&mut self, most: usize) {
        let step = 1 + self.random.below(most) as u64;
        let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
        let fault = faults[self.random.below(4)](step);
        self.disks[self.random.below(self.disks.len())].plan(fault);
    }

    async fn live(&mut self) {
        let database = self.open().await;
        self.collections
            .after_opening(&database.router.collections().all());
        if self.random.chance(80) {
            self.plan_fault(400);
        }
        let before = self.seen.full;
        for _ in 0..self.random.below(90) {
            match self.random.below(100) {
                0..8 => self.create(&database).await,
                8..11 => drop(self.delete(&database).await),
                11..70 => self.commit(&database).await,
                70..94 => self.read(&database, false).await,
                94..97 => tokio::time::sleep(Duration::from_millis(3)).await,
                _ => drop(database.compact().await),
            }
        }
        self.seen.full_lives += usize::from(self.seen.full > before);
        if self.random.chance(30) {
            // Something goes wrong while a collection is deleted.
            self.plan_fault(12);
            let _ = self.delete(&database).await;
        }
        // The program ends in the middle of everything that goes on in the background.
        self.disks = match self.random.chance(70) {
            true => {
                let disks = pull_the_plug(&self.disks, &mut self.random);
                drop(database);
                disks
            }
            false => {
                database.close().await;
                pull_the_plug(&self.disks, &mut self.random)
            }
        };
    }
}

/// The number of the collection in a key.
fn number_in(key: &[u8]) -> CollectionNo {
    let (number, _) = read_back(key).expect("only addresses are saved");
    number
}

fn address_in<'a>(collection: &Collection, first: &'a Key, second: &'a Key) -> Address<'a> {
    match collection.keys() {
        Keys::Plain => first.into(),
        Keys::WithPartition => (first, second).into(),
    }
}

fn apply(model: &mut Model, changed: Changed) {
    for (key, value) in changed {
        match value {
            Some(value) => drop(model.insert(key, value)),
            None => drop(model.remove(&key)),
        }
    }
}

fn run(seed: u64) -> Seen {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    let runtime = builder.enable_time().build().unwrap();
    let mut world = World::new(seed, 1 + seed as usize / 2 % 3);
    for _ in 0..6 {
        runtime.block_on(world.live());
        if world.disks.len() > 1 && world.random.chance(30) {
            runtime.block_on(world.leave_one_out());
        }
        world.inspect();
    }
    runtime.block_on(world.clear_out());
    world.seen
}

/// `WORLDS=<first>..<last>` says which seeds to use, if not the usual ones. The threads of the
/// database are not the same every time, so a seed that has failed may not fail again.
#[test]
fn a_database_is_the_same_as_a_simple_model() {
    const THREADS: u64 = 12;
    let seeds = match std::env::var("WORLDS") {
        Ok(seeds) => {
            let (first, last) = seeds.split_once("..").expect("two numbers");
            first.parse().unwrap()..last.parse().unwrap()
        }
        Err(_) => 0..120,
    };
    let start = |thread: u64| {
        let seeds = seeds.clone().filter(|seed| seed % THREADS == thread);
        seeds.fold([0; 14], |sum, seed| {
            let seen = std::panic::catch_unwind(|| run(seed));
            let seen = seen.unwrap_or_else(|_| panic!("seed {seed} failed, see above"));
            std::array::from_fn(|at| sum[at] + seen.all()[at])
        })
    };
    let seen = thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|thread| scope.spawn(move || start(thread)))
            .collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 14], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!(
        "saved, refused, unknown, but there, created, deleted, left out, unclear, large, copied, \
         full, lives, checked, changed:\n{seen:?}"
    );
    // All of this has to happen, but not always equally often.
    assert!(seen.iter().all(|&count| count > 2), "{seen:?}");
    let [.., large, copied, full, full_lives, checked, changed] = seen;
    let lives = 6 * (seeds.end - seeds.start) as usize;
    assert!(large > 4 * lives && copied > lives / 3 && full > 3 * lives && full_lives > lives / 6);
    assert!(checked > lives && changed > lives / 4);
}
