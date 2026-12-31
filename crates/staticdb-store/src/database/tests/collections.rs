//! The list of collections, with crashes and broken disks at every step of creating one.

use std::collections::{BTreeMap, BTreeSet};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

use super::deleting::go_on_until_held;
use super::random::pull_the_plug;
use super::*;
use crate::collections::testing::{all_kinds, other_kinds};
use crate::collections::{CollectionNo, Collections, Entry};
use crate::members::{List, StoreFile, write};
use crate::opening::{Source, open_stores};
use crate::partitions::Table;
use staticdb_disk::OpenStore;
use staticdb_files::fake::Work;
use staticdb_types::testing::Random;

const STORE: &str = "STORE";

/// What the list on this disk says, whoever has it open.
pub(super) fn file_of(disk: &FakeDisk) -> StoreFile {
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

    fn create(&mut self, name: &str, kind: &Kind) -> Result<Entry, Error> {
        if let Some(entry) = self.usable.find(name) {
            return entry.check_kind(kind).map(|()| entry);
        }
        self.list.create(name, kind)?;
        self.usable.set(self.list.collections());
        Ok(self.usable.find(name).unwrap())
    }

    fn delete(&mut self, name: &str) -> Result<bool, Error> {
        let result = self.list.delete(name);
        if self.list.find(name).is_none() {
            self.usable.remove(name);
        }
        if result.is_ok() {
            self.usable.set(self.list.collections());
        }
        result
    }
}

/// What one list says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Names {
    /// The number of the next collection.
    next: u32,
    all: BTreeMap<String, Known>,
}

/// The kind and the number of a collection, and whether it is closing.
type Known = (Kind, u32, bool);

fn known(entries: &[Entry]) -> BTreeMap<String, Known> {
    let known = |one: &Entry| (one.kind.clone(), one.number.0, one.is_closing);
    let entries = entries.iter();
    entries
        .map(|one| (one.name.to_string(), known(one)))
        .collect()
}

impl Names {
    /// Nobody can tell whether these are deleted as long as a disk is missing. Otherwise, they are not.
    fn all_in_use(mut self) -> Self {
        for (_, _, is_closing) in self.all.values_mut() {
            *is_closing = false;
        }
        self
    }
}

/// What the lists can say after all that a program has done and was told.
#[derive(Debug, Clone)]
pub(super) struct Story {
    /// The lists that the disks can have, from the oldest to the newest. If a change was confirmed, no
    /// older one is possible.
    possible: Vec<Names>,
    /// The list of the open database, with all that was not finished.
    now: Names,
    /// What can be used in it.
    usable: BTreeMap<String, Known>,
    /// Nothing has failed since it was opened or has saved its list.
    is_saved: bool,
}

impl Default for Story {
    fn default() -> Self {
        let new = Names {
            next: 1,
            all: BTreeMap::new(),
        };
        Self {
            possible: vec![new.clone()],
            now: new,
            usable: BTreeMap::new(),
            is_saved: true,
        }
    }
}

impl Story {
    /// Creates a collection, and compares the answer and all collections with what they should be.
    fn create(&mut self, database: &mut Quiet, name: &str, kind: &Kind) -> Result<(), Error> {
        let result = database.create(name, kind);
        self.created(name, kind, &result);
        self.check(&database.collections());
        result.map(drop)
    }

    fn delete(&mut self, database: &mut Quiet, name: &str) -> Result<bool, Error> {
        let result = database.delete(name);
        self.deleted(name, &result);
        self.check(&database.collections());
        result
    }

    /// The same with the real thing.
    pub(super) async fn create_in(
        &mut self,
        database: &Database,
        name: &str,
        kind: &Kind,
    ) -> Result<(), Error> {
        let result = database.create_collection(name, kind).await;
        let result = result.map(|collection| collection.entry().clone());
        self.created(name, kind, &result);
        self.check(&database.router.collections().all());
        result.map(drop)
    }

    pub(super) async fn delete_in(
        &mut self,
        database: &Database,
        name: &str,
    ) -> Result<bool, Error> {
        let result = database.delete_collection(name).await;
        self.deleted(name, &result);
        self.check(&database.router.collections().all());
        result
    }

