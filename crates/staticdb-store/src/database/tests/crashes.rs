//! Commits over several stores, with crashes, broken disks and missing stores.
//!
//! Every commit also sets a key of its own in each of its stores. So it can be seen for each
//! store whether the commit is there, and it has to be the same in all of them.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

use tokio::sync::oneshot;

use super::super::*;
use crate::mover::{Choice, Chooser};
use crate::opening::{Opened, open_stores};
use crate::partitions::Table;
use crate::placement::ByRoom;
use crate::router::lock;
use staticdb_disk::testing::{
    Answer, Change, NO_LIMIT, Objects, SMALL, Waiting, check_readers, check_slots, objects, read,
    waiting, with_cache,
};
use staticdb_disk::{OpenStore, Ticket, Transfer};
use staticdb_files::fake::{FakeDisk, Fault};
use staticdb_joint::{JointHead, JointNo, Reply, Then, Wake};
use staticdb_types::testing::{ODD_GROUP, Random, in_group, odd_key};
use staticdb_types::{DataType, HashRange, Key, KeyHash, Partition};

/// How many keys the commits share.
const KEYS: usize = 60;

/// Some of them are not text, and some of those are in one group.
fn key(number: usize) -> Key {
    match number {
        0..40 => Key::from(format!("key{number}").as_bytes()),
        40..50 => odd_key(number - 40),
        _ => in_group(ODD_GROUP, odd_key(number - 50)),
    }
}

/// What the caller of a commit was told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Told {
    Saved,
    NotSaved,
    /// It got no answer, or was told that nobody knows.
    Unknown,
}

struct Commit {
    changes: Changes,
    /// The key of its own in each store.
    marks: Vec<(usize, String)>,
    result: oneshot::Receiver<Result<(), Error>>,
    told: Told,
}

/// A few stores without threads. Each step is done by hand.
struct Stores {
    disks: Vec<FakeDisk>,
    /// The stores that are there, and which disk each of them is on.
    stores: Vec<(usize, OpenStore)>,
    queues: Vec<VecDeque<Waiting>>,
    /// A move changes it at the moment when readers can see it.
    table: Arc<Mutex<Table>>,
    /// The range that is moving, and how that ends.
    moving: Option<(HashRange, oneshot::Receiver<Result<(), Error>>)>,
    /// How many moves were finished.
    moved: usize,
    last_joint: JointNo,
    /// All commits since the last check, in the order in which they were started.
    commits: Vec<Commit>,
    /// What everything has to be, not counting `commits`.
    objects: Objects,
    names: u64,
    /// It decides how much they keep in their caches.
    seed: u64,
}

fn source(disk: &FakeDisk) -> Source {
    let disk = disk.clone();
    Source {
        name: "disk".to_owned(),
        open: Box::new(move || Ok(Arc::new(disk))),
        limit: NO_LIMIT,
    }
}

fn open(disks: &[FakeDisk], missing: Option<usize>, seed: u64) -> Result<Opened, Error> {
    let there = disks
        .iter()
        .enumerate()
        .filter(|(at, _)| Some(*at) != missing);
    let sources = there.map(|(_, disk)| source(disk)).collect();
    open_stores(sources, with_cache(SMALL, seed), &ByRoom, true)
}

/// This also fails if a store has only a part of a partition.
fn table(opened: &Opened) -> Arc<Mutex<Table>> {
    let stores = opened.stores.iter();
    let stores = stores.map(|(store, _)| (store.number(), store.territory()));
    let table = Table::new(stores, opened.missing.is_empty()).unwrap();
    Arc::new(Mutex::new(table))
}

