//! Commits over several stores, with crashes, broken disks and missing stores.
//!
//! Every commit also sets a key of its own in each of its stores. So it can be seen for each
//! store whether the commit is there, and it has to be the same in all of them.

use std::collections::{BTreeMap, VecDeque};

use tokio::sync::oneshot;

use super::super::*;
use crate::disk::fake::{FakeDisk, Fault, Random};
use crate::joint::Wake;
use crate::object::DataType;
use crate::store::tests::{NO_LIMIT, Objects, SMALL, check_slots, objects, read, waiting};
use crate::store::{Answer, Store, Waiting};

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
    stores: Vec<(usize, Store)>,
    queues: Vec<VecDeque<Waiting>>,
    map: Map,
    last_joint: JointNo,
    /// All commits since the last check, in the order in which they were started.
    commits: Vec<Commit>,
    /// What everything has to be, not counting `commits`.
    objects: Objects,
    names: u64,
}

fn source(disk: &FakeDisk) -> Source {
    let disk = disk.clone();
    Source {
        name: "disk".to_owned(),
        open: Box::new(move || Ok(Arc::new(disk))),
        limit: NO_LIMIT,
    }
}

fn open(disks: &[FakeDisk], missing: Option<usize>) -> Result<Opened, Error> {
    let there = disks
        .iter()
        .enumerate()
        .filter(|(at, _)| Some(*at) != missing);
    let sources = there.map(|(_, disk)| source(disk)).collect();
    open_stores(sources, SMALL, true)
}

impl Stores {
    fn new(count: usize, seed: u64) -> Self {
        let disks: Vec<_> = (0..count as u64)
            .map(|at| FakeDisk::new(seed + at))
            .collect();
        let opened = open(&disks, None).unwrap();
        let map = Map::new(opened.stores.iter().map(|(store, _)| store.shared()), true);
        Self {
            queues: disks.iter().map(|_| VecDeque::new()).collect(),
            stores: opened
                .stores
                .into_iter()
                .map(|(store, _)| store)
                .enumerate()
                .collect(),
            map: map.unwrap(),
            last_joint: JointNo {
                opening: opened.opening,
                count: 0,
            },
            disks,
            commits: Vec::new(),
            objects: Objects::new(),
            names: 0,
        }
    }

    fn store(&mut self, at: usize) -> Option<&mut Store> {
        let mut stores = self.stores.iter_mut();
        stores.find(|(disk, _)| *disk == at).map(|(_, store)| store)
    }

    /// Which disk this key is on.
    fn place(&self, key: &str) -> Option<usize> {
        let hasher = self.stores[0].1.shared().hasher();
        let store = self.map.find(hasher.hash(key)).ok()?;
        Some(self.stores[store].0)
    }

    /// A key that is on this disk and was never used before.
    fn new_key(&mut self, at: usize) -> String {
        loop {
            self.names += 1;
            let key = format!("mark{}", self.names);
            if self.place(&key) == Some(at) {
                return key;
            }
        }
    }

    /// Starts a commit with random changes in these stores.
    fn start(&mut self, places: &[usize], random: &mut Random) {
        let mut changes = Changes::new();
        for _ in 0..random.below(8) {
            let key = format!("key{}", random.below(60));
            if !self.place(&key).is_some_and(|at| places.contains(&at)) {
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
        let marks: Vec<_> = places.iter().map(|&at| (at, self.new_key(at))).collect();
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
            self.last_joint.count += 1;
            let numbers = written.iter().map(|(at, _)| {
                let mut stores = self.stores.iter();
                let store = stores.find(|(disk, _)| disk == at);
                store.unwrap().1.shared().store_no()
            });
            let head = JointHead {
                number: self.last_joint,
                stores: numbers.collect(),
            };
            let wake = written.iter().map(|_| Arc::new(|| {}) as Wake).collect();
            let tickets = Joint::start(head, wake, reply, None);
            for ((at, changes), ticket) in written.into_iter().zip(tickets) {
                let ticket = Ticket::Part(ticket);
                self.queues[at].push_back(waiting(changes, ticket));
            }
        }
        self.commits.push(Commit {
            changes: all,
            marks,
            result,
            told: Told::Unknown,
        });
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
            if random.chance(25) {
                let chosen = there.iter().copied().filter(|_| random.chance(60));
                let mut places: Vec<_> = chosen.collect();
                if places.is_empty() {
                    places.push(there[random.below(there.len())]);
                }
                self.start(&places, random);
            }
            self.work(there[random.below(there.len())], random);
            if self.disks.iter().any(FakeDisk::power_is_off) {
                break;
            }
        }
    }