    fn created(&mut self, name: &str, kind: &Kind, result: &Result<Entry, Error>) {
        if matches!(result, Err(Error::Unavailable | Error::Missing(_))) {
            return assert!(!self.usable.contains_key(name));
        }
        if let Some((known, number, _)) = self.now.all.get(name) {
            // It can be there without being finished.
            if known != kind {
                return assert!(matches!(result, Err(Error::Invalid(_))));
            }
            if self.usable.contains_key(name) {
                return assert_eq!(result.as_ref().unwrap().number.0, *number);
            }
        } else {
            let new = (kind.clone(), self.now.next, false);
            self.now.all.insert(name.to_owned(), new);
            self.now.next += 1;
        }
        self.saved(result);
        if let Ok(entry) = result {
            assert_eq!(known(std::slice::from_ref(entry))[name], self.usable[name]);
        }
    }

    fn deleted(&mut self, name: &str, result: &Result<bool, Error>) {
        if matches!(result, Err(Error::Unavailable | Error::Missing(_))) {
            return;
        }
        let mut closing = self.now.clone();
        let was_there = match closing.all.get_mut(name) {
            Some((_, _, is_closing)) => {
                *is_closing = true;
                if matches!(result, Err(Error::NotSaved { .. })) {
                    self.is_saved = false;
                    return self.possible.push(closing);
                }
                // The first round is over, so all disks have at least this.
                self.possible = vec![closing];
                self.now.all.remove(name);
                self.usable.remove(name);
                true
            }
            None if self.is_saved => return assert!(matches!(result, Ok(false))),
            None => false,
        };
        self.saved(result);
        assert!(result.as_ref().is_ok_and(|result| *result == was_there) || result.is_err());
    }

    /// The database has written its list.
    fn saved<T>(&mut self, result: &Result<T, Error>) {
        self.is_saved = result.is_ok();
        match result {
            Ok(_) => {
                self.possible = vec![self.now.clone()];
                self.usable = self.now.all.clone();
            }
            Err(Error::ResultUnknown { .. }) => self.possible.push(self.now.clone()),
            Err(error) => panic!("{error}"),
        }
    }

    fn check(&self, collections: &[Entry]) {
        assert_eq!(known(collections), self.usable, "{self:?}");
    }

    /// The database was opened again with all of its disks.
    pub(super) fn after_opening(&mut self, collections: &[Entry]) {
        let found = known(collections);
        self.possible
            .retain(|list| list.clone().all_in_use().all == found);
        let newest = self.possible.last();
        let newest = newest.unwrap_or_else(|| panic!("nobody has made {found:?}"));
        self.now = newest.clone().all_in_use();
        self.usable = found;
        self.is_saved = true;
    }

    /// It was opened without some of them. They can have a newer list, but not an older one that counts.
    pub(super) fn after_opening_some(&mut self, collections: &[Entry]) {
        let found = known(collections);
        let at = self.possible.iter().position(|list| list.all == found);
        let at = at.unwrap_or_else(|| panic!("nobody has made {found:?}: {self:?}"));
        self.possible.drain(..at);
        self.usable = found;
    }

    /// A kind for a collection with this name. If there is one, it is often the one that it has.
    pub(super) fn some_kind(&self, name: &str, random: &mut Random) -> Kind {
        match self.now.all.get(name) {
            Some((kind, ..)) if random.chance(50) => kind.clone(),
            _ => all_kinds().swap_remove(random.below(24)),
        }
    }

    pub(super) fn is_usable(&self, name: &str) -> bool {
        self.usable.contains_key(name)
    }

    /// Whether creating it was not finished.
    fn is_unknown(&self, name: &str) -> bool {
        self.now.all.contains_key(name) && !self.is_usable(name)
    }
}

fn fields(entry: &Entry) -> (String, Kind, u32) {
    (entry.name.to_string(), entry.kind.clone(), entry.number.0)
}