impl Stores {
    fn new(count: usize, seed: u64) -> Self {
        let disks: Vec<_> = (0..count as u64)
            .map(|at| FakeDisk::new(seed + at))
            .collect();
        let opened = open(&disks, None, seed).unwrap();
        Self {
            table: table(&opened),
            queues: disks.iter().map(|_| VecDeque::new()).collect(),
            stores: opened
                .stores
                .into_iter()
                .map(|(store, _)| store)
                .enumerate()
                .collect(),
            moving: None,
            moved: 0,
            last_joint: JointNo {
                opening: opened.opening,
                count: 0,
            },
            disks,
            commits: Vec::new(),
            objects: Objects::new(),
            names: 0,
            seed,
        }
    }

    fn store(&mut self, at: usize) -> Option<&mut OpenStore> {
        let mut stores = self.stores.iter_mut();
        stores.find(|(disk, _)| *disk == at).map(|(_, store)| store)
    }

    /// Which disk this key is on.
    fn place(&self, key: &[u8]) -> Option<usize> {
        let partition = Partition::of(self.hash(key));
        let store = lock(&self.table).find(partition).ok()?;
        Some(self.stores[store].0)
    }

    fn hash(&self, key: &[u8]) -> KeyHash {
        self.stores[0].1.shared().hasher().hash(key)
    }

    /// Whether commits to this key have to wait.
    fn is_closed(&self, key: &[u8]) -> bool {
        let moving = self.moving.as_ref();
        moving.is_some_and(|(range, _)| range.contains(self.hash(key)))
    }

    /// A key that is on this disk and was never used before, unless the store has too few keys.
    fn new_key(&mut self, at: usize) -> Option<String> {
        for _ in 0..500 {
            self.names += 1;
            let key = format!("mark{}", self.names);
            if self.place(key.as_bytes()) == Some(at) && !self.is_closed(key.as_bytes()) {
                return Some(key);
            }
        }
        None
    }

    /// Starts a commit with random changes in these stores.
    fn start(&mut self, places: &[usize], random: &mut Random) {
        let marks = places.iter().map(|&at| Some((at, self.new_key(at)?)));
        let marks: Vec<_> = marks.collect::<Vec<_>>().into_iter().flatten().collect();
        if marks.is_empty() {
            return;
        }
        let places: Vec<_> = marks.iter().map(|(at, _)| *at).collect();
        let mut changes = Changes::new();
        for _ in 0..random.below(8) {
            let key = key(random.below(KEYS));
            let is_here = self.place(&key).is_some_and(|at| places.contains(&at));
            if !is_here || self.is_closed(&key) {
                continue;
            }
            let size = match random.below(10) {
                0..7 => random.below(300),
                7..9 => random.below(3000),
                _ => 8000 + random.below(60_000),
            };
            if random.chance(20) {
                changes.delete(&key).unwrap();
            } else {
                let value = random.bytes(size);
                changes.set(&key, value, DataType::Block).unwrap();
            }
        }
        for (_, mark) in &marks {
            changes.set(mark, *b"here", DataType::Block).unwrap();
        }

        let (reply, mut result) = oneshot::channel();
        let all = changes.clone();
        let parts = changes.split(|key| self.place(key).unwrap());
        let mut written = Vec::new();
        for (at, mut part) in parts {
            if let Err(error) = write_large(self.store(at).unwrap(), &mut part) {
                let (reply, failed) = oneshot::channel();
                reply.send(Err(error)).unwrap();
                result = failed;
                written.clear();
                break;
            }
            written.push((at, part));
        }
        if let [_] = written[..] {
            let (at, changes) = written.remove(0);
            let ticket = Ticket::Own(reply);
            self.queues[at].push_back(waiting(changes, ticket));
        } else if !written.is_empty() {
            self.start_joint(written, reply, None);
        }
        self.commits.push(Commit {
            changes: all,
            marks,
            result,
            told: Told::Unknown,
        });
    }

