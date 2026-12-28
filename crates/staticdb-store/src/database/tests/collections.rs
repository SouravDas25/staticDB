//! Creating collections, with crashes and broken disks at every step.

use std::collections::{BTreeMap, BTreeSet};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

use super::*;
use crate::collections::{
    COLLECTIONS, CollectionNo, Collections, Entry, Keys, Lists, entries_on, make_list,
};
use crate::opening::{Source, open_stores};
use staticdb_disk::OpenStore;
use staticdb_files::fake::Work;
use staticdb_types::testing::Random;

fn without_missing() -> Options {
    Options {
        without_missing: true,
        ..Options::default()
    }
}

fn entry(number: u32, keys: Keys, name: &str) -> Entry {
    Entry {
        number: CollectionNo(number),
        keys,
        name: name.into(),
    }
}

/// What the lists of these disks say, whoever has them open. The first one is store 1.
fn lists(disks: &[FakeDisk]) -> Vec<BTreeSet<(String, u32, bool)>> {
    let list = |(disk, store_no): (&FakeDisk, u32)| {
        let entries = entries_on(&disk.after_kill(), store_no).unwrap();
        let count = entries.len();
        let fields = |entry: Entry| {
            let is_plain = entry.keys == Keys::Plain;
            (entry.name.to_string(), entry.number.0, is_plain)
        };
        let list: BTreeSet<_> = entries.into_iter().map(fields).collect();
        assert_eq!(list.len(), count, "an entry is there twice");
        list
    };
    disks.iter().zip(1..).map(list).collect()
}

/// No name has two numbers and no number two names, whatever has gone wrong so far.
fn check_unique(lists: &[BTreeSet<(String, u32, bool)>]) {
    let all: BTreeSet<_> = lists.iter().flatten().collect();
    let names: BTreeSet<_> = all.iter().map(|(name, ..)| name).collect();
    let numbers: BTreeSet<_> = all.iter().map(|(_, number, _)| number).collect();
    assert_eq!((names.len(), numbers.len()), (all.len(), all.len()));
}

/// A database without threads, of which only the lists of collections are used. It opens the same
/// way as any other.
pub(super) struct Quiet {
    pub(super) collections: Collections,
    lists: Lists,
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
        let missing = opened.missing.first().copied();
        let (collections, lists) = opened.collections.finish(missing);
        Ok(Self {
            collections,
            lists,
            stores: opened.stores,
        })
    }

    fn create(&mut self, name: &str, keys: Keys) -> Result<Entry, Error> {
        self.collections.create(&mut self.lists, name, keys)
    }
}

/// What a program knows about the collections that it has created.
#[derive(Debug, Clone, Default)]
pub(super) struct Story {
    /// It was told that these are there.
    sure: BTreeMap<String, (Keys, u32)>,
    /// These can be there or not. Each name can only be there with one of these kinds of keys.
    maybe: BTreeMap<String, Vec<Keys>>,
}

impl Story {
    /// Creates a collection, and notes what the answer says.
    fn create(&mut self, database: &mut Quiet, name: &str, keys: Keys) -> Result<(), Error> {
        let result = database.create(name, keys);
        self.note(&database.collections, name, keys, &result);
        result.map(drop)
    }

    /// The same with the real thing.
    pub(super) async fn create_in(
        &mut self,
        database: &Database,
        name: &str,
        keys: Keys,
    ) -> Result<(), Error> {
        let result = database.create_collection(name, keys).await;
        let result = result.map(|collection| collection.entry().clone());
        self.note(database.router.collections(), name, keys, &result);
        result.map(drop)
    }

    fn note(
        &mut self,
        collections: &Collections,
        name: &str,
        keys: Keys,
        result: &Result<Entry, Error>,
    ) {
        let known = self.sure.get(name).copied();
        match result {
            Ok(entry) => {
                assert_eq!((&*entry.name, entry.keys), (name, keys));
                let now = (keys, entry.number.0);
                assert!(known.is_none_or(|known| known == now), "{name} has changed");
                self.sure.insert(name.to_owned(), now);
                self.maybe.remove(name);
            }
            Err(Error::Invalid(_)) => {
                let other = known.is_some_and(|(known, _)| known != keys);
                let maybe = self.maybe.get(name);
                assert!(other || maybe.is_some_and(|maybe| !maybe.contains(&keys)));
            }
            Err(Error::ResultUnknown(_)) => {
                assert!(known.is_none());
                self.maybe.entry(name.to_owned()).or_default().push(keys);
            }
            Err(Error::NotSaved(_) | Error::Unavailable | Error::Missing(_)) => {
                assert!(known.is_none(), "{name} is only looked up in memory");
            }
            Err(error) => panic!("{error}"),
        }
        self.check_memory(collections);
    }