/// Opens the database, first without one of the disks if this says so. All lists are the same then.
fn reopen(disks: &[FakeDisk], story: &mut Story, left_out: Option<usize>) -> Quiet {
    if let Some(left_out) = left_out {
        let mut some = disks.to_vec();
        some.remove(left_out);
        let mut database = Quiet::open(&some, true).unwrap();
        // What nobody was sure about may only be on the missing disk. But if it was seen, it stays.
        story.after_opening_some(&database.collections());
        let result = story.create(&mut database, "too early", &PLAIN);
        assert!(matches!(result, Err(Error::Missing(_))), "{result:?}");
        for name in ["first", "never there"] {
            let result = story.delete(&mut database, name);
            assert!(matches!(result, Err(Error::Missing(_))), "{result:?}");
        }
    }
    let database = Quiet::open(disks, false).unwrap();
    story.after_opening(&database.collections());
    let all: Vec<_> = disks.iter().map(file_of).collect();
    assert!(all.iter().all(|file| *file == all[0]), "{all:?}");
    let on_disk = Names {
        next: all[0].next_collection.0,
        all: known(&all[0].collections),
    };
    assert!(story.possible.contains(&on_disk), "{story:?}");
    assert_eq!(on_disk.all_in_use(), story.now);
    database
}

#[tokio::test]
async fn collections_are_found_by_name() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    assert!(database.collections().is_empty());
    assert!(database.collection("orders").is_none());
    let orders = database
        .create_collection("orders", &GROUPED)
        .await
        .unwrap();
    let steps = disks[0].steps();
    // It is there already, so nothing is written.
    let again = database
        .create_collection("orders", &GROUPED)
        .await
        .unwrap();
    assert_eq!(fields(again.entry()), fields(orders.entry()));
    let error = database.create_collection("orders", &PLAIN).await;
    assert!(matches!(error, Err(Error::Invalid(_))));
    assert_eq!(disks[0].steps(), steps);
    for name in ["photos", "Orders", "orders ", "ordérs"] {
        let other = database.create_collection(name, &PLAIN).await.unwrap();
        assert_ne!(other.entry().number, orders.entry().number);
    }
    let names = |database: &Database| -> Vec<_> {
        let all = database.collections().into_iter();
        all.map(|one| (one.name().to_owned(), one.kind().clone()))
            .collect()
    };
    let expected = ["Orders", "ordérs", "orders", "orders ", "photos"].map(|name| {
        let kind: &Kind = match name {
            "orders" => &GROUPED,
            _ => &PLAIN,
        };
        (name.to_owned(), kind.clone())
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
        let result = database.create_collection(name, &PLAIN).await;
        assert!(matches!(result, Err(Error::Invalid(_))), "{name:?}");
        assert!(database.collection(name).is_none());
        // The names of the keys follow the same rules.
        for is_id in [false, true] {
            let mut kind = GROUPED.clone();
            let partition_key = kind.partition_key.as_mut().unwrap();
            let field = if is_id { &mut kind.id } else { partition_key };
            field.name = name.as_str().into();
            let result = database.create_collection("good", &kind).await;
            assert!(matches!(result, Err(Error::Invalid(_))), "{name:?}");
        }
    }
    let mut twice = GROUPED.clone();
    twice.id.name = "user".into();
    let result = database.create_collection("good", &twice).await;
    assert!(matches!(result, Err(Error::Invalid(_))));
    assert_eq!(disks[0].steps(), steps);
    let good = ["x".repeat(255), "é".repeat(127), " ".into(), "/{}\\".into()];
    for name in &good {
        database.create_collection(name, &PLAIN).await.unwrap();
    }
    database.close().await;
    let database = open(&disks, Options::default()).await.unwrap();
    assert!(good.iter().all(|name| database.collection(name).is_some()));
    database.close().await;
}