    fn start_joint(&mut self, parts: Vec<(usize, Changes)>, reply: Reply, then: Option<Then>) {
        self.last_joint.count += 1;
        let numbers = parts.iter().map(|(at, _)| {
            let mut stores = self.stores.iter();
            let store = stores.find(|(disk, _)| disk == at);
            store.unwrap().1.shared().store_no()
        });
        let head = JointHead {
            number: self.last_joint,
            stores: numbers.collect(),
        };
        let wake = parts.iter().map(|_| Arc::new(|| {}) as Wake).collect();
        let tickets = Ticket::joint(head, wake, reply, then);
        for ((at, changes), ticket) in parts.into_iter().zip(tickets) {
            self.queues[at].push_back(waiting(changes, ticket));
        }
    }

    /// Starts to move a random range from one store to another. Only one moves at a time.
    fn start_move(&mut self, random: &mut Random) {
        if self.moving.is_some() || self.stores.len() < 2 {
            return;
        }
        let from = random.below(self.stores.len());
        let to = (from + 1 + random.below(self.stores.len() - 1)) % self.stores.len();
        let shared = |at: usize| Arc::clone(self.stores[at].1.shared());
        let (old, new) = (shared(from), shared(to));
        let most = if random.chance(20) { u16::MAX } else { 1300 };
        let chooser = Chooser {
            from: 0,
            territories: &[old.territory(), new.territory()],
            avoid: &staticdb_types::Ranges::default(),
            place: |_| Some(1),
        };
        let Choice::Move(first, _) = chooser.first() else {
            return;
        };
        let range = chooser.with_next(first, 1, most);
        let Ok(mut step) = Transfer::new(&old, &new) else {
            return;
        };
        let Ok((range, _)) = step.prepare(range, 5000, 30_000) else {
            return;
        };
        // Commits that were started before are done first.
        for _ in 0..100 {
            let (disk, store) = &self.stores[from];
            if self.queues[*disk].is_empty() && !store.has_pending() {
                break;
            }
            for at in 0..self.stores.len() {
                self.work(self.stores[at].0, random);
            }
        }
        let (disk, store) = &self.stores[from];
        if !self.queues[*disk].is_empty() || store.has_pending() {
            return;
        }
        let Ok([give, take]) = step.copy(range) else {
            return;
        };
        let (reply, result) = oneshot::channel();
        let table = Arc::clone(&self.table);
        let partitions = range.partitions().expect("only whole partitions move");
        let then = move || lock(&table).give(partitions, to);
        let parts = vec![(self.stores[from].0, give), (self.stores[to].0, take)];
        self.start_joint(parts, reply, Some(Box::new(then)));
        self.moving = Some((range, result));
    }

    /// Does one piece of the work of a store. The order is up to chance.
    fn work(&mut self, at: usize, random: &mut Random) {
        let mut queue = std::mem::take(&mut self.queues[at]);
        let Some(store) = self.store(at) else { return };
        match random.below(20) {
            0 => drop(store.shared().save_full_table()),
            1 => {
                // Merging can fail at any time.
                if let Ok(file) = store.shared().open_file() {
                    let _ = store.shared().merge_tables(&mut [file], None);
                }
            }
            2 => drop(store.save_note()),
            3 if random.chance(20) => drop(store.save_early()),
            4..7 => store.settle(),
            _ => {
                store.settle();
                let count = random.below(4).min(queue.len());
                let mut result = Ok(());
                while result.is_ok() && store.must_wait() && !store.shared().is_stopped() {
                    if store.must_wait_for_others() {
                        self.queues[at] = queue;
                        return self.listen();
                    }
                    result = store.shared().save_full_table();
                }
                let group = queue.drain(..count).collect();
                match result {
                    Ok(()) => store.save(group),
                    Err(error) => store.refuse(group, &Error::NotSaved(Arc::new(error))),
                }
            }
        }
        self.queues[at] = queue;
        self.listen();
    }

