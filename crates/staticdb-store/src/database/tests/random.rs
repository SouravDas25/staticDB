//! A whole database against a simple model: collections are created, commits change several objects
//! in several of them, partitions move, disks are added, emptied and left out, and every life ends in
//! a crash. In most of them, a disk fails before that.

use std::collections::{BTreeMap, BTreeSet};

use super::collections::{Quiet, Story};
use super::*;
use staticdb_disk::testing::{check_slots, objects};
use staticdb_types::Key;
use staticdb_types::testing::{ODD_GROUP, Random, odd_key};

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

/// What the disks have to have: the bytes for each key that a disk knows.
type Model = BTreeMap<Key, Vec<u8>>;
/// The same for one commit. `None` means that the object was deleted.
type Changed = BTreeMap<Key, Option<Vec<u8>>>;

#[derive(Debug, Clone, Copy, Default)]
struct Seen {
    saved: usize,
    refused: usize,
    unknown: usize,
    unknown_but_there: usize,
    created: usize,
    moved: usize,
    added: usize,
    emptied: usize,
    left_out: usize,
}

impl Seen {
    const fn all(self) -> [usize; 9] {
        [
            self.saved,
            self.refused,
            self.unknown,
            self.unknown_but_there,
            self.created,
            self.moved,
            self.added,
            self.emptied,
            self.left_out,
        ]
    }
}

struct World {
    disks: Vec<FakeDisk>,
    seed: u64,
    random: Random,
    collections: Story,
    sure: Model,
    /// Nobody knows whether these commits were saved. No two of them have the same keys, because a
    /// store with such a commit takes no others.
    maybe: Vec<Changed>,
    /// Goes into every value, so that no two are the same.
    count: u64,
    seen: Seen,
}

/// The number of the store on this disk, if there is one.
fn store_no(disk: &FakeDisk) -> Option<u32> {
    let names = disk.list("").unwrap();
    names.iter().any(|name| name == "STORE").then(|| {
        let bytes = disk.read("STORE");
        u32::from_le_bytes(bytes[32..36].try_into().unwrap())
    })
}

/// The power goes off for all disks. One may lose it a moment before the others, but none of them
/// goes on after the first one was looked at.
pub(crate) fn pull_the_plug(disks: &[FakeDisk], random: &mut Random) -> Vec<FakeDisk> {
    for disk in disks {
        if !disk.power_is_off() {
            disk.plan(Fault::PowerCut(1));
        }
    }
    let cut = |disk: &FakeDisk| disk.after_power_cut(random.next());
    disks.iter().map(cut).collect()
}

fn partition_key(number: usize) -> Key {
    match number {
        0..12 => format!("user{number}").into_bytes(),
        12 => ODD_GROUP.into(),
        _ => odd_key(number - 13),
    }
}

const GROUPS: usize = 24;
const NAMES: usize = 6;

