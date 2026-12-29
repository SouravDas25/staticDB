//! Creating collections, with crashes and broken disks at every step.

use std::collections::{BTreeMap, BTreeSet};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

use super::random::pull_the_plug;
use super::*;
use crate::collections::{CollectionNo, Collections, Entry, Keys};
use crate::members::{List, StoreFile, write};
use crate::opening::{Source, open_stores};
use crate::partitions::Table;
use staticdb_disk::OpenStore;
use staticdb_files::fake::Work;
use staticdb_types::testing::Random;

const STORE: &str = "STORE";

/// What the list on this disk says, whoever has it open.
fn file_of(disk: &FakeDisk) -> StoreFile {
    StoreFile::read(&disk.after_kill().read(STORE)).unwrap().1
}

fn names_on(disk: &FakeDisk) -> Vec<String> {
    let collections = file_of(disk).collections;
    collections.iter().map(|one| one.name.to_string()).collect()
}

/// A database without threads, of which only the list of collections is used. It opens the same
/// way as any other.
pub(super) struct Quiet {
    list: List,
    usable: Collections,
    pub(super) table: Table,
    pub(super) stores: Vec<(OpenStore, Recovery)>,
}

impl Quiet {
    pub(super) fn open(disks: &[FakeDisk], without_missing: bool) -> Result<Self, Error> {
        let source = |disk: &FakeDisk| {
            let disk = disk.clone();
            Source {
                name: "disk".to_owned(),
                open: Box::new(move || Ok(Arc::new(disk))),
                limit: NO_LIMIT,
            }
        };
        let sources = disks.iter().map(source).collect();
        let opened = open_stores(sources, SMALL, &ByRoom, without_missing)?;
        let usable = Collections::default();
        usable.set(opened.list.collections());
        Ok(Self {
            list: opened.list,
            usable,
            table: opened.table,
            stores: opened.stores,
        })
    }

    /// Those that can be used.
    pub(super) fn collections(&self) -> Vec<Entry> {
        self.usable.all()
    }

    fn create(&mut self, name: &str, keys: Keys) -> Result<Entry, Error> {
        if let Some(entry) = self.usable.find(name) {
            return entry.check_keys(keys).map(|()| entry);
        }
        self.list.create(name, keys)?;
        self.usable.set(self.list.collections());
        Ok(self.usable.find(name).unwrap())
    }
}

/// What a program knows about the collections that it has created.
#[derive(Debug, Clone, Default)]
pub(super) struct Story {
    /// It was told that these are there.
    sure: BTreeMap<String, (Keys, u32)>,
    /// These can be there or not.
    maybe: BTreeMap<String, Keys>,
}

impl Story {
    /// Creates a collection, and notes what the answer says.
    fn create(&mut self, database: &mut Quiet, name: &str, keys: Keys) -> Result<(), Error> {
        let result = database.create(name, keys);
        self.note(name, keys, &result);
        self.check(&database.collections());
        result.map(drop)
    }

    /// The same with the real thing. Only what was confirmed can be used.
    pub(super) async fn create_in(
        &mut self,
        database: &Database,
        name: &str,
        keys: Keys,
    ) -> Result<(), Error> {
        let result = database.create_collection(name, keys).await;
        let result = result.map(|collection| collection.entry().clone());
        self.note(name, keys, &result);
        self.check(&database.router.collections().all());
        result.map(drop)
    }

    fn note(&mut self, name: &str, keys: Keys, result: &Result<Entry, Error>) {
        let known = self.sure.get(name).copied();
        match result {
            Ok(entry) => {
                assert_eq!((&*entry.name, entry.keys), (name, keys));
                self.found(entry);
            }
            Err(Error::Invalid(_)) => {
                let known = known.map(|(known, _)| known);
                let maybe = self.maybe.get(name).copied();
                assert!(known.or(maybe).is_some_and(|known| known != keys));
            }
            Err(Error::ResultUnknown(_)) => {
                assert!(known.is_none());
                let before = self.maybe.insert(name.to_owned(), keys);
                assert!(before.is_none_or(|before| before == keys));
            }
            Err(Error::Unavailable | Error::Missing(_)) => assert!(known.is_none()),
            Err(error) => panic!("{error}"),
        }
    }