/// Whoever creates a collection that is there gets it only if everything about it is the same, also
/// after opening again.
#[tokio::test]
async fn a_collection_never_changes_its_kind() {
    let disks = new_disks(1);
    for round in 0..2 {
        let database = open(&disks, Options::default()).await.unwrap();
        for (number, kind) in all_kinds().iter().enumerate() {
            let name = format!("name{number}");
            if round == 0 {
                database.create_collection(&name, kind).await.unwrap();
            }
            let steps = disks[0].steps();
            for other in other_kinds(kind) {
                let result = database.create_collection(&name, &other).await;
                assert!(matches!(result, Err(Error::Invalid(_))), "{other:?}");
            }
            let again = database.create_collection(&name, kind).await.unwrap();
            assert_eq!(again.kind(), kind);
            assert_eq!(disks[0].steps(), steps);
        }
        assert_eq!(database.collections().len(), 24);
        database.close().await;
    }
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
    story.create(&mut database, "first", &PLAIN).unwrap();
    disks[bad].plan(fault);
    match story.create(&mut database, "second", &GROUPED) {
        Ok(()) => seen[0] += 1,
        Err(Error::ResultUnknown { .. }) => seen[1] += 1,
        Err(error) => panic!("{error}"),
    }
    let is_unknown = story.is_unknown("second");
    // The program can stop, try again, or want something else.
    let next = match seed % 4 {
        1 => Some(("second", &GROUPED)),
        2 => Some(("second", &PLAIN)),
        3 => Some(("third", &PLAIN)),
        _ => None,
    };
    if let Some((name, kind)) = next {
        let result = story.create(&mut database, name, kind);
        if matches!(fault, Fault::Fail(_)) && disks[bad].steps() > 0 && is_unknown {
            // It only failed once. This also finishes what was not finished before.
            assert_eq!(result.is_ok(), seed % 4 != 2, "{result:?}");
            assert_eq!(story.is_usable("second"), seed % 4 != 2);
        }
        let _ = story.create(&mut database, "fourth", &PLAIN);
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
    let is_unknown = story.is_unknown("second");
    let left_out = (count > 1 && seed % 5 < 3).then_some(seed as usize % count as usize);
    let mut database = reopen(&disks, &mut story, left_out);
    if is_unknown {
        seen[2 + usize::from(story.is_usable("second"))] += 1;
    }
    // Creating it again gives the one that is there.
    let result = story.create(&mut database, "second", &GROUPED);
    result.unwrap();
    story.create(&mut database, "last", &PLAIN).unwrap();
    drop(database);
    reopen(&disks, &mut story, None);
    was_hit
}

/// The program was killed after the new list got its name, but before that was safe. Whoever opens the
/// database then sees the collection, so it has to stay.
#[test]
fn a_list_that_was_seen_stays() {
    let disks = new_disks(1);
    let mut database = Quiet::open(&disks, false).unwrap();
    disks[0].plan(Fault::Broken(5));
    let result = database.create("orders", &PLAIN);
    assert!(
        matches!(result, Err(Error::ResultUnknown { .. })),
        "{result:?}"
    );
    let disk = disks[0].after_kill();
    let database = Quiet::open(std::slice::from_ref(&disk), false).unwrap();
    assert_eq!(database.collections().len(), 1);
    for seed in 0..40 {
        assert_eq!(names_on(&disk.after_power_cut(seed)), ["orders"]);
    }
}

/// Lives of a database that end in a crash each time. Collections are created and deleted while disks
/// fail and are left out. `COLLECTION_LIVES` says how many of them, if not as many as usual.
#[test]
fn random_lives_with_collections() {
    let lives = std::env::var("COLLECTION_LIVES");
    let lives: u64 = lives.map_or(800, |lives| lives.parse().unwrap());
    let run = |thread: u64| {
        let mut seen = [0; 6];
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
        seen.fold([0; 6], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("{seen:?}");
    assert!(seen.iter().all(|&count| count > 100), "{seen:?}");
}

fn random_lives(seed: u64) -> [usize; 6] {
    let mut seen = [0; 6];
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
                    if random.chance(40) {
                        match story.delete(&mut database, &name) {
                            Ok(was_there) => seen[4] += usize::from(was_there),
                            Err(_) => seen[5] += 1,
                        }
                        continue;
                    }
                    let kind = story.some_kind(&name, &mut random);
                    match story.create(&mut database, &name, &kind) {
                        Ok(()) => seen[0] += 1,
                        Err(Error::ResultUnknown { .. }) => seen[1] += 1,
                        Err(_) => seen[2] += 1,
                    }
                }
            }
            Err(Error::Io { .. } | Error::NotSaved { .. } | Error::ResultUnknown { .. }) => {
                seen[3] += 1
            }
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
        let result = database.create_collection(name, &PLAIN).await;
        assert!(
            matches!(result, Err(Error::ResultUnknown { .. })),
            "{result:?}"
        );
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
    let result = database.create_collection("two", &PLAIN).await;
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
    for (bad, step) in (0..2).flat_map(|bad| (1..=6).map(move |step| (bad, step))) {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let mut story = Story::default();
        disks[bad].plan(Fault::Fail(step));
        let result = story.create_in(&database, "one", &PLAIN).await;
        assert!(
            matches!(result, Err(Error::ResultUnknown { .. })),
            "{result:?}"
        );
        assert!(database.collection("one").is_none());
        for other in other_kinds(&PLAIN) {
            let result = database.create_collection("one", &other).await;
            assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
        }
        // It fails again, and so does another one. The numbers stay the same.
        for name in ["one", "two"] {
            disks[bad].plan(Fault::Fail(step));
            let result = story.create_in(&database, name, &PLAIN).await;
            assert!(
                matches!(result, Err(Error::ResultUnknown { .. })),
                "{result:?}"
            );
        }
        let name = if step % 2 == 0 { "one" } else { "two" };
        story.create_in(&database, name, &PLAIN).await.unwrap();
        // All that were not finished before are there now.
        let all = database.router.collections().all();
        let expected = [("one", 1), ("two", 2)].map(|(name, no)| (name.into(), PLAIN.clone(), no));
        assert_eq!(all.iter().map(fields).collect::<Vec<_>>(), expected);
        database.close().await;
        reopen(&disks, &mut story, None);
    }
}

/// While a store has stopped or a disk is missing, its list could not be changed.
#[tokio::test]
async fn every_store_is_needed_to_change_the_list() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let mut story = Story::default();
    story.create_in(&database, "first", &PLAIN).await.unwrap();
    let key = key_in(&database, 2, 0);
    disks[1].plan(Fault::Fail(2));
    let first = database.collection("first").unwrap();
    let error = database.commit(set(&first, &key, *b"value")).await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::ResultUnknown { .. }), "{error}");
    let result = story.create_in(&database, "second", &PLAIN).await;
    assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
    for name in ["first", "second"] {
        let result = story.delete_in(&database, name).await;
        assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
    }
    story.create_in(&database, "first", &PLAIN).await.unwrap();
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
            let mut create = pin!(database.create_collection("orders", &PLAIN));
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