    /// Notes what the callers were told.
    fn listen(&mut self) {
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
                .map(|(_, mark)| found.contains_key(mark))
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
        let missing = |key: &&String| !found.contains_key(*key);
        let missing: Vec<_> = wrong.iter().copied().filter(missing).collect();
        assert!(wrong.is_empty(), "{wrong:?}, missing: {missing:?}");
        unknown
    }

    /// Opens the stores again on these disks.
    fn open_again(&mut self, disks: Vec<FakeDisk>, missing: Option<usize>) {
        self.stores.clear();
        self.queues.iter_mut().for_each(VecDeque::clear);
        let opened = open(&disks, missing).unwrap();
        let shared = opened.stores.iter().map(|(store, _)| store.shared());
        self.map = Map::new(shared, missing.is_none()).unwrap();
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
    /// and everything else is right. Gives how many keys are in doubt.
    fn check_without(&mut self) -> usize {
        let mut in_doubt = 0;
        let mut newest = self.objects.clone();
        // Where nothing is in doubt, all commits that the store has are certain.
        for commit in &self.commits {
            let parts = commit.marks.iter();
            let there: Vec<_> = parts
                .filter(|(at, _)| self.stores.iter().any(|(disk, _)| disk == at))
                .map(|(at, mark)| self.read(*at, mark))
                .collect();
            let is_there =
                |found: &Result<Option<Object>, Error>| found.as_ref().map(Option::is_some).ok();
            if let Some(first) = there.first() {
                let first = is_there(first);
                assert!(there.iter().all(|other| is_there(other) == first));
                match first {
                    None => in_doubt += 1,
                    Some(true) => {
                        assert_ne!(commit.told, Told::NotSaved);
                        apply(&mut newest, &commit.changes);
                    }
                    Some(false) => assert_ne!(commit.told, Told::Saved),
                }
            }
        }
        let keys: Vec<_> = (0..60).map(|number| format!("key{number}")).collect();
        let mut doubted_keys = 0;
        for key in &keys {
            let Some(at) = self.place(key) else { continue };
            match self.read(at, key) {
                Ok(found) => assert_eq!(found.as_ref(), newest.get(key), "{key}"),
                Err(Error::Unavailable) => doubted_keys += 1,
                Err(error) => panic!("{error}"),
            }
        }
        assert!(in_doubt > 0 || doubted_keys == 0);
        in_doubt
    }

    /// Reads the way a program does.
    fn read(&self, at: usize, key: &str) -> Result<Option<Object>, Error> {
        let (_, store) = self.stores.iter().find(|(disk, _)| *disk == at).unwrap();
        let shared = store.shared();
        let mut file = shared.open_file().unwrap();
        let found = match shared.get(key)? {
            Answer::Known(found) => found,
            Answer::OnDisk(search) => shared.search(&search, &mut file)?,
        };
        let Found::Here(value) = found else {
            panic!("the map is wrong");
        };
        Ok(value.map(|value| read(value, &mut file)))
    }
}

fn write_large(store: &Store, part: &mut Changes) -> Result<(), Error> {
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
            crate::object::Change::Set(object) => {
                objects.insert(key.to_owned(), object.clone());
            }
            crate::object::Change::Delete => {
                objects.remove(key);
            }
            crate::object::Change::SetLarge(..) => panic!("the test keeps the whole value"),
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
fn random_lives(seeds: std::ops::Range<u64>) -> [usize; 8] {
    let mut seen = [0; 8];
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
    let total = (0..8).map(|at| seen.iter().map(|seen| seen[at]).sum::<usize>());
    assert!(total.clone().all(|count| count > 50), "{seen:?}");
}