    /// Exactly what was confirmed can be used now. If one could not be finished before, whoever
    /// creates something else finishes it first, so it can be there too.
    fn check_memory(&mut self, collections: &Collections) {
        for (name, maybe) in &self.maybe {
            if let Some(found) = collections.find(name) {
                assert!(maybe.contains(&found.keys));
                let found = (found.keys, found.number.0);
                self.sure.insert(name.clone(), found);
            }
        }
        self.maybe.retain(|name, _| !self.sure.contains_key(name));
        let found: Vec<_> = collections.all().iter().map(fields).collect();
        let sure = self.sure.iter();
        let sure: Vec<_> = sure
            .map(|(name, (keys, number))| (name.clone(), *keys, *number))
            .collect();
        assert_eq!(found, sure);
    }

    /// The database was opened again. Whatever is there now was wanted, and stays.
    pub(super) fn after_opening(&mut self, collections: &Collections) {
        for (name, keys, number) in collections.all().iter().map(fields) {
            let maybe = self.maybe.get(&name);
            assert!(
                self.sure.contains_key(&name) || maybe.is_some_and(|maybe| maybe.contains(&keys)),
                "nobody has created {name}, or it was not saved: {self:?}"
            );
            let known = self.sure.entry(name).or_insert((keys, number));
            assert_eq!(*known, (keys, number));
        }
        self.maybe.clear();
        self.check_memory(collections);
    }
}

fn fields(entry: &Entry) -> (String, Keys, u32) {
    (entry.name.to_string(), entry.keys, entry.number.0)
}

/// Opens the database, first without one of the disks if this says so, and compares the lists.
fn reopen(disks: &[FakeDisk], story: &mut Story, left_out: Option<usize>) -> Quiet {
    check_unique(&lists(disks));
    if let Some(left_out) = left_out {
        let mut some = disks.to_vec();
        some.remove(left_out);
        let mut database = Quiet::open(&some, true).unwrap();
        // A collection that is only on the missing disk is not known yet.
        let mut without = story.clone();
        without.after_opening(&database.collections);
        let result = without.create(&mut database, "too early", Keys::Plain);
        assert!(matches!(result, Err(Error::Missing(_))), "{result:?}");
        for (name, (keys, _)) in without.sure.clone() {
            without.create(&mut database, &name, keys).unwrap();
        }
        // What was seen stays.
        story.sure = without.sure;
    }
    let database = Quiet::open(disks, false).unwrap();
    story.after_opening(&database.collections);
    let lists = lists(disks);
    check_unique(&lists);
    assert!(lists.iter().all(|list| *list == lists[0]), "{lists:?}");
    assert_eq!(lists[0].len(), story.sure.len());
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
    assert_eq!(database.recovery().ignored_bytes, 0);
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
        let mut seen = [0; 5];
        for step in 1.. {
            let mut was_hit = false;
            for seed in 0..25 {
                was_hit |= fail_once(count, bad as usize, fault(step), seed, &mut seen);
            }
            if !was_hit {
                assert!(step > 2, "it has more steps than that");
                break;
            }
        }
        seen
    };
    let seen = thread::scope(|scope| {
        let threads: Vec<_> = cases.iter().map(|case| scope.spawn(|| run(case))).collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 5], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("{seen:?}");
    assert!(seen.iter().all(|&count| count > 50), "{seen:?}");
}