    /// Starts commits in these stores and works on them, until the power goes off.
    fn random_work(&mut self, there: &[usize], steps: usize, random: &mut Random) {
        for _ in 0..steps {
            if random.chance(5) {
                self.start_move(random);
            }
            if random.chance(25) {
                let chosen = there.iter().copied().filter(|_| random.chance(60));
                let mut places: Vec<_> = chosen.collect();
                if places.is_empty() {
                    places.push(there[random.below(there.len())]);
                }
                self.start(&places, random);
            }
            self.work(there[random.below(there.len())], random);
            if random.chance(3) {
                self.check_readers();
            }
            if self.disks.iter().any(FakeDisk::power_is_off) {
                break;
            }
        }
    }

    /// Whatever has moved, been saved or failed so far, readers find what the stores have.
    fn check_readers(&self) {
        for (_, store) in &self.stores {
            // Until everything is settled, readers do not see all of it, and some may be in doubt.
            if !store.has_pending() && !store.shared().is_stopped() {
                check_readers(store, (0..KEYS).map(key));
            }
        }
    }

    /// Notes what the callers were told.
    fn listen(&mut self) {
        if let Some((_, result)) = &mut self.moving
            && let Ok(result) = result.try_recv()
        {
            self.moved += usize::from(result.is_ok());
            if !matches!(result, Err(Error::ResultUnknown(_))) {
                self.moving = None;
            }
        }
        for commit in &mut self.commits {
            if let Ok(result) = commit.result.try_recv() {
                assert_eq!(commit.told, Told::Unknown);
                commit.told = match result {
                    Ok(()) => Told::Saved,
                    Err(Error::ResultUnknown(_)) => Told::Unknown,
                    Err(_) => Told::NotSaved,
                };
            }
        }
    }

    /// Works until nobody waits any more.
    fn finish(&mut self, random: &mut Random) {
        for round in 0.. {
            for at in 0..self.disks.len() {
                self.work(at, random);
            }
            let is_empty = self.queues.iter().all(VecDeque::is_empty);
            if is_empty && self.stores.iter().all(|(_, store)| !store.has_pending()) {
                break;
            }
            assert!(round < 3000, "the stores wait for each other");
        }
        self.listen();
        // Everybody has an answer by now, whatever went wrong.
        for commit in &mut self.commits {
            let error = commit.result.try_recv();
            assert_eq!(error.unwrap_err(), oneshot::error::TryRecvError::Closed);
        }
    }

    /// Compares what readers find with what it has to be. A commit is there completely or not
    /// at all, and what the caller was told is true.
    ///
    /// Gives how many commits are there although nobody was told so, and how many are not.
    fn check(&mut self) -> [usize; 2] {
        let mut found = Objects::new();
        for (_, store) in &self.stores {
            found.append(&mut objects(store));
            check_slots(store);
        }
        let mut unknown = [0; 2];
        for commit in std::mem::take(&mut self.commits) {
            let there: Vec<_> = commit
                .marks
                .iter()
                .map(|(_, mark)| found.contains_key(mark.as_bytes()))
                .collect();
            let is_there = there[0];
            assert!(
                there.iter().all(|other| *other == is_there),
                "half a commit is there: {:?}, {there:?}, {:?}",
                commit.marks,
                commit.told
            );
            match commit.told {
                Told::Saved => assert!(is_there, "a confirmed commit is missing"),
                Told::NotSaved => assert!(!is_there, "a commit is there that was not saved"),
                Told::Unknown => unknown[usize::from(!is_there)] += 1,
            }
            if is_there {
                apply(&mut self.objects, &commit.changes);
            }
        }
        // The values are too long for a message.
        let keys = found.keys().chain(self.objects.keys());
        let wrong: Vec<_> = keys
            .filter(|key| found.get(*key) != self.objects.get(*key))
            .collect();
        let name = |key: &&Key| key.escape_ascii().to_string();
        let missing = wrong.iter().filter(|key| !found.contains_key(**key));
        let missing: Vec<_> = missing.map(name).collect();
        let wrong: Vec<_> = wrong.iter().map(name).collect();
        assert!(wrong.is_empty(), "{wrong:?}, missing: {missing:?}");
        unknown
    }