    /// Whatever is there was wanted, and never changes.
    fn found(&mut self, entry: &Entry) {
        let (name, now) = (entry.name.to_string(), (entry.keys, entry.number.0));
        let maybe = self.maybe.remove(&name);
        let known = self.sure.entry(name).or_insert_with(|| {
            assert!(maybe.is_none_or(|maybe| maybe == now.0));
            now
        });
        assert_eq!(*known, now);
    }

    /// These can be used now: all that were confirmed, and maybe some that nobody was sure about.
    fn check(&mut self, collections: &[Entry]) {
        for entry in collections {
            let name = &*entry.name;
            let is_wanted = self.sure.contains_key(name) || self.maybe.contains_key(name);
            assert!(is_wanted, "nobody has created {name}: {self:?}");
            self.found(entry);
        }
        assert_eq!(collections.len(), self.sure.len(), "{self:?}");
        // Not even one that is gone had the number of another.
        let numbers: BTreeSet<_> = self.sure.values().map(|(_, number)| number).collect();
        assert_eq!(numbers.len(), self.sure.len());
    }

    /// The database was opened again with all of its disks.
    pub(super) fn after_opening(&mut self, collections: &[Entry]) {
        self.check(collections);
        self.maybe.clear();
    }
}

fn fields(entry: &Entry) -> (String, Keys, u32) {
    (entry.name.to_string(), entry.keys, entry.number.0)
}

/// Opens the database, first without one of the disks if this says so. All lists are the same then.
fn reopen(disks: &[FakeDisk], story: &mut Story, left_out: Option<usize>) -> Quiet {
    if let Some(left_out) = left_out {
        let mut some = disks.to_vec();
        some.remove(left_out);
        let mut database = Quiet::open(&some, true).unwrap();
        // One that nobody was sure about may only be on the missing disk. But if it was seen, it
        // stays.
        story.check(&database.collections());
        let result = story.create(&mut database, "too early", Keys::Plain);
        assert!(matches!(result, Err(Error::Missing(_))), "{result:?}");
    }
    let database = Quiet::open(disks, false).unwrap();
    story.after_opening(&database.collections());
    let all: Vec<_> = disks.iter().map(file_of).collect();
    assert!(all.iter().all(|file| *file == all[0]), "{all:?}");
    assert_eq!(all[0].collections, database.list.collections());
    database
}

#[tokio::test]
async fn collections_are_found_by_name() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    assert!(database.collections().is_empty());
    assert!(database.collection("orders").is_none());
    let orders = database
        .create_collection("orders", Keys::WithPartition)
        .await
        .unwrap();
    let steps = disks[0].steps();
    // It is there already, so nothing is written.
    let again = database
        .create_collection("orders", Keys::WithPartition)
        .await
        .unwrap();
    assert_eq!(fields(again.entry()), fields(orders.entry()));
    let error = database.create_collection("orders", Keys::Plain).await;
    assert!(matches!(error, Err(Error::Invalid(_))));
    assert_eq!(disks[0].steps(), steps);
    for name in ["photos", "Orders", "orders ", "ordérs"] {
        let other = database.create_collection(name, Keys::Plain).await.unwrap();
        assert_ne!(other.entry().number, orders.entry().number);
    }
    let names = |database: &Database| -> Vec<_> {
        let all = database.collections().into_iter();
        all.map(|one| (one.name().to_owned(), one.keys())).collect()
    };
    let expected = ["Orders", "ordérs", "orders", "orders ", "photos"].map(|name| {
        let keys = match name {
            "orders" => Keys::WithPartition,
            _ => Keys::Plain,
        };
        (name.to_owned(), keys)
    });
    let mut expected = expected.to_vec();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(names(&database), expected);
    database.close().await;

    let database = open(&disks, Options::default()).await.unwrap();
    assert_eq!(names(&database), expected);
    let found = database.collection("orders").unwrap();
    assert_eq!(fields(found.entry()), fields(orders.entry()));
    database.close().await;
}