/// Gives whether the fault has hit something. Counts the answers, and what was there later although
/// nobody knew.
fn fail_once(count: u64, bad: usize, fault: Fault, seed: u64, seen: &mut [usize; 5]) -> bool {
    let disks: Vec<_> = (0..count).map(|at| FakeDisk::new(seed + at)).collect();
    let mut database = Quiet::open(&disks, false).unwrap();
    let mut story = Story::default();
    story.create(&mut database, "first", Keys::Plain).unwrap();
    disks[bad].plan(fault);
    match story.create(&mut database, "second", Keys::WithPartition) {
        Ok(()) => seen[0] += 1,
        Err(Error::NotSaved(_)) => seen[1] += 1,
        Err(Error::ResultUnknown(_)) => seen[2] += 1,
        Err(error) => panic!("{error}"),
    }
    // The program can stop, try again, or want something else.
    let next = match seed % 4 {
        1 => Some(("second", Keys::WithPartition)),
        2 => Some(("second", Keys::Plain)),
        3 => Some(("third", Keys::Plain)),
        _ => None,
    };
    if let Some((name, keys)) = next {
        let _ = story.create(&mut database, name, keys);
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
    let before = lists(&disks);
    let is_unknown = story.maybe.contains_key("second");
    let left_out = (count > 1 && seed % 5 < 3).then_some(seed as usize % count as usize);
    let mut database = reopen(&disks, &mut story, left_out);
    if is_unknown {
        seen[3 + usize::from(story.sure.contains_key("second"))] += 1;
    }
    // Creating it again finishes it, with the number that it had on any disk.
    let second = story.sure.get("second").copied();
    if second.is_none_or(|(keys, _)| keys == Keys::WithPartition) {
        story
            .create(&mut database, "second", Keys::WithPartition)
            .unwrap();
        let number = story.sure["second"].1;
        let mut known = before.iter().flatten();
        assert!(known.all(|(name, known, _)| name != "second" || *known == number));
    }
    story.create(&mut database, "last", Keys::Plain).unwrap();
    drop(database);
    reopen(&disks, &mut story, None);
    was_hit
}

/// Lives of a database that end in a crash each time. Collections are created while disks fail, are
/// left out and added. `COLLECTION_LIVES` says how many of them, if not as many as usual.
#[test]
fn random_lives_with_collections() {
    let lives = std::env::var("COLLECTION_LIVES");
    let lives: u64 = lives.map_or(800, |lives| lives.parse().unwrap());
    let run = |thread: u64| {
        let mut seen = [0; 5];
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
        seen.fold([0; 5], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("{seen:?}");
    assert!(seen.iter().all(|&count| count > 100), "{seen:?}");
}

fn random_lives(seed: u64) -> [usize; 5] {
    let mut seen = [0; 5];
    let mut random = Random(seed);
    let count = 1 + random.below(3) as u64;
    let disks = (0..count).map(|at| FakeDisk::new(seed * 8 + at));
    let mut disks: Vec<_> = disks.collect();
    let mut story = Story::default();
    Quiet::open(&disks, false).unwrap();
    for life in 0..6 {
        let fail_some = |random: &mut Random, disks: &[FakeDisk], most: usize| {
            let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
            let fault = faults[random.below(4)](1 + random.below(most) as u64);
            disks[random.below(disks.len())].plan(fault);
        };
        // Opening can be interrupted too, also while it adds a disk.
        let is_growing = disks.len() < 4 && life % 2 == 1;
        if is_growing {
            disks.push(FakeDisk::new(seed * 8 + 4 + life));
        }
        fail_some(&mut random, &disks, 40);
        match Quiet::open(&disks, false) {
            Ok(mut database) => {
                assert_eq!(database.stores.len(), disks.len());
                story.after_opening(&database.collections);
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
                seen[3] += usize::from(is_growing);
            }
            Err(Error::Io(_) | Error::NotSaved(_) | Error::ResultUnknown(_)) => seen[4] += 1,
            Err(error) => panic!("{error}"),
        }
        let is_cut = disks.iter().any(FakeDisk::power_is_off) || random.chance(50);
        let mut end = |disk: &FakeDisk| match is_cut {
            true => disk.after_power_cut(random.next()),
            false => disk.after_kill(),
        };
        disks = disks.iter().map(&mut end).collect();
        // A disk that was just added has no list that counts until this has worked.
        story.after_opening(&Quiet::open(&disks, false).unwrap().collections);
        let left_out = (disks.len() > 1 && random.chance(40)).then(|| random.below(disks.len()));
        reopen(&disks, &mut story, left_out);
    }
    seen
}

/// A disk is emptied and taken off the list. It gets no new collections after that, and is not
/// needed to create some.
#[tokio::test]
async fn a_removed_disk_is_not_needed_any_more() {
    let disks = new_disks(3);
    let database = open(&disks, Options::default()).await.unwrap();
    let mut story = Story::default();
    let result = story.create_in(&database, "first", Keys::Plain).await;
    result.unwrap();
    // The one that is only half there is finished without the disk that is gone.
    disks[2].plan(Fault::Fail(1));
    let result = story.create_in(&database, "second", Keys::Plain).await;
    assert!(matches!(result, Err(Error::ResultUnknown(_))), "{result:?}");
    database.drain(3).await.unwrap();
    let before = disks[2].read(COLLECTIONS);
    disks[2].plan(Fault::Broken(1));
    for name in ["third", "second"] {
        let result = story.create_in(&database, name, Keys::Plain).await;
        result.unwrap();
    }
    assert_eq!(disks[2].read(COLLECTIONS), before);
    database.close().await;
    reopen(&disks[..2], &mut story, None);
    assert_eq!(story.sure.len(), 3);
}

/// After a failed flush, nobody knows what the list on that disk says. Nothing is added to it before
/// it was read again. Everything else goes on.
#[tokio::test]
async fn a_failed_flush_ends_creating_until_the_next_opening() {
    for bad in 0..2 {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let mut story = Story::default();
        story
            .create_in(&database, "first", Keys::Plain)
            .await
            .unwrap();
        disks[bad].plan(Fault::Fail(2));
        let result = story.create_in(&database, "second", Keys::Plain).await;
        assert!(matches!(result, Err(Error::ResultUnknown(_))), "{result:?}");
        for name in ["second", "third"] {
            let steps: Vec<_> = disks.iter().map(FakeDisk::steps).collect();
            let result = story.create_in(&database, name, Keys::Plain).await;
            assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
            assert_eq!(disks.iter().map(FakeDisk::steps).collect::<Vec<_>>(), steps);
        }
        // This one is found in memory.
        story
            .create_in(&database, "first", Keys::Plain)
            .await
            .unwrap();
        let first = database.collection("first").unwrap();
        database
            .commit(set(&first, "key", *b"value"))
            .await
            .unwrap();
        database.close().await;
        let mut database = reopen(&disks, &mut story, None);
        assert!(story.sure.contains_key("second"));
        let result = story.create(&mut database, "third", Keys::Plain);
        result.unwrap();
    }
}

/// Writing fails on the second disk, but it can be used again right after that. The next one who
/// creates something finishes the first one.
#[tokio::test]
async fn a_half_created_collection_is_finished_first() {
    for name in ["second", "third"] {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let mut story = Story::default();
        disks[1].plan(Fault::Fail(1));
        let result = story.create_in(&database, "second", Keys::Plain).await;
        assert!(matches!(result, Err(Error::ResultUnknown(_))), "{result:?}");
        assert_eq!(
            lists(&disks).iter().map(BTreeSet::len).collect::<Vec<_>>(),
            [1, 0]
        );
        // Another kind of keys would be a second collection with this name.
        let result = story
            .create_in(&database, "second", Keys::WithPartition)
            .await;
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
        // It fails again. Nothing is known about the third one, so only the second can be there.
        disks[1].plan(Fault::Fail(1));
        let result = database.create_collection(name, Keys::Plain).await;
        match name {
            "second" => assert!(matches!(result, Err(Error::ResultUnknown(_)))),
            _ => assert!(matches!(result, Err(Error::NotSaved(_)))),
        }
        let made = database.create_collection(name, Keys::Plain).await.unwrap();
        assert_eq!(made.entry().number.0, if name == "second" { 1 } else { 2 });
        let second = database.collection("second").unwrap();
        assert_eq!(second.entry().number.0, 1);
        let lists = lists(&disks);
        assert_eq!(
            (lists[0].len(), &lists[0]),
            (made.entry().number.0 as usize, &lists[1])
        );
        database.close().await;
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
    assert!(lists(&disks).iter().all(|list| list.len() == 1));
    for left_out in [None, Some(0), Some(1)] {
        reopen(&disks, &mut story, left_out);
    }
}

/// The caller stops waiting. The collection is created all the same, also if the database is closed
/// or dropped right after that.
#[tokio::test]
async fn nobody_has_to_wait_for_a_new_collection() {
    for end in 0..3 {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let gate = disks[1].hold_only(&[Work::Write, Work::Flush]);
        {
            let mut create = pin!(database.create_collection("orders", Keys::Plain));
            let wait = Duration::from_millis(50);
            let result = tokio::time::timeout(wait, create.as_mut()).await;
            assert!(result.is_err());
        }
        // It is not on every disk, so nobody can use it yet.
        assert!(database.collection("orders").is_none());
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(gate);
        });
        match end {
            0 => {
                while database.collection("orders").is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                database.close().await;
            }
            1 => database.close().await,
            _ => drop(database),
        }
        // After closing, another program can open the folder, so nothing may be written any more.
        let start = Instant::now();
        while lists(&disks).iter().any(|list| list.len() != 1) {
            assert!(end == 2 && start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        release.join().unwrap();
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
    check_unique(&lists(&disks));
    Arc::into_inner(database).unwrap().close().await;
    let lists = lists(&disks);
    assert!(
        lists
            .iter()
            .all(|list| list.len() == 20 && *list == lists[0])
    );
}

/// A disk that does not know the list could give out numbers again.
#[tokio::test]
async fn a_missing_or_damaged_list_is_noticed() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    for name in ["one", "two", "three"] {
        database.create_collection(name, Keys::Plain).await.unwrap();
    }
    database.close().await;
    let expect_damage = async |disks: &[FakeDisk], options: Options| {
        let error = open(disks, options).await.err().unwrap();
        let Error::Damaged { file, .. } = &error else {
            panic!("{error}");
        };
        assert_eq!(file, "store 2/COLLECTIONS");
    };
    let bad: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
    bad[1].delete(COLLECTIONS);
    expect_damage(&bad, Options::default()).await;
    expect_damage(&bad[1..], without_missing()).await;

    let good = disks[1].read(COLLECTIONS);
    let last = good.len() - 24 - 8 - 5;
    for at in 0..good.len() {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        let bad: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
        bad[1].overwrite(COLLECTIONS, &bytes);
        if at < last {
            expect_damage(&bad, Options::default()).await;
            continue;
        }
        // This looks as if a crash had cut it off. But the other disk still has it.
        let database = open(&bad, Options::default()).await.unwrap();
        assert!(database.recovery().ignored_bytes > 0);
        assert_eq!(database.collection("three").unwrap().entry().number.0, 3);
        database.close().await;
        // Without the other disk, it is not there any more, but nobody else gets its number.
        let single = new_disks(1);
        let database = open(&single, Options::default()).await.unwrap();
        for name in ["one", "two", "three"] {
            database.create_collection(name, Keys::Plain).await.unwrap();
        }
        database.close().await;
        let mut bytes = single[0].read(COLLECTIONS);
        bytes[at] ^= 1;
        single[0].overwrite(COLLECTIONS, &bytes);
        let database = open(&single, Options::default()).await.unwrap();
        assert!(database.collection("three").is_none());
        assert!(database.recovery().ignored_bytes > 0);
        let new = database
            .create_collection("four", Keys::Plain)
            .await
            .unwrap();
        assert_eq!(new.entry().number.0, 4);
        database.close().await;
    }
}

/// The first group of an added disk has the whole list. It was complete before the file got its name,
/// so a crash cannot have cut it off.
#[tokio::test]
async fn a_damaged_whole_list_is_never_taken_for_a_crash() {
    let disks = new_disks(1);
    open(&disks, Options::default())
        .await
        .unwrap()
        .close()
        .await;
    let names: Vec<_> = (1..=20).map(|number| format!("name{number}")).collect();
    let entries = (1..).zip(&names);
    let entries: Vec<_> = entries
        .map(|(number, name)| entry(number, Keys::Plain, name))
        .collect();
    make_list(&disks[0], 1, &entries).unwrap();
    let mut bytes = disks[0].read(COLLECTIONS);
    let database = open(&disks, Options::default()).await.unwrap();
    assert_eq!(database.collections().len(), 20);
    database.close().await;
    *bytes.last_mut().unwrap() ^= 1;
    disks[0].overwrite(COLLECTIONS, &bytes);
    let error = open(&disks, Options::default()).await.err().unwrap();
    assert!(matches!(error, Error::Damaged { .. }), "{error}");
}

#[tokio::test]
async fn lists_that_do_not_fit_together_are_damage() {
    let one = entry(1, Keys::Plain, "one");
    for (other, is_good) in [
        (entry(2, Keys::Plain, "two"), true),
        (one.clone(), true),
        // The same number with two meanings.
        (entry(1, Keys::Plain, "two"), false),
        (entry(1, Keys::WithPartition, "one"), false),
        // One name with two numbers.
        (entry(2, Keys::Plain, "one"), false),
    ] {
        // On two disks, and in the list of one.
        for lists in [
            [vec![one.clone()], vec![other.clone()]],
            [vec![], vec![one.clone(), other.clone()]],
        ] {
            if lists[1] == [one.clone(), one.clone()] {
                continue;
            }
            let disks = new_disks(2);
            open(&disks, Options::default())
                .await
                .unwrap()
                .close()
                .await;
            for ((disk, store_no), list) in disks.iter().zip(1..).zip(&lists) {
                make_list(disk, store_no, list).unwrap();
            }
            match open(&disks, Options::default()).await {
                Ok(database) => {
                    assert!(is_good, "{lists:?}");
                    database.close().await;
                    let lists = super::collections::lists(&disks);
                    assert_eq!(lists[0], lists[1]);
                }
                Err(Error::Damaged { file, .. }) => {
                    assert!(!is_good);
                    assert_eq!(file, "store 2/COLLECTIONS");
                }
                Err(error) => panic!("{error}"),
            }
        }
    }
}

/// Without the `STORE` file, it looks as if there had never been a database here.
#[tokio::test]
async fn collections_without_a_store_file_are_damage() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    database
        .create_collection("orders", Keys::Plain)
        .await
        .unwrap();
    database.close().await;
    disks[0].delete("STORE");
    let error = open(&disks, Options::default()).await.err().unwrap();
    assert!(matches!(error, Error::Damaged { .. }), "{error}");
}

/// A hundred thousand collections are found at once, and opening does not take long.
#[tokio::test]
async fn there_can_be_many_collections() {
    const COUNT: u32 = 100_000;
    let mut disks = new_disks(1);
    open(&disks, Options::default())
        .await
        .unwrap()
        .close()
        .await;
    let name = |number: u32| format!("collection {number}");
    let entries: Vec<_> = (1..=COUNT)
        .map(|number| entry(number, Keys::WithPartition, &name(number)))
        .collect();
    make_list(&disks[0], 1, &entries).unwrap();
    // The second disk gets all of them too.
    disks.push(FakeDisk::new(9));
    let start = Instant::now();
    let database = open(&disks, Options::default()).await.unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    for number in (1..=COUNT).step_by(7) {
        let found = database.collection(&name(number)).unwrap();
        assert_eq!(found.entry().number.0, number);
    }
    assert_eq!(database.collections().len(), COUNT as usize);
    let before = disks[0].read(COLLECTIONS).len();
    let new = database
        .create_collection("new", Keys::Plain)
        .await
        .unwrap();
    assert_eq!(new.entry().number.0, COUNT + 1);
    // Only the new one is added, and the others are not written again.
    let [one, other] = [0, 1].map(|at| disks[at].read(COLLECTIONS).len());
    assert_eq!(one, before + 24 + 8 + 3);
    assert!(one < 40 * COUNT as usize && one == other, "{one} {other}");
    database.close().await;
    let database = open(&disks, Options::default()).await.unwrap();
    assert!(database.collection("new").is_some());
    assert!(database.collection(&name(COUNT)).is_some());
    database.close().await;
}

/// Past a limit, a list would not fit in one group of the file any more. Before that, a new one is
/// refused, and nothing is written.
#[test]
fn a_million_collections_are_the_most() {
    let disks = new_disks(1);
    Quiet::open(&disks, false).unwrap();
    let entries: Vec<_> = (1..1_000_000)
        .map(|number| entry(number, Keys::Plain, &number.to_string()))
        .collect();
    make_list(&disks[0], 1, &entries).unwrap();
    let mut database = Quiet::open(&disks, false).unwrap();
    let last = database.create("the last one", Keys::Plain).unwrap();
    assert_eq!(last.number, CollectionNo(1_000_000));
    let steps = disks[0].steps();
    let result = database.create("one too many", Keys::Plain);
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    // The others can still be found.
    assert_eq!(database.create("77", Keys::Plain).unwrap().number.0, 77);
    assert_eq!(disks[0].steps(), steps);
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