    /// Opens the stores again on these disks.
    fn open_again(&mut self, disks: Vec<FakeDisk>, missing: Option<usize>) {
        self.stores.clear();
        self.queues.iter_mut().for_each(VecDeque::clear);
        let opened = open(&disks, missing, self.seed).unwrap();
        self.table = table(&opened);
        self.moving = None;
        let there = (0..disks.len()).filter(|at| Some(*at) != missing);
        let stores = opened.stores.into_iter().map(|(store, _)| store);
        self.stores = there.zip(stores).collect();
        self.last_joint = JointNo {
            opening: opened.opening,
            count: 0,
        };
        self.disks = disks;
    }

    /// Checks what can be read while a store is missing. Whatever is in doubt gives an error,
    /// and everything else is right. Gives of how many commits a part is in doubt.
    fn check_without(&mut self) -> usize {
        let mut in_doubt = 0;
        let mut newest = self.objects.clone();
        // Keys of commits about which nothing can be found out.
        let mut unsure = HashSet::new();
        for commit in &self.commits {
            // By now, a mark can be in another store, or in doubt because its range was moving.
            let marks = commit.marks.iter().map(|(_, mark)| mark.as_bytes());
            let there = marks.filter_map(|mark| Some(self.read(self.place(mark)?, mark)));
            let there: Vec<_> = there.collect();
            let certain = there.iter().flatten().map(Option::is_some);
            let certain: Vec<_> = certain.collect();
            assert!(certain.iter().all(|other| *other == certain[0]));
            in_doubt += usize::from(certain.len() < there.len());
            let keys = commit.changes.iter().map(|(key, _)| Key::from(key));
            match certain.first() {
                None => unsure.extend(keys),
                Some(true) => {
                    assert_ne!(commit.told, Told::NotSaved);
                    apply(&mut newest, &commit.changes);
                    for key in keys {
                        unsure.remove(&key);
                    }
                }
                Some(false) => assert_ne!(commit.told, Told::Saved),
            }
        }
        for key in (0..KEYS).map(key) {
            let Some(at) = self.place(&key) else { continue };
            match self.read(at, &key) {
                Ok(_) if unsure.contains(&key) => {}
                Ok(found) => {
                    let is_right = found.as_ref() == newest.get(&key);
                    assert!(is_right, "{}", key.escape_ascii());
                }
                Err(Error::Unavailable) => {
                    // Then nothing can be written there either.
                    let (_, store) = self.stores.iter().find(|(disk, _)| *disk == at).unwrap();
                    assert!(store.shared().is_stopped());
                }
                Err(error) => panic!("{error}"),
            }
        }
        in_doubt
    }

    /// Reads the way a program does.
    fn read(&self, at: usize, key: &[u8]) -> Result<Option<Object>, Error> {
        let (_, store) = self.stores.iter().find(|(disk, _)| *disk == at).unwrap();
        let shared = store.shared();
        let mut file = shared.open_file().unwrap();
        let found = match shared.get(key)? {
            Answer::Known(found) => found,
            Answer::OnDisk(search) => shared.search(&search, &mut file)?,
        };
        let Found::Here(value) = found.without_version() else {
            panic!("the table is wrong");
        };
        Ok(value.map(|value| read(value, &mut file)))
    }
}

fn write_large(store: &OpenStore, part: &mut Changes) -> Result<(), Error> {
    let shared = store.shared();
    let mut file = shared.open_file()?;
    let written = shared.write_large(part, &mut file)?;
    if !written.is_empty() {
        let flushed = shared.flush()?;
        for (key, value) in written {
            part.set_large(&key, value.after(&flushed))?;
        }
    }
    Ok(())
}