#[tokio::test]
async fn names_are_checked() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    let steps = disks[0].steps();
    let too_long = ["x".repeat(256), "é".repeat(128)];
    let bad = ["", "a\nb", "\0", "a\u{7F}", "\u{85}"].map(str::to_owned);
    for name in bad.iter().chain(&too_long) {
        let result = database.create_collection(name, Keys::Plain).await;
        assert!(matches!(result, Err(Error::Invalid(_))), "{name:?}");
        assert!(database.collection(name).is_none());
    }
    assert_eq!(disks[0].steps(), steps);
    let good = ["x".repeat(255), "é".repeat(127), " ".into(), "/{}\\".into()];
    for name in &good {
        database.create_collection(name, Keys::Plain).await.unwrap();
    }
    database.close().await;
    let database = open(&disks, Options::default()).await.unwrap();
    assert!(good.iter().all(|name| database.collection(name).is_some()));
    database.close().await;
}

/// The power goes off or a disk fails, in every way and at every step of creating a collection. The
/// program goes on in several ways, ends, and the database is opened again, sometimes first without
/// one of its disks.
#[test]
fn creating_can_fail_anywhere() {
    let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
    let mut cases = Vec::new();
    for count in 1..=3 {
        for bad in 0..count {
            cases.extend(faults.map(|fault| (count, bad, fault)));
        }
    }
    let run = |&(count, bad, fault): &(u64, u64, fn(u64) -> Fault)| {
        let mut seen = [0; 4];
        for step in 1.. {
            let mut was_hit = false;
            for seed in 0..30 {
                was_hit |= fail_once(count, bad as usize, fault(step), seed, &mut seen);
            }
            if !was_hit {
                assert!(step > 5, "it has more steps than that");
                break;
            }
        }
        seen
    };
    let seen = thread::scope(|scope| {
        let threads: Vec<_> = cases.iter().map(|case| scope.spawn(|| run(case))).collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 4], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("{seen:?}");
    assert!(seen.iter().all(|&count| count > 50), "{seen:?}");
}

/// Gives whether the fault has hit something. Counts the answers, and what was there later although
/// nobody knew.
fn fail_once(count: u64, bad: usize, fault: Fault, seed: u64, seen: &mut [usize; 4]) -> bool {
    let disks: Vec<_> = (0..count).map(|at| FakeDisk::new(seed + at)).collect();
    let mut database = Quiet::open(&disks, false).unwrap();
    let mut story = Story::default();
    story.create(&mut database, "first", Keys::Plain).unwrap();
    disks[bad].plan(fault);
    match story.create(&mut database, "second", Keys::WithPartition) {
        Ok(()) => seen[0] += 1,
        Err(Error::ResultUnknown(_)) => seen[1] += 1,
        Err(error) => panic!("{error}"),
    }
    let is_unknown = story.maybe.contains_key("second");
    // The program can stop, try again, or want something else.
    let next = match seed % 4 {
        1 => Some(("second", Keys::WithPartition)),
        2 => Some(("second", Keys::Plain)),
        3 => Some(("third", Keys::Plain)),
        _ => None,
    };
    if let Some((name, keys)) = next {
        let result = story.create(&mut database, name, keys);
        if matches!(fault, Fault::Fail(_)) && disks[bad].steps() > 0 && is_unknown {
            // It only failed once. This also finishes what was not finished before.
            assert_eq!(result.is_ok(), seed % 4 != 2, "{result:?}");
            assert_eq!(story.sure.contains_key("second"), seed % 4 != 2);
        }
        let _ = story.create(&mut database, "fourth", Keys::Plain);
    }
    let was_hit = match fault {
        Fault::PowerCut(step) | Fault::Fail(step) | Fault::Forget(step) | Fault::Broken(step) => {
            disks[bad].steps() >= step
        }
        Fault::None => false,
    };
    drop(database);
    let is_cut = disks[bad].power_is_off() || seed % 2 == 0;
    let end = |disk: &FakeDisk| match is_cut {
        true => disk.after_power_cut(seed),
        false => disk.after_kill(),
    };
    let disks: Vec<_> = disks.iter().map(end).collect();
    let is_unknown = story.maybe.contains_key("second");
    let left_out = (count > 1 && seed % 5 < 3).then_some(seed as usize % count as usize);
    let mut database = reopen(&disks, &mut story, left_out);
    if is_unknown {
        seen[2 + usize::from(story.sure.contains_key("second"))] += 1;
    }
    // Creating it again gives the one that is there.
    let result = story.create(&mut database, "second", Keys::WithPartition);
    result.unwrap();
    story.create(&mut database, "last", Keys::Plain).unwrap();
    drop(database);
    reopen(&disks, &mut story, None);
    was_hit
}

/// Lives of a database that end in a crash each time. Collections are created while disks fail and are
/// left out. `COLLECTION_LIVES` says how many of them, if not as many as usual.
#[test]
fn random_lives_with_collections() {
    let lives = std::env::var("COLLECTION_LIVES");
    let lives: u64 = lives.map_or(800, |lives| lives.parse().unwrap());
    let run = |thread: u64| {
        let mut seen = [0; 4];
        for seed in (0..lives / 16).map(|seed| seed * 16 + thread) {
            let Ok(new) = std::panic::catch_unwind(|| random_lives(seed)) else {
                panic!("seed {seed} failed, see above");
            };
            seen = std::array::from_fn(|at| seen[at] + new[at]);
        }
        seen
    };
    let seen = thread::scope(|scope| {
        let threads: Vec<_> = (0..16).map(|at| scope.spawn(move || run(at))).collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 4], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("{seen:?}");
    assert!(seen.iter().all(|&count| count > 100), "{seen:?}");
}

fn random_lives(seed: u64) -> [usize; 4] {
    let mut seen = [0; 4];
    let mut random = Random(seed);
    let count = 1 + random.below(3) as u64;
    let disks = (0..count).map(|at| FakeDisk::new(seed * 8 + at));
    let mut disks: Vec<_> = disks.collect();
    let mut story = Story::default();
    Quiet::open(&disks, false).unwrap();
    for _ in 0..6 {
        let fail_some = |random: &mut Random, disks: &[FakeDisk], most: usize| {
            let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
            let fault = faults[random.below(4)](1 + random.below(most) as u64);
            disks[random.below(disks.len())].plan(fault);
        };
        // Opening can be interrupted too.
        fail_some(&mut random, &disks, 40);
        match Quiet::open(&disks, false) {
            Ok(mut database) => {
                assert_eq!(database.stores.len(), disks.len());
                story.after_opening(&database.collections());
                fail_some(&mut random, &disks, 12);
                for _ in 0..random.below(8) {
                    let name = format!("name{}", random.below(12));
                    let keys = [Keys::Plain, Keys::WithPartition][random.below(2)];
                    match story.create(&mut database, &name, keys) {
                        Ok(()) => seen[0] += 1,
                        Err(Error::ResultUnknown(_)) => seen[1] += 1,
                        Err(_) => seen[2] += 1,
                    }
                }
            }
            Err(Error::Io(_) | Error::NotSaved(_) | Error::ResultUnknown(_)) => seen[3] += 1,
            Err(error) => panic!("{error}"),
        }
        let is_cut = disks.iter().any(FakeDisk::power_is_off) || random.chance(50);
        let mut end = |disk: &FakeDisk| match is_cut {
            true => disk.after_power_cut(random.next()),
            false => disk.after_kill(),
        };
        disks = disks.iter().map(&mut end).collect();
        let left_out = (disks.len() > 1 && random.chance(40)).then(|| random.below(disks.len()));
        reopen(&disks, &mut story, left_out);
    }
    seen
}

/// Two creations fail, one on the third disk and the next one on the second. The database is then
/// opened without the first disk, and the first collection is used. It has to stay, although the
/// newest list, which is on the first disk, was made later.
#[tokio::test]
async fn a_collection_that_was_seen_is_in_every_newer_list() {
    let disks = new_disks(3);
    let database = open(&disks, Options::default()).await.unwrap();
    for (bad, name) in [(2, "one"), (1, "two")] {
        disks[bad].plan(Fault::Fail(1));
        let result = database.create_collection(name, Keys::Plain).await;
        assert!(matches!(result, Err(Error::ResultUnknown(_))), "{result:?}");
        assert!(database.collections().is_empty());
    }
    let found: Vec<_> = disks.iter().map(names_on).collect();
    assert_eq!(found, [vec!["one", "two"], vec!["one"], vec![]]);
    let key = key_in(&database, 2, 0);
    database.close().await;

    let options = Options {
        without_missing: true,
        ..Options::default()
    };
    let database = open(&disks[1..], options).await.unwrap();
    let one = database.collection("one").unwrap();
    database.commit(set(&one, &key, *b"value")).await.unwrap();
    assert!(database.collection("two").is_none());
    let result = database.create_collection("two", Keys::Plain).await;
    assert!(matches!(result, Err(Error::Missing(1))), "{result:?}");
    database.close().await;

    let database = open(&disks, Options::default()).await.unwrap();
    let one = database.collection("one").unwrap();
    assert_eq!(value(&one, &key).await.unwrap(), b"value");
    assert!(database.collection("two").is_some());
    database.close().await;
}

/// Creating something fails, at every step and on each disk. It can be tried again at once. The
/// collection keeps its number and its kind of keys, because some disks can have it already.
#[tokio::test]
async fn a_failed_creation_can_be_tried_again() {
    for (bad, step) in (0..2).flat_map(|bad| (1..=5).map(move |step| (bad, step))) {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let mut story = Story::default();
        disks[bad].plan(Fault::Fail(step));
        let result = story.create_in(&database, "one", Keys::Plain).await;
        assert!(matches!(result, Err(Error::ResultUnknown(_))), "{result:?}");
        assert!(database.collection("one").is_none());
        let result = database.create_collection("one", Keys::WithPartition).await;
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
        // It fails again, and so does another one. The numbers stay the same.
        for name in ["one", "two"] {
            disks[bad].plan(Fault::Fail(step));
            let result = story.create_in(&database, name, Keys::Plain).await;
            assert!(matches!(result, Err(Error::ResultUnknown(_))), "{result:?}");
        }
        let name = if step % 2 == 0 { "one" } else { "two" };
        story.create_in(&database, name, Keys::Plain).await.unwrap();
        // All that were not finished before are there now.
        let all = database.router.collections().all();
        let expected = [("one", 1), ("two", 2)].map(|(name, no)| (name.into(), Keys::Plain, no));
        assert_eq!(all.iter().map(fields).collect::<Vec<_>>(), expected);
        database.close().await;
        reopen(&disks, &mut story, None);
    }
}

/// While a store has stopped or a disk is missing, its list could not be changed.
#[tokio::test]
async fn every_store_is_needed_to_create_something() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let mut story = Story::default();
    story
        .create_in(&database, "first", Keys::Plain)
        .await
        .unwrap();
    let key = key_in(&database, 2, 0);
    disks[1].plan(Fault::Fail(2));
    let first = database.collection("first").unwrap();
    let error = database.commit(set(&first, &key, *b"value")).await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::ResultUnknown(_)), "{error}");
    let result = story.create_in(&database, "second", Keys::Plain).await;
    assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
    story
        .create_in(&database, "first", Keys::Plain)
        .await
        .unwrap();
    database.close().await;
    assert!(disks.iter().all(|disk| names_on(disk) == ["first"]));
    for left_out in [None, Some(0), Some(1)] {
        reopen(&disks, &mut story, left_out);
    }
}