/// Two want a collection with the same name at the same moment, but of another kind. Only one gets it.
#[tokio::test]
async fn only_one_of_two_kinds_is_created() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    let [text, number] = [KeyType::Text, KeyType::Number].map(|id| kind(None, id));
    let gate = disks[0].hold_only(&[Work::Write]);
    let mut first = pin!(database.create_collection("orders", &text));
    go_on_until_held(first.as_mut(), &disks[0]).await;
    // By now, this one has seen that there is no such collection yet.
    let mut second = pin!(database.create_collection("orders", &number));
    let short = Duration::from_millis(50);
    assert!(tokio::time::timeout(short, second.as_mut()).await.is_err());
    drop(gate);
    assert_eq!(first.await.unwrap().kind(), &text);
    assert!(matches!(second.await, Err(Error::Invalid(_))));
    database.close().await;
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
                let keys = [&PLAIN, &GROUPED][task % 2];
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
    fn address<'a>(made: &Collection, user: &'a str) -> Address<'a> {
        match made.kind().partition_key {
            None => user.into(),
            Some(_) => (user, "one").into(),
        }
    }
    async fn find(made: &Collection, user: &str) -> Option<Vec<u8>> {
        value(made, address(made, user)).await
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
                        let made = database
                            .create_collection(&name, [&PLAIN, &GROUPED][number % 2])
                            .await;
                        let made = made.unwrap();
                        let user = format!("user{task}-{round}");
                        let text = format!("{name} {user}").into_bytes();
                        let changes = set(&made, address(&made, &user), text.clone());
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
    let entry = |number| Entry::new(CollectionNo(number), GROUPED.clone(), &name(number));
    file.collections = (1..COUNT).map(entry).collect();
    file.version += 1;
    write(&disks[0], 1, &file).unwrap();
    let start = Instant::now();
    let database = open(&disks, Options::default()).await.unwrap();
    let last = name(COUNT);
    let last = database.create_collection(&last, &GROUPED);
    assert_eq!(last.await.unwrap().entry().number.0, COUNT);
    let taken = start.elapsed();
    assert!(taken < Duration::from_secs(10), "{taken:?}");
    let before = file_of(&disks[0]);
    let result = database.create_collection("too many", &PLAIN).await;
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    assert!(file_of(&disks[0]) == before);
    database.close().await;
    let database = open(&disks, Options::default()).await.unwrap();
    assert_eq!(database.collections().len(), COUNT as usize);
    for number in 1..=COUNT {
        let found = database.collection(&name(number)).unwrap();
        assert_eq!(found.entry().number.0, number);
    }
    // There is room for one more after one was deleted.
    let was_there = database.delete_collection(&name(5000)).await;
    assert!(was_there.unwrap());
    let last = database.create_collection("too many", &PLAIN).await;
    assert_eq!(last.unwrap().entry().number.0, COUNT + 1);
    let result = database.create_collection(&name(5000), &PLAIN).await;
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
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
    let last = database.create("last", &PLAIN).unwrap();
    assert_eq!(last.number, CollectionNo(u32::MAX - 1));
    let result = database.create("one too many", &PLAIN);
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    assert_eq!(database.create("last", &PLAIN).unwrap(), last);
    // Deleting one gives no number back.
    assert!(database.delete("last").unwrap());
    let result = database.create("last", &PLAIN);
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
}