fn apply(objects: &mut Objects, changes: &Changes) {
    for (key, change) in changes.iter() {
        match change {
            Change::Set(object) => {
                objects.insert(Key::from(key), object.clone());
            }
            Change::Delete => {
                objects.remove(key);
            }
            Change::SetLarge(..) => panic!("the test keeps the whole value"),
        }
    }
}

/// Says which seed repeats a failure.
struct NameSeed(u64);

impl Drop for NameSeed {
    fn drop(&mut self) {
        if thread::panicking() {
            println!("it failed with ONLY_SEED={}", self.0);
        }
    }
}

/// How the program ends.
fn end(disks: &[FakeDisk], random: &mut Random) -> Vec<FakeDisk> {
    let power_cut = disks.iter().any(FakeDisk::power_is_off) || random.chance(70);
    let end = |disk: &FakeDisk| match power_cut {
        true => disk.after_power_cut(random.next()),
        false => disk.after_kill(),
    };
    disks.iter().map(end).collect()
}

/// Lives of a few stores that end in a crash each time. In some of them, a disk breaks.
fn random_lives(seeds: std::ops::Range<u64>) -> [usize; 9] {
    let mut seen = [0; 9];
    for seed in seeds {
        let _seed = NameSeed(seed);
        let mut random = Random(seed);
        let count = 2 + random.below(3);
        let mut stores = Stores::new(count, seed);
        for _ in 0..5 {
            let bad = random.below(count);
            let step = 1 + random.below(120) as u64;
            stores.disks[bad].plan(match random.below(8) {
                0..3 => Fault::PowerCut(step),
                3 => Fault::Fail(step),
                4 => Fault::Forget(step),
                5 => Fault::Broken(step),
                _ => Fault::None,
            });
            let all: Vec<_> = (0..count).collect();
            stores.random_work(&all, random.below(120), &mut random);
            let has_power = !stores.disks.iter().any(FakeDisk::power_is_off);
            if has_power && random.chance(50) {
                stores.finish(&mut random);
                seen[0] += 1;
            }
            seen[1] += stores
                .commits
                .iter()
                .filter(|commit| commit.told == Told::Saved)
                .count();
            seen[2] += stores
                .commits
                .iter()
                .filter(|commit| commit.told == Told::NotSaved)
                .count();

            let mut disks = end(&stores.disks, &mut random);
            while random.chance(30) {
                // One of them is not there for a while.
                let missing = random.below(count);
                stores.open_again(disks, Some(missing));
                let in_doubt = stores.check_without();
                seen[3] += 1;
                seen[4] += in_doubt;
                // The others can still be used, as far as nothing is in doubt.
                let there: Vec<_> = (0..count).filter(|at| *at != missing).collect();
                stores.random_work(&there, random.below(60), &mut random);
                disks = end(&stores.disks, &mut random);
            }
            stores.open_again(disks, None);
            let [there, gone] = stores.check();
            seen[5] += there;
            seen[6] += gone;
        }
        seen[7] += stores.objects.len();
        seen[8] += stores.moved;
    }
    seen
}

#[test]
fn commits_are_all_or_nothing_in_every_life() {
    if let Ok(seed) = std::env::var("ONLY_SEED") {
        let seed = seed.parse().unwrap();
        random_lives(seed..seed + 1);
        return;
    }
    let first: u64 = std::env::var("FIRST_SEED").map_or(0, |seed| seed.parse().unwrap());
    let count: u64 = std::env::var("SEEDS").map_or(100, |seeds| seeds.parse().unwrap());
    let seen = thread::scope(|scope| {
        let threads = [0, 1, 2, 3].map(|at| {
            let start = first + at * count;
            scope.spawn(move || random_lives(start..start + count))
        });
        threads.map(|thread| thread.join().unwrap())
    });
    println!("{seen:?}");
    let total = (0..9).map(|at| seen.iter().map(|seen| seen[at]).sum::<usize>());
    assert!(total.clone().all(|count| count > 50), "{seen:?}");
}