/// The caller stops waiting. The collection is created all the same, also if the database is closed
/// or dropped right after that.
#[tokio::test]
async fn nobody_has_to_wait_for_a_new_collection() {
    for (count, end) in [1, 2]
        .into_iter()
        .flat_map(|count| [0, 1, 2].map(|end| (count, end)))
    {
        let disks = new_disks(count);
        let database = open(&disks, Options::default()).await.unwrap();
        let gate = disks[disks.len() - 1].hold_only(&[Work::Write, Work::Flush]);
        {
            let mut create = pin!(database.create_collection("orders", Keys::Plain));
            let wait = Duration::from_millis(50);
            let result = tokio::time::timeout(wait, create.as_mut()).await;
            assert!(result.is_err());
        }
        // It is not on every disk, so nobody can use it yet.
        assert!(database.collection("orders").is_none());
        match end {
            0 => {
                drop(gate);
                while database.collection("orders").is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                database.close().await;
            }
            1 => {
                let mut close = pin!(database.close());
                let wait = Duration::from_millis(400);
                let result = tokio::time::timeout(wait, close.as_mut()).await;
                assert!(result.is_err(), "it did not wait for the disk");
                drop(gate);
                close.await;
            }
            _ => {
                drop(database);
                tokio::time::sleep(Duration::from_millis(50)).await;
                drop(gate);
            }
        }
        // After closing, another program can open the folder, so nothing may be written any more.
        let start = Instant::now();
        while disks.iter().any(|disk| names_on(disk) != ["orders"]) {
            assert!(end == 2 && start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// Many tasks create the same few collections. All of them get the same ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tasks_create_the_same_collections() {
    let disks = new_disks(3);
    let database = Arc::new(open(&disks, Options::default()).await.unwrap());
    let tasks: Vec<_> = (0..200)
        .map(|task| {
            let database = Arc::clone(&database);
            tokio::spawn(async move {
                let name = format!("name{}", task % 20);
                let keys = [Keys::Plain, Keys::WithPartition][task % 2];
                let made = database.create_collection(&name, keys).await.unwrap();
                // Once it is there, everybody finds it.
                let found = database.collection(&name).unwrap();
                assert_eq!(fields(found.entry()), fields(made.entry()));
                fields(made.entry())
            })
        })
        .collect();
    let mut made = BTreeSet::new();
    for task in tasks {
        let (name, _, number) = task.await.unwrap();
        made.insert((name, number));
    }
    assert_eq!(made.len(), 20);
    let numbers: BTreeSet<_> = made.iter().map(|(_, number)| *number).collect();
    assert_eq!(numbers, (1..=20).collect());
    Arc::into_inner(database).unwrap().close().await;
    let files: Vec<_> = disks.iter().map(file_of).collect();
    assert!(files.iter().all(|file| *file == files[0]));
    assert_eq!(files[0].collections.len(), 20);
}

/// Tasks create collections and use them at once. Then the power goes off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_collections_are_used_at_once() {
    const MADE: usize = 60;
    let kind = |number: usize| [Keys::Plain, Keys::WithPartition][number % 2];
    async fn find(made: &Collection, user: &str) -> Option<Vec<u8>> {
        match made.keys() {
            Keys::Plain => value(made, user).await,
            Keys::WithPartition => value(made, (user, "one")).await,
        }
    }
    for seed in 0..3 {
        let disks = new_disks(3);
        let database = open(&disks, some_cache(seed)).await.unwrap();
        let database = Arc::new(database);
        let tasks: Vec<_> = (0..12)
            .map(|task| {
                let database = Arc::clone(&database);
                tokio::spawn(async move {
                    let mut saved = Vec::new();
                    for round in 0..40 {
                        let number = (task * 7 + round) % MADE;
                        let name = format!("made {number}");
                        let made = database.create_collection(&name, kind(number)).await;
                        let made = made.unwrap();
                        let user = format!("user{task}-{round}");
                        let text = format!("{name} {user}").into_bytes();
                        let changes = match kind(number) {
                            Keys::Plain => set(&made, &user, text.clone()),
                            Keys::WithPartition => set(&made, (&user, "one"), text.clone()),
                        };
                        database.commit(changes).await.unwrap();
                        assert_eq!(find(&made, &user).await.as_ref(), Some(&text));
                        saved.push((name, user, text));
                    }
                    saved
                })
            })
            .collect();
        let mut saved = Vec::new();
        for task in tasks {
            saved.extend(task.await.unwrap());
        }
        let disks = pull_the_plug(&disks, &mut Random(seed));
        drop(database);

        let database = open(&disks, some_cache(seed)).await.unwrap();
        assert_eq!(database.collections().len(), MADE);
        // Each object is in its own collection only.
        for (at, (name, user, text)) in saved.iter().enumerate() {
            let made = database.collection(name).unwrap();
            assert_eq!(find(&made, user).await.as_ref(), Some(text));
            let other = database.collection(&saved[(at + 1) % MADE].0).unwrap();
            assert!(other.name() == name || find(&other, user).await.is_none());
        }
        database.close().await;
    }
}

/// The most that there can be are found at once, and also given to a disk that has an older list. One
/// more is refused, and nothing is written.
#[tokio::test]
async fn there_can_be_ten_thousand_collections() {
    const COUNT: u32 = 10_000;
    let disks = new_disks(2);
    drop(Quiet::open(&disks, false).unwrap());
    let name = |number: u32| format!("collection {number}");
    let mut file = file_of(&disks[0]);
    file.next_collection = CollectionNo(COUNT);
    let entry = |number| Entry {
        number: CollectionNo(number),
        keys: Keys::WithPartition,
        name: name(number).into(),
    };
    file.collections = (1..COUNT).map(entry).collect();
    file.version += 1;
    write(&disks[0], 1, &file).unwrap();
    let start = Instant::now();
    let database = open(&disks, Options::default()).await.unwrap();
    let last = name(COUNT);
    let last = database.create_collection(&last, Keys::WithPartition);
    assert_eq!(last.await.unwrap().entry().number.0, COUNT);
    let taken = start.elapsed();
    assert!(taken < Duration::from_secs(10), "{taken:?}");
    let before = file_of(&disks[0]);
    let result = database.create_collection("too many", Keys::Plain).await;
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    assert!(file_of(&disks[0]) == before);
    database.close().await;
    let database = open(&disks, Options::default()).await.unwrap();
    assert_eq!(database.collections().len(), COUNT as usize);
    for number in 1..=COUNT {
        let found = database.collection(&name(number)).unwrap();
        assert_eq!(found.entry().number.0, number);
    }
    database.close().await;
}

/// No number is used twice, so at some point there are none left.
#[test]
fn numbers_can_run_out() {
    let disks = new_disks(1);
    drop(Quiet::open(&disks, false).unwrap());
    let mut file = file_of(&disks[0]);
    file.next_collection = CollectionNo(u32::MAX - 1);
    write(&disks[0], 1, &file).unwrap();
    let mut database = Quiet::open(&disks, false).unwrap();
    let last = database.create("last", Keys::Plain).unwrap();
    assert_eq!(last.number, CollectionNo(u32::MAX - 1));
    let result = database.create("one too many", Keys::Plain);
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    assert_eq!(database.create("last", Keys::Plain).unwrap(), last);
}

/// Runs something without any async runtime.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(result) => return result,
            Poll::Pending => thread::park(),
        }
    }
}

/// Nothing here may need Tokio's own runtime, and nothing blocks the thread that polls.
#[test]
fn it_works_without_a_runtime() {
    block_on(async {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        database
            .create_collection("orders", Keys::Plain)
            .await
            .unwrap();
        let orders = database.collection("orders").unwrap();
        database
            .commit(set(&orders, "key", *b"value"))
            .await
            .unwrap();
        assert_eq!(value(&orders, "key").await.unwrap(), b"value");
        database.close().await;
    });
}