/// The disks ask for every key that they have. In doubt, it stays.
#[test]
fn only_what_was_deleted_is_not_needed() {
    let mut database = Quiet::open(&new_disks(1), false).unwrap();
    let key = |entry: &Entry| {
        let address = match entry.kind.partition_key {
            None => "user".into(),
            Some(_) => ("user", "one").into(),
        };
        Address::key_in(address, entry).unwrap()
    };
    let create =
        |database: &mut Quiet, name: &str, kind: &Kind| database.create(name, kind).unwrap();
    let orders = create(&mut database, "orders", &GROUPED);
    let notes = create(&mut database, "notes", &GROUPED);
    let users = create(&mut database, "users", &PLAIN);
    let (number, is_needed) = database.list.needed();
    assert_eq!(number.0, 0);
    assert!(
        [&orders, &notes, &users]
            .iter()
            .all(|one| is_needed(&key(one)))
    );
    for (count, name) in [(1, "notes"), (2, "users")] {
        assert!(database.delete(name).unwrap());
        let (number, is_needed) = database.list.needed();
        assert_eq!(number.0, count);
        // It is asked for this one too, although it was created later.
        let later = create(&mut database, name, &PLAIN);
        for (entry, expected) in [
            (&orders, true),
            (&notes, false),
            (&users, count == 1),
            (&later, true),
        ] {
            assert_eq!(is_needed(&key(entry)), expected, "{entry:?}");
        }
        // Whatever these are, nobody has deleted them.
        for odd in [
            &b""[..],
            b"user",
            b"\x04\0user\x02\0\0",
            b"\0\0user\x02\0\0\0",
        ] {
            assert!(is_needed(odd));
        }
    }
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
        database.create_collection("orders", &PLAIN).await.unwrap();
        let orders = database.collection("orders").unwrap();
        database
            .commit(set(&orders, "key", *b"value"))
            .await
            .unwrap();
        assert_eq!(value(&orders, "key").await.unwrap(), b"value");
        database.close().await;
    });
}