impl World {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let count = 1 + random.below(3) as u64;
        Self {
            disks: (0..count)
                .map(|at| FakeDisk::new(seed * 100 + at))
                .collect(),
            seed,
            random,
            collections: Story::default(),
            sure: Model::new(),
            maybe: Vec::new(),
            count: 0,
            seen: Seen::default(),
        }
    }

    fn name(&mut self) -> String {
        format!("collection {}", self.random.below(NAMES))
    }

    async fn create(&mut self, database: &Database) {
        let name = self.name();
        let keys = [Keys::Plain, Keys::WithPartition, Keys::WithPartition][self.random.below(3)];
        let result = self.collections.create_in(database, &name, keys).await;
        self.seen.created += usize::from(result.is_ok());
    }

    /// One commit with one partition key, in all of the collections that there are.
    async fn commit(&mut self, database: &Database) {
        let all = database.collections();
        if all.is_empty() {
            return;
        }
        let first = partition_key(self.random.below(GROUPS));
        let mut changes = Changes::new();
        let mut changed = Changed::new();
        for _ in 0..=self.random.below(6) {
            let collection = &all[self.random.below(all.len())];
            let second = odd_key(self.random.below(5));
            let address: Address<'_> = match collection.keys() {
                Keys::Plain => (&first).into(),
                Keys::WithPartition => (&first, &second).into(),
            };
            let key = address.key_in(collection.entry()).unwrap();
            if self.random.chance(25) {
                changes.delete(collection, address).unwrap();
                changed.insert(key, None);
                continue;
            }
            self.count += 1;
            let most = [40, 700, 3000, 2 * BIG][self.random.below(4)];
            let size = self.random.below(most);
            let mut value = format!("{} {}", self.count, collection.name()).into_bytes();
            value.resize(value.len().max(size), self.count as u8);
            let result = if self.random.chance(20) {
                // It can be on another disk by the time of the commit.
                match collection.upload(address, &value[..], None).await {
                    Ok(upload) => {
                        changes.set_uploaded(collection, address, upload, DataType::Block)
                    }
                    Err(_) => continue,
                }
            } else {
                changes.set(collection, address, value.clone(), DataType::Block)
            };
            result.unwrap();
            changed.insert(key, Some(value));
        }
        if changed.is_empty() {
            return;
        }
        match database.commit(changes).await {
            Ok(()) => {
                self.seen.saved += 1;
                apply(&mut self.sure, changed);
            }
            Err(Error::ResultUnknown(_)) => {
                self.seen.unknown += 1;
                self.maybe.push(changed);
            }
            // Nothing has changed.
            Err(Error::NotSaved(_) | Error::Unavailable | Error::Io(_)) => self.seen.refused += 1,
            Err(error) => panic!("{error}"),
        }
    }

    /// Reads one object. A commit that is not certain cannot be seen.
    async fn read(&mut self, database: &Database, can_be_missing: bool) {
        let first = partition_key(self.random.below(GROUPS));
        let second = odd_key(self.random.below(5));
        for collection in database.collections() {
            let address: Address<'_> = match collection.keys() {
                Keys::Plain => (&first).into(),
                Keys::WithPartition => (&first, &second).into(),
            };
            let key = address.key_in(collection.entry()).unwrap();
            let found = match collection.get(address).await {
                Ok(found) => found.map(|object| object.bytes.to_vec()),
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

    /// Empties a disk. If that works, the database goes on without it.
    async fn empty_one(&mut self, database: &Database) {
        if database.stores().len() < 2 {
            return;
        }
        let at = self.random.below(self.disks.len());
        let Some(number) = store_no(&self.disks[at]) else {
            return;
        };
        let limit = Duration::from_millis(3000);
        // The caller can stop waiting at any time. Then a part of the data has moved.
        if let Ok(Ok(())) = tokio::time::timeout(limit, database.drain(number)).await {
            self.seen.emptied += 1;
        }
    }

    /// Opens the database without threads and compares everything that is on the disks with the
    /// model. Disks that no longer belong to it are gone after that.
    fn inspect(&mut self) {
        let newest = self.disks.iter().filter_map(|disk| {
            let bytes = store_no(disk).map(|_| disk.read("STORE"))?;
            Some(crate::members::StoreFile::read(&bytes).unwrap().1)
        });
        let newest = newest.max_by_key(|file| file.members.version);
        if let Some(file) = newest.filter(|file| file.members.version > 0) {
            let numbers: BTreeSet<_> = file.members.stores.iter().map(|store| store.0).collect();
            self.disks
                .retain(|disk| store_no(disk).is_none_or(|number| numbers.contains(&number)));
        }
        let quiet = Quiet::open(&self.disks, false).unwrap();
        self.collections.after_opening(&quiet.collections);
        let mut found = Model::new();
        for (store, _) in &quiet.stores {
            check_slots(store);
            for (key, object) in objects(store) {
                let before = found.insert(key, object.bytes.to_vec());
                assert!(before.is_none(), "an object is on two disks");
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
        let numbers: BTreeSet<_> = quiet
            .collections
            .all()
            .iter()
            .map(|one| one.number)
            .collect();
        for key in found.keys() {
            let (number, _) = crate::address::read_back(key).expect("only addresses are saved");
            assert!(numbers.contains(&number), "a collection is not in the list");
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

    /// Opens the database without one of its disks. What can be read is right.
    async fn leave_one_out(&mut self) {
        let mut some = self.disks.clone();
        some.remove(self.random.below(some.len()));
        let options = Options {
            without_missing: true,
            ..some_cache(self.seed)
        };
        let Ok(database) = open(&some, options).await else {
            // The other one had never become a part of it, or the emptied one is still there.
            return;
        };
        self.seen.left_out += 1;
        for _ in 0..10 {
            self.read(&database, true).await;
        }
        if !database.missing().is_empty() {
            let result = database.create_collection("too early", Keys::Plain).await;
            assert!(matches!(result, Err(Error::Missing(_))));
        }
        database.close().await;
    }

    async fn live(&mut self) {
        if self.disks.len() < 4 && self.random.chance(40) {
            let new = FakeDisk::new(self.random.next());
            self.disks.push(new);
            self.seen.added += 1;
        }
        let database = open(&self.disks, some_cache(self.seed)).await.unwrap();
        self.collections
            .after_opening(database.router.collections());
        if self.random.chance(80) {
            let step = 1 + self.random.below(400) as u64;
            let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
            let fault = faults[self.random.below(4)](step);
            self.disks[self.random.below(self.disks.len())].plan(fault);
        }
        let shares = |database: &Database| -> Vec<f64> {
            let stores = database.stores();
            stores.iter().map(|store| store.share).collect()
        };
        let before = shares(&database);
        for _ in 0..self.random.below(90) {
            match self.random.below(100) {
                0..8 => self.create(&database).await,
                8..70 => self.commit(&database).await,
                70..94 => self.read(&database, false).await,
                94..97 => tokio::time::sleep(Duration::from_millis(3)).await,
                97..99 => drop(database.compact().await),
                _ => self.empty_one(&database).await,
            }
        }
        self.seen.moved += usize::from(shares(&database) != before);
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
    let mut world = World::new(seed);
    for _ in 0..6 {
        runtime.block_on(world.live());
        if world.disks.len() > 1 && world.random.chance(30) {
            runtime.block_on(world.leave_one_out());
        }
        world.inspect();
    }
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
        seeds.fold([0; 9], |sum, seed| {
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
        seen.fold([0; 9], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!(
        "saved, refused, unknown, but there, created, moved, added, emptied, left out:\n{seen:?}"
    );
    // All of this has to happen, but not always equally often.
    assert!(seen.iter().all(|&count| count > 2), "{seen:?}");
}
