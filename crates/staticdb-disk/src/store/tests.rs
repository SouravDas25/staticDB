//! Crash, damage and random tests. They all run on the test disk, on one thread, and
//! print a seed or step that repeats a failure exactly.

mod cached;
mod checks;
mod clearing;
mod listing;
mod versions;

use super::commits::*;
use super::shared::*;
use super::testing::*;
use super::*;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::changes::{Change as KeyChange, Changes};
use crate::compaction::Limits;
use crate::manifest::MANIFEST;
use crate::stored::Stored;
use crate::wal;
use staticdb_files::Disk;
use staticdb_types::{ClearingNo, CommitNo, Error, Key, MAX_KEY, Version};

use checks::{Told, look_up, send, told};
use clearing::{Gone, check_cleared};
use listing::{Lists, check_lists, with_parts};

use crate::entries::write_commits;
use crate::table::TableInfo;
use crate::wal::Recovery;
use staticdb_files::fake::{FakeDisk, Fault};
use staticdb_files::testing::slots_in_use;
use staticdb_files::{GROUP_HEAD, HEADER, PageFile, Place, Room, Writing, write_group};
use staticdb_types::testing::{ODD_GROUP, Random, all_kinds_of_keys, in_group, joined, odd_key};

const FIRST_WAL: &str = "wal/000001.wal";
/// Everything stays in one memory table.
const LARGE: Settings = Settings {
    memory_table: 1 << 30,
    ..SMALL
};

fn open(disk: &FakeDisk, settings: Settings) -> Result<(Store, Recovery), Error> {
    Store::open(Arc::new(disk.clone()), settings, NO_LIMIT)
}

/// One step of merging. Gives `false` if there is nothing to do.
fn merge(store: &Store, everything: bool) -> io::Result<bool> {
    let mut files = [store.shared().open_file().unwrap()];
    let everything = everything.then(|| store.shared().last_commit());
    let done = store.shared().merge_tables(&mut files, everything)?;
    Ok(done != Done::Nothing)
}

/// Merges until there is nothing left to do.
fn merge_all(store: &Store, everything: bool) {
    while merge(store, everything).unwrap() {}
}

/// Commits like a program does: it writes large values first, and saves a full memory table
/// if it has to.
fn commit(store: &mut Store, group: &[Changes]) -> Result<CommitNo, Error> {
    let mut group = group.to_vec();
    for changes in &mut group {
        prepare(store, changes)?;
    }
    save_table_if_full(store)?;
    store.commit(&group)
}

/// Writes the large values of a commit.
fn prepare(store: &Store, changes: &mut Changes) -> Result<(), Error> {
    let mut file = store.shared().open_file()?;
    let written = store.shared().write_large(changes, &mut file)?;
    if !written.is_empty() {
        let flushed = store.shared().flush()?;
        for (key, value) in written {
            changes.set_large(&key, value.after(&flushed))?;
        }
    }
    Ok(())
}

/// Makes room for the next commit.
fn save_table_if_full(store: &Store) -> Result<(), Error> {
    if store.must_wait() && !store.shared().is_stopped() {
        let result = store.shared().save_full_table();
        result.map_err(|error| Error::NotSaved {
            store: None,
            error: Arc::new(error),
        })?;
    }
    Ok(())
}

/// How many sorted tables there are.
fn tables(store: &Store) -> usize {
    store.shared().now().0.tables.count()
}

fn wal_files(disk: &FakeDisk) -> Vec<String> {
    disk.list(wal::FOLDER).unwrap()
}

fn set(key: impl AsRef<[u8]>, value: &[u8]) -> Changes {
    let mut changes = Changes::new();
    changes.set(key, value).unwrap();
    changes
}

/// All keys that [`random_changes`] uses. Some are in groups, and some are not text.
fn random_key(number: usize) -> Key {
    match number {
        0..8 => in_group(format!("group{}", number / 4), format!("key{}", number % 4)),
        // Two of them are the start of the other two.
        8..12 => in_group(ODD_GROUP, odd_key([0, 1, 6, 7][number - 8])),
        12..20 => odd_key(number - 12),
        _ => Key::from(format!("key{number}").as_bytes()),
    }
}

const RANDOM_KEYS: usize = 30;

/// A few random changes. There are few keys, so they are often replaced and deleted.
fn random_changes(random: &mut Random) -> Changes {
    // Most values are saved in sorted tables. The others get slots of their own.
    let most = if random.chance(20) { 30_000 } else { 3000 };
    changes_up_to(random, most)
}

fn changes_up_to(random: &mut Random, most: usize) -> Changes {
    let mut changes = Changes::new();
    for _ in 0..=random.below(3) {
        let key = random_key(random.below(RANDOM_KEYS));
        if random.chance(25) {
            changes.delete(&key).unwrap();
        } else {
            let size = match random.below(4) {
                0 => 0,
                1 => random.below(20),
                2 => random.below(700),
                _ => random.below(most),
            };
            changes.set(&key, random.bytes(size)).unwrap();
        }
    }
    changes
}

/// The simple model that the store has to agree with.
fn after(objects: &Objects, group: &[Changes]) -> Objects {
    let mut objects = objects.clone();
    for (key, change) in group.iter().flat_map(Changes::iter) {
        match change {
            KeyChange::Set(object) => objects.insert(Key::from(key), object.clone()),
            KeyChange::Delete => objects.remove(key),
            KeyChange::SetLarge(..) => panic!("it is only used before the commit"),
        };
    }
    objects
}

/// The same with versions. The first commit of the group has this number.
fn versions_after(objects: &Versioned, group: &[Changes], first: CommitNo) -> Versioned {
    let mut objects = objects.clone();
    for (number, changes) in (first.0..).map(CommitNo).zip(group) {
        for (key, change) in changes.iter() {
            match change {
                KeyChange::Set(object) => {
                    objects.insert(Key::from(key), (object.clone(), Version(number)))
                }
                KeyChange::Delete => objects.remove(key),
                KeyChange::SetLarge(..) => panic!("it is only used before the commit"),
            };
        }
    }
    objects
}

/// Reads and compares every key that ever existed.
fn check_reads(store: &Store, expected: &Versioned) {
    let missing = [
        in_group("group1", "key4"),
        in_group(ODD_GROUP, b""),
        b"missing".into(),
        b"\0\xFF".into(),
        b"\xFF\xFF".into(),
    ];
    let mut file = store.shared().open_file().unwrap();
    for key in (0..RANDOM_KEYS).map(random_key).chain(missing) {
        let found = read_key(store, &key, &mut file);
        assert_eq!(found.as_ref(), expected.get(&key), "{}", key.escape_ascii());
    }
}

fn check_keys(store: &Store, keys: impl IntoIterator<Item = Key>, expected: &Objects) {
    let mut file = store.shared().open_file().unwrap();
    for key in keys {
        let object = read_key(store, &key, &mut file).map(|(object, _)| object);
        let expected = expected.get(&key);
        assert_eq!(object.as_ref(), expected, "{}", key.escape_ascii());
    }
}

/// What a program sees for a key: the object and its version, if there is one.
type Seen = Option<(Arc<[u8]>, Version)>;

/// Reads the way a program does.
fn read_key(store: &Store, key: &[u8], file: &mut PageFile) -> Seen {
    let found = match store.shared().get(key).unwrap() {
        Answer::Known(found) => found,
        Answer::OnDisk(search) => store.shared().search(&search, file).unwrap(),
    };
    found.map(|(value, version)| (read(value, file), version))
}

/// The versions that some keys have to have.
type Wanted = Vec<(Key, Option<Version>)>;

fn version_in(objects: &Versioned, key: &[u8]) -> Option<Version> {
    objects.get(key).map(|(_, version)| *version)
}

/// A few random checks. Most of them hold if the store has these objects.
fn random_checks(random: &mut Random, objects: &Versioned, last: CommitNo) -> Wanted {
    let mut wanted = Wanted::new();
    for _ in 0..=random.below(3) {
        let key = random_key(random.below(RANDOM_KEYS));
        let version = match random.below(20) {
            0 => None,
            1 => Some(Version(last)),
            2 => Some(Version(CommitNo(random.below(100) as u64))),
            _ => version_in(objects, &key),
        };
        wanted.push((key, version));
    }
    wanted
}

/// A commit, with what it was looked up for and the last commit at that time, if it has checks.
type Checked = (Changes, Option<(Wanted, CommitNo)>);

/// Checks that everybody was told the right thing about a group, and gives what the store has if
/// everything is saved that may be. `last` is the last commit before it.
fn judge(
    before: &Versioned,
    mut last: CommitNo,
    group: &[Checked],
    told: &[Told],
    last_sorted: CommitNo,
) -> Versioned {
    let mut now = before.clone();
    for ((changes, checks), told) in group.iter().zip(told) {
        let wanted = checks.iter().flat_map(|(wanted, _)| wanted);
        let mut wrong = wanted.filter(|(key, version)| version_in(&now, key) != *version);
        match told {
            Told::Saved(_) | Told::Unknown => {
                assert_eq!(wrong.next(), None, "it was based on something else");
                last.0 += 1;
                now = versions_after(&now, std::slice::from_ref(changes), last);
                if let Told::Saved(version) = told {
                    assert_eq!(*version, Version(last));
                }
            }
            Told::Changed | Told::Exists => {
                // It is about one of those that fail, but nobody may know that about the first one.
                assert!(wrong.any(|(_, version)| *told == Told::without(*version)));
            }
            Told::LookAgain => {
                let (_, since) = checks.as_ref().expect("it has checks");
                assert!(*since < last_sorted, "the writer could have known");
            }
            Told::NotSaved | Told::Unavailable => {}
            Told::Full | Told::Invalid => panic!("nothing is wrong with it"),
        }
    }
    let count = |wanted: fn(&Told) -> bool| told.iter().filter(|told| wanted(told)).count();
    let is_saved = |told: &_| matches!(told, Told::Saved(_) | Told::Changed | Told::Exists);
    let is_saved = count(is_saved) > 0;
    let is_unknown = count(|told| matches!(told, Told::Unknown)) > 0;
    let is_missing = count(|told| matches!(told, Told::NotSaved)) > 0;
    let outcomes = [is_saved, is_unknown, is_missing];
    assert!(outcomes.iter().filter(|is_it| **is_it).count() <= 1);
    now
}

/// The same as [`commit`], but those with a lookup are only saved if their checks hold. It fails
/// if the writer never got them.
fn commit_checked(
    store: &mut Store,
    group: Vec<(Changes, Option<Looked>)>,
) -> Result<Vec<Told>, Error> {
    let (mut commits, mut callers) = (Vec::new(), Vec::new());
    for (mut changes, looked) in group {
        prepare(store, &mut changes)?;
        let (waiting, caller) = send(changes, looked);
        commits.push(waiting);
        callers.push(caller);
    }
    save_table_if_full(store)?;
    store.save(commits);
    let told = callers.iter_mut().map(told);
    Ok(told.map(|told| told.expect("it is answered")).collect())
}

/// One of a few keys in the two collections that are in use now. [`random_key`] has none of them.
fn key_in(collections: [u64; 2], random: &mut Random) -> Key {
    let name = format!("{}/{}", collections[random.below(2)], random.below(3));
    in_group(format!("group{}", random.below(2)), name)
}

/// One change more, to one of these keys.
fn change_in(collections: [u64; 2], random: &mut Random, changes: &mut Changes) {
    let key = key_in(collections, random);
    if random.chance(25) {
        changes.delete(key).unwrap();
    } else {
        let most = [20, 700, 10_000][random.below(3)];
        let size = random.below(most);
        let value = random.bytes(size);
        changes.set(key, value).unwrap();
    }
}

/// What is counted in [`live`].
const COUNTS: usize = 14;

/// One store that lives through many faults, crashes and restarts. Now and then, a collection is
/// deleted, and the store is told about it later.
///
/// `possible` holds every state that the store may be in. It has more than one only
/// while the result of a commit is unknown.
fn live(seed: u64) -> [u64; COUNTS] {
    let mut random = Random(seed);
    let mut disk = FakeDisk::new(seed);
    let settings = with_parts(with_cache(SMALL, seed), seed / 3);
    let mut possible = vec![Versioned::new()];
    let [mut saved, mut not_saved, mut unknown, mut failed_opens] = [0; 4];
    let [mut saved_tables, mut failed_tables] = [0; 2];
    let [mut merges, mut failed_merges] = [0; 2];
    let [mut held, mut changed, mut looked_again] = [0; 3];
    let [mut deleted, mut forgotten, mut listed] = [0; 3];
    let mut gone = Gone::default();
    let mut said = ClearingNo(0);
    let mut collections = [0, 1];
    let objects = |store: &Store, gone: &Gone| {
        let mut objects = versioned_objects(store);
        objects.retain(|key, _| gone.is_needed(key));
        objects
    };
    for _ in 0..12 {
        let step = 1 + random.below(40) as u64;
        disk.plan(match random.below(8) {
            0 | 1 => Fault::None,
            2..=4 => Fault::PowerCut(step),
            5 => Fault::Fail(step),
            6 => Fault::Forget(step),
            _ => Fault::Broken(step),
        });
        let opening = Arc::new(disk.clone());
        match Store::open_with(opening, settings, NO_LIMIT, |opening| gone.tell(opening)) {
            Ok((mut store, _)) => {
                let mut now = objects(&store, &gone);
                assert!(possible.contains(&now), "a commit was lost or invented");
                possible = vec![now.clone()];
                check_slots(&store);
                said = check_cleared(&store, &gone, said);
                let mut file = store.shared().open_file().unwrap();
                // Uploads that never end, and readers of values that are replaced meanwhile.
                let mut uploads: Vec<Writing> = Vec::new();
                let mut reading: Vec<(Arc<Place>, Vec<u8>)> = Vec::new();
                // Reads that take long, with every value that their key had since they began.
                let mut slow: Vec<(Search, Vec<Seen>)> = Vec::new();
                // What was looked up for commits that come later.
                let mut early: Vec<(Looked, Wanted, CommitNo)> = Vec::new();
                let mut lists = Lists::default();
                check_lists(store.shared(), &now, |key| gone.is_needed(key));
                for _ in 0..random.below(20) {
                    if random.chance(15) {
                        let size = random.chance(50).then(|| 1 + random.below(200_000) as u64);
                        if let Ok(mut upload) = store.shared().start_upload(size) {
                            let part = random.bytes(4080 * 3);
                            let _ = store.shared().write_upload(&mut upload, &mut file, &part);
                            uploads.push(upload);
                        }
                    }
                    if random.chance(20) {
                        let values = store.shared().large.read().unwrap();
                        let value = values.iter().next().cloned();
                        reading.extend(value.map(|value| {
                            let bytes = read_large(&value, &mut file);
                            (value, bytes)
                        }));
                    }
                    if random.chance(20) {
                        uploads.clear();
                        // They hold on to tables that may be merged by now.
                        slow.clear();
                        for (value, bytes) in reading.drain(..) {
                            assert_eq!(read_large(&value, &mut file), bytes);
                        }
                        check_slots(&store);
                    }
                    if random.chance(30) {
                        let key = match random.chance(30) {
                            true => key_in(collections, &mut random),
                            false => random_key(random.below(RANDOM_KEYS)),
                        };
                        if let Answer::OnDisk(search) = store.shared().get(&key).unwrap() {
                            slow.push((search, vec![now.get(&key).cloned()]));
                        }
                    }
                    if !slow.is_empty() && random.chance(30) {
                        let (search, values) = slow.swap_remove(random.below(slow.len()));
                        let found = store.shared().search(&search, &mut file).unwrap();
                        let object =
                            found.map(|(value, version)| (read(value, &mut file), version));
                        assert!(values.contains(&object), "{}", search.key.escape_ascii());
                        assert_eq!(objects(&store, &gone), now);
                    }
                    // Usually a full table is saved some time before it has to be.
                    if store.shared().has_full_table() && random.chance(30) {
                        match store.shared().save_full_table() {
                            Ok(()) => saved_tables += 1,
                            Err(_) => failed_tables += 1,
                        }
                        assert_eq!(objects(&store, &gone), now);
                    }
                    if random.chance(30) {
                        match merge(&store, random.chance(20)) {
                            Ok(is_done) => merges += u64::from(is_done),
                            Err(_) => failed_merges += 1,
                        }
                        assert_eq!(objects(&store, &gone), now);
                    }
                    if random.chance(10) {
                        // Nobody needs one of the collections any more.
                        let next = *collections.iter().max().unwrap() + 1;
                        let name = std::mem::replace(&mut collections[random.below(2)], next);
                        gone.delete(name.to_string());
                        for objects in possible.iter_mut().chain([&mut now]) {
                            objects.retain(|key, _| gone.is_needed(key));
                        }
                        for (search, values) in &mut slow {
                            // It can find what was there when it began, or nothing.
                            values.push(now.get(&search.key).cloned());
                        }
                        lists.changed(&now);
                        deleted += 1;
                    }
                    if random.chance(20) {
                        gone.tell_store(&mut store);
                    }
                    let is_needed = |key: &[u8]| gone.is_needed(key);
                    lists.go_on(&mut random, store.shared(), &mut file, &now, is_needed);
                    if store.shared().should_save_early() && random.chance(50) {
                        let _ = store.save_early();
                    }
                    let last = store.last_saved();
                    if random.chance(30) {
                        let wanted = random_checks(&mut random, &now, last);
                        early.push((look_up(&store, &wanted), wanted, last));
                    }
                    // Checks can also be about the commits before them in the same group.
                    let (mut then, mut number) = (now.clone(), last);
                    let mut group: Vec<Checked> = Vec::new();
                    let mut commits = Vec::new();
                    for _ in 0..=random.below(3) {
                        let mut changes = random_changes(&mut random);
                        if random.chance(40) {
                            change_in(collections, &mut random, &mut changes);
                        }
                        let checks = if random.chance(50) {
                            None
                        } else if !early.is_empty() && random.chance(40) {
                            Some(early.swap_remove(random.below(early.len())))
                        } else {
                            let wanted = random_checks(&mut random, &then, number);
                            Some((look_up(&store, &wanted), wanted, last))
                        };
                        number.0 += 1;
                        then = versions_after(&then, std::slice::from_ref(&changes), number);
                        let (looked, checks) = match checks {
                            Some((looked, wanted, since)) => (Some(looked), Some((wanted, since))),
                            None => (None, None),
                        };
                        group.push((changes.clone(), checks));
                        commits.push((changes, looked));
                    }
                    match commit_checked(&mut store, commits) {
                        Ok(told) => {
                            let last_sorted = store.shared().now().0.last_sorted;
                            let next = judge(&now, last, &group, &told, last_sorted);
                            if told.contains(&Told::Unknown) {
                                possible.push(next);
                                unknown += 1;
                            } else if told.contains(&Told::NotSaved) {
                                not_saved += 1;
                            } else if told.contains(&Told::Unavailable) {
                                assert!(store.is_stopped());
                            } else if told.iter().any(|told| matches!(told, Told::Saved(_))) {
                                now = next;
                                possible = vec![now.clone()];
                                for (search, values) in &mut slow {
                                    values.push(now.get(&search.key).cloned());
                                }
                                lists.changed(&now);
                                saved += 1;
                            }
                            for (told, (_, checks)) in told.into_iter().zip(&group) {
                                let is_saved = matches!(told, Told::Saved(_));
                                held += u64::from(is_saved && checks.is_some());
                                let has_changed = matches!(told, Told::Changed | Told::Exists);
                                changed += u64::from(has_changed);
                                looked_again += u64::from(told == Told::LookAgain);
                            }
                        }
                        Err(Error::NotSaved { .. }) => not_saved += 1,
                        Err(Error::Unavailable) => assert!(store.is_stopped()),
                        Err(error) => panic!("{error}"),
                    }
                    let holds_nothing = uploads.is_empty() && reading.is_empty() && slow.is_empty();
                    if holds_nothing && !store.is_stopped() {
                        check_slots(&store);
                    }
                    assert_eq!(objects(&store, &gone), now);
                    check_reads(&store, &now);
                    said = check_cleared(&store, &gone, said);
                    // The store has said that nothing of these is left, so nobody remembers them.
                    forgotten += gone.forget(store.shared().cleared()) as u64;
                    if store.shared().is_stopped() {
                        // Nobody knows which slots the disk says are in use.
                        let pages = &store.shared().pages;
                        assert!(pages.reserve(&mut pages.start(), Room::For(1)).is_err());
                    }
                }
                listed += lists.ended;
                lists.end(store.shared(), &mut file, |key| gone.is_needed(key));
                check_lists(store.shared(), &now, |key| gone.is_needed(key));
            }
            Err(Error::Io { .. }) => failed_opens += 1,
            Err(error) => panic!("{error}"),
        }
        disk = if disk.power_is_off() || random.chance(50) {
            disk.after_power_cut(random.next())
        } else {
            disk.after_kill()
        };
    }
    [
        saved,
        not_saved,
        unknown,
        failed_opens,
        saved_tables,
        failed_tables,
        merges,
        failed_merges,
        held,
        changed,
        looked_again,
        deleted,
        forgotten,
        listed,
    ]
}

#[test]
fn random_lives() {
    const THREADS: u64 = 16;
    let totals = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|thread| scope.spawn(move || live_all((thread..3000).step_by(THREADS as usize))))
            .collect();
        let counts = threads.into_iter().map(|thread| thread.join().unwrap());
        counts.fold([0; COUNTS], add)
    });
    println!(
        "commits saved, not saved, unknown, failed opens, tables saved, failed, merges, failed, \
         checks held, failed, looked up again, collections deleted, forgotten, \
         lists: {totals:?}"
    );
    assert!(totals.iter().all(|&total| total > 500), "{totals:?}");
}

fn live_all(seeds: impl Iterator<Item = u64>) -> [u64; COUNTS] {
    seeds
        .map(|seed| {
            let result = std::panic::catch_unwind(|| live(seed));
            result.unwrap_or_else(|_| panic!("seed {seed} failed, see above"))
        })
        .fold([0; COUNTS], add)
}

fn add(a: [u64; COUNTS], b: [u64; COUNTS]) -> [u64; COUNTS] {
    std::array::from_fn(|i| a[i] + b[i])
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

/// Cuts the power at every single step of making a store and committing to it.
#[test]
fn power_cut_at_every_step() {
    let work = |disk: &FakeDisk| -> (Objects, Objects) {
        let mut random = Random(8);
        let mut sure = Objects::new();
        let Ok((mut store, _)) = open(disk, SMALL) else {
            return (sure.clone(), sure);
        };
        for _ in 0..40 {
            let group = [random_changes(&mut random), random_changes(&mut random)];
            let next = after(&sure, &group);
            if commit(&mut store, &group).is_err() {
                return (sure, next);
            }
            sure = next;
            // Failed merges change nothing.
            while !store.shared().is_stopped() && merge(&store, false).unwrap_or(false) {}
        }
        let levels = store.shared().now().0.tables.levels.len();
        assert!(disk.power_is_off() || levels > 1, "{levels}");
        (sure.clone(), sure)
    };
    let disk = FakeDisk::new(1);
    let (complete, _) = work(&disk);
    let steps = disk.steps();
    assert!(steps > 150 && !complete.is_empty(), "{steps}");

    let mut outcomes = [0; 2];
    for step in 1..=steps {
        let disk = FakeDisk::new(1);
        disk.plan(Fault::PowerCut(step));
        let (sure, maybe) = work(&disk);
        assert!(disk.power_is_off());
        for seed in 0..40 {
            let disk = disk.after_power_cut(seed);
            let (mut store, _) = open(&disk, SMALL)
                .unwrap_or_else(|error| panic!("step {step}, seed {seed}: {error}"));
            let found = objects(&store);
            assert!(found == sure || found == maybe, "step {step}, seed {seed}");
            outcomes[usize::from(found != sure)] += 1;

            // It has to work normally from here on.
            commit(&mut store, &[set("later", b"1")]).unwrap();
            let expected = objects(&store);
            let (store, recovery) = open(&disk.after_power_cut(seed), SMALL).unwrap();
            assert_eq!(objects(&store), expected);
            assert_eq!(recovery.ignored_bytes, 0);
        }
    }
    assert!(outcomes.iter().all(|&count| count > 50), "{outcomes:?}");
}

/// A disk with a few commits, and where the last group starts.
fn sample() -> (FakeDisk, Vec<u8>, usize, Objects, Objects) {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    let mut random = Random(3);
    for _ in 0..4 {
        store.commit(&[changes_up_to(&mut random, 3000)]).unwrap();
    }
    let before = objects(&store);
    let start = disk.read(FIRST_WAL).len();
    let mut last = changes_up_to(&mut random, 3000);
    last.set("empty", *b"").unwrap();
    last.set("photo", *b"\x89PNG").unwrap();
    store.commit(&[last, set("another", b"commit")]).unwrap();
    let bytes = disk.read(FIRST_WAL);
    let complete = objects(&store);
    (disk, bytes, start, before, complete)
}

#[test]
fn cut_at_every_byte_of_the_last_group() {
    let (disk, bytes, start, before, complete) = sample();
    for cut in start..=bytes.len() {
        disk.overwrite(FIRST_WAL, &bytes[..cut]);
        let (store, recovery) = open(&disk, LARGE).unwrap();
        if cut == bytes.len() {
            assert_eq!(objects(&store), complete);
            assert_eq!(
                recovery,
                Recovery {
                    commits: 6,
                    ignored_bytes: 0
                }
            );
        } else {
            let ignored_bytes = (cut - start) as u64;
            assert_eq!(objects(&store), before, "cut {cut}");
            assert_eq!(
                recovery,
                Recovery {
                    commits: 4,
                    ignored_bytes
                }
            );
        }
    }
}

#[test]
fn every_damaged_byte_is_noticed() {
    let (disk, bytes, start, before, _) = sample();
    let mut random = Random(9);
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 1 << random.below(8);
        disk.overwrite(FIRST_WAL, &bad);
        match open(&disk, LARGE) {
            // Damage to the last group looks like a crash. It is reported as unfinished.
            Ok((store, recovery)) => {
                assert!(at >= start, "byte {at}");
                assert_eq!(objects(&store), before, "byte {at}");
                assert_eq!(recovery.ignored_bytes, (bytes.len() - start) as u64);
            }
            Err(Error::Damaged { file, position, .. }) => {
                assert!(at < start, "byte {at}");
                assert_eq!(file, FIRST_WAL);
                assert!(position <= at as u64, "byte {at}");
            }
            Err(error) => panic!("byte {at}: {error}"),
        }
    }
}

/// Every group here is undamaged, but they are not the ones that were written.
#[test]
fn missing_and_repeated_groups_are_noticed() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    let mut ends = vec![HEADER];
    for i in 0..3 {
        store.commit(&[set(format!("key{i}"), b"1")]).unwrap();
        ends.push(disk.read(FIRST_WAL).len());
    }
    let bytes = disk.read(FIRST_WAL);
    let missing = [&bytes[..ends[1]], &bytes[ends[2]..]].concat();
    let repeated = [&bytes[..], &bytes[ends[2]..]].concat();
    for (bytes, start) in [(missing, ends[1]), (repeated, ends[3])] {
        disk.overwrite(FIRST_WAL, &bytes);
        let error = open(&disk, LARGE)
            .err()
            .expect("the groups are not in order");
        let Error::Damaged {
            position, problem, ..
        } = error
        else {
            panic!("{error}");
        };
        assert_eq!(
            (position, problem),
            (start as u64, "changes are missing or repeated")
        );
    }
}

/// Each commit has the next number. Everything else is damage, also in a group that is all right.
#[test]
fn a_gap_in_the_numbers_is_damage() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    commit(&mut store, &[set("a", b"1"), set("a", b"2")]).unwrap();
    drop(store);
    let changes = set("a", b"new");
    for (numbers, is_good) in [
        (&[3][..], true),
        (&[3, 4], true),
        (&[4], false),
        (&[2], false),
        (&[3, 5], false),
        (&[3, 3], false),
    ] {
        let disk = disk.after_kill();
        let start = wal::WalStart::FIRST;
        let opened = wal::Wal::open(Arc::new(disk.clone()), 1, start, |_| Ok(()));
        let commits = numbers.iter().map(|number| (CommitNo(*number), &changes));
        opened.unwrap().0.save(commits).unwrap();
        match open(&disk, LARGE) {
            Ok((store, _)) => assert!(is_good && store.last_saved().0 == *numbers.last().unwrap()),
            Err(Error::Damaged { .. }) => assert!(!is_good, "{numbers:?}"),
            Err(error) => panic!("{error}"),
        }
    }
}

/// A store with two WAL files, because its full memory table is not saved yet.
fn two_wal_files() -> (FakeDisk, Store) {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    store.commit(&[set("a", &[1; 3000])]).unwrap();
    store.commit(&[set("b", &[2; 3000])]).unwrap();
    store.commit(&[set("c", b"3")]).unwrap();
    assert_eq!(wal_files(&disk), ["000001.wal", "000002.wal"]);
    (disk, store)
}

#[test]
fn damage_in_an_older_file_is_noticed() {
    let (disk, store) = two_wal_files();
    let expected = objects(&store);
    let bytes = disk.read(FIRST_WAL);
    let second_group = HEADER + (bytes.len() - HEADER) / 2;

    // Even a file that was only cut off, because the next one exists.
    for cut in 0..bytes.len() {
        disk.overwrite(FIRST_WAL, &bytes[..cut]);
        let error = open(&disk, SMALL).err().expect("the file is not complete");
        // A cut between groups leaves a good file, but the next group is missing.
        let is_between = [HEADER, second_group].contains(&cut);
        let expected = ["wal/000001.wal", "wal/000002.wal"][usize::from(is_between)];
        assert!(matches!(error, Error::Damaged { file, .. } if file == expected));
    }
    disk.overwrite(FIRST_WAL, &bytes);
    let (store, _) = open(&disk, SMALL).unwrap();
    assert_eq!(objects(&store), expected);
    assert!(store.shared().has_full_table());

    disk.delete(FIRST_WAL);
    let error = open(&disk, SMALL).err().expect("a file is missing");
    assert!(matches!(error, Error::Damaged { file, .. } if file == FIRST_WAL));
}

#[test]
fn a_wal_file_is_deleted_once_its_table_is_saved() {
    let (disk, store) = two_wal_files();
    let expected = objects(&store);
    let copy = disk.after_kill();

    // The first two commits are in the full table.
    assert!(!store.shared().is_saved(CommitNo(2)));
    store.shared().save_full_table().unwrap();
    assert!(store.shared().is_saved(CommitNo(2)));
    assert_eq!(wal_files(&disk), ["000002.wal"]);
    assert_eq!((tables(&store), objects(&store)), (1, expected.clone()));
    assert!(!store.shared().has_full_table());
    // Nothing is waiting now.
    store.shared().save_full_table().unwrap();
    assert_eq!(tables(&store), 1);

    // Only the commits after that are read from the WAL.
    let (store, recovery) = open(&disk, SMALL).unwrap();
    assert_eq!((recovery.commits, objects(&store)), (1, expected.clone()));

    // A crash right before the file is deleted. Opening the store catches up on it.
    copy.plan(Fault::None);
    let (store, _) = open(&copy, SMALL).unwrap();
    copy.plan(Fault::None);
    store.shared().save_full_table().unwrap();
    let last_step = copy.steps();
    let (copy, store) = two_wal_files();
    copy.plan(Fault::PowerCut(last_step));
    store.shared().save_full_table().unwrap();
    for seed in 0..20 {
        let disk = copy.after_power_cut(seed);
        let (store, recovery) = open(&disk, SMALL).unwrap();
        assert_eq!((recovery.commits, objects(&store)), (1, expected.clone()));
        assert_eq!(wal_files(&disk), ["000002.wal"]);
    }
}

/// The last WAL file has no commits yet. Opening the store knows that, so there is nothing to save
/// early, and no other file is started.
#[test]
fn an_empty_wal_file_stays_the_last_one() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    store.commit(&[set("a", b"1")]).unwrap();
    store.save_early().unwrap();
    let files = wal_files(&disk);
    assert_eq!(files.len(), 2);
    let (mut store, _) = open(&disk.after_kill(), LARGE).unwrap();
    assert_eq!(store.shared().now().0.full.len(), 1);
    store.save_early().unwrap();
    assert_eq!(store.shared().now().0.full.len(), 1);
    assert_eq!(store.wal.start_file().unwrap().file_no, 3);
}

/// A cut-off commit at the end of a WAL file must not look like damage once the next
/// file exists. That can happen if memory tables are now smaller than before.
#[test]
fn a_new_wal_file_can_follow_a_cut_off_commit() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    store.commit(&[set("a", &[1; 7000])]).unwrap();
    let expected = objects(&store);
    store.commit(&[set("b", b"2")]).unwrap();
    let bytes = disk.read(FIRST_WAL);
    disk.overwrite(FIRST_WAL, &bytes[..bytes.len() - 1]);

    let (mut store, recovery) = open(&disk, SMALL).unwrap();
    assert!(recovery.ignored_bytes > 0);
    assert_eq!(objects(&store), expected);
    store.commit(&[set("c", b"3")]).unwrap();
    assert_eq!(wal_files(&disk), ["000001.wal", "000002.wal"]);
    let (again, _) = open(&disk, SMALL).unwrap();
    assert_eq!(objects(&again), objects(&store));
}

#[test]
fn unfinished_files_are_deleted() {
    let (disk, _) = two_wal_files();
    for name in ["MANIFEST.tmp", "wal/000003.wal.tmp", "pages.dat.tmp"] {
        disk.create(name).unwrap();
    }
    open(&disk, SMALL).unwrap();
    let names = disk.list("").unwrap();
    assert_eq!(names, ["MANIFEST", "STORE", "pages.dat"]);
    assert_eq!(wal_files(&disk), ["000001.wal", "000002.wal"]);
}

/// Damage to the last change of the manifest looks like a crash. The WAL files that it
/// made unnecessary are gone, so the store must notice that something is missing.
#[test]
fn a_damaged_manifest_never_hides_data() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    for number in 0..5 {
        let key = format!("key{number}");
        commit(&mut store, &[set(&key, &[number; 6000])]).unwrap();
    }
    assert_eq!(tables(&store), 3);
    let expected = objects(&store);
    let bytes = disk.read(MANIFEST);
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 1;
        disk.overwrite(MANIFEST, &bad);
        let error = open(&disk, SMALL).err().expect("something is missing");
        assert!(matches!(error, Error::Damaged { .. }), "byte {at}: {error}");
    }
    disk.overwrite(MANIFEST, &bytes);
    assert_eq!(objects(&open(&disk, SMALL).unwrap().0), expected);

    for missing in [MANIFEST, "pages.dat"] {
        let bytes = disk.read(missing);
        disk.delete(missing);
        assert!(matches!(open(&disk, SMALL), Err(Error::Damaged { .. })));
        let file = disk.create(missing).unwrap();
        file.write_all_at(&bytes, 0).unwrap();
        assert!(open(&disk, SMALL).is_ok());
    }
}

/// Damage to one block affects only the keys in it.
#[test]
fn a_damaged_block_leaves_other_keys_alone() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    for number in 0..20 {
        let key = format!("key{number}");
        commit(&mut store, &[set(&key, &[number; 2000])]).unwrap();
    }
    let expected = objects(&store);
    assert!(tables(&store) >= 5);
    // The first block after the header slot is the first one of the first table.
    let mut bytes = disk.read("pages.dat");
    bytes[16 * 4096 + 100] ^= 1;
    disk.overwrite("pages.dat", &bytes);

    let (store, _) = open(&disk, SMALL).unwrap();
    let mut file = store.shared().open_file().unwrap();
    let mut damaged = 0;
    for (key, object) in &expected {
        let found = match store.shared().get(key).unwrap() {
            Answer::Known(value) => Ok(value),
            Answer::OnDisk(search) => store.shared().search(&search, &mut file),
        };
        match found {
            Ok(found) => assert_eq!(read(found.unwrap().0, &mut file), *object),
            Err(Error::Damaged { file, position, .. }) => {
                assert_eq!((&*file, position), ("pages.dat", 16 * 4096));
                damaged += 1;
            }
            Err(error) => panic!("{error}"),
        }
    }
    assert!((1..=3).contains(&damaged), "{damaged}");
}

/// If a table cannot be saved, everything can still be read, and it can be tried again.
#[test]
fn a_table_that_cannot_be_saved_is_kept_in_memory() {
    let (mut stopped, mut tried_again) = (0, 0);
    for step in 1.. {
        let (disk, mut store) = two_wal_files();
        let expected = objects(&store);
        disk.plan(Fault::Fail(step));
        let result = store.shared().save_full_table();
        if disk.steps() < step {
            break;
        }
        assert_eq!(objects(&store), expected);
        if store.is_stopped() {
            assert!(result.is_err());
            assert!(store.shared().save_full_table().is_err());
            let refused = store.commit(&[set("d", b"4")]);
            assert!(matches!(refused, Err(Error::Unavailable)));
            stopped += 1;
        } else {
            // It can also be only the WAL file that was not deleted.
            store.shared().save_full_table().unwrap();
            assert_eq!((tables(&store), objects(&store)), (1, expected.clone()));
            store.commit(&[set("a", &[1; 3000])]).unwrap();
            tried_again += 1;
        }
        for seed in 0..10 {
            let (store, _) = open(&disk.after_power_cut(seed), SMALL).unwrap();
            assert_eq!(objects(&store), expected, "step {step}, seed {seed}");
            check_slots(&store);
        }
    }
    assert!(stopped >= 2 && tried_again >= 4, "{stopped} {tried_again}");
}

/// Replacing and deleting for a long time must not make the page file longer and longer.
#[test]
fn space_is_used_again() {
    let mut disk = FakeDisk::new(1);
    let mut random = Random(1);
    let mut total = Vec::new();
    let (mut store, _) = open(&disk, SMALL).unwrap();
    let mut expected = Objects::new();
    for round in 0..3000 {
        let group = [random_changes(&mut random)];
        commit(&mut store, &group).unwrap();
        expected = after(&expected, &group);
        merge_all(&store, false);
        if round % 1000 == 999 {
            assert_eq!(objects(&store), expected);
            total.push(store.shared().pages.sizes().0);
            // Also after opening it again.
            disk = disk.after_power_cut(round);
            store = open(&disk, SMALL).unwrap().0;
        }
    }
    assert!(total[2] <= total[0] * 5 / 4, "{total:?}");

    let mut nothing = Changes::new();
    for key in expected.keys() {
        nothing.delete(key).unwrap();
    }
    commit(&mut store, &[nothing]).unwrap();
    // This makes the memory table full, so that the deletes are saved.
    commit(&mut store, &[set("filler", &[1; 6000])]).unwrap();
    commit(&mut store, &[set("filler", b"")]).unwrap();
    store.shared().save_full_table().unwrap();
    merge_all(&store, true);
    let layers = store.shared().now().0;
    assert_eq!((layers.tables.count(), layers.full.len()), (1, 0));
    assert_eq!(objects(&store).len(), 1);
    drop(layers);
    assert_eq!(slots_in_use(&store.shared().pages), 1);
}

/// A disk with enough tables for a merge that takes several steps.
fn before_merging() -> (FakeDisk, Objects) {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, MANY_STEPS).unwrap();
    for round in 0..20 {
        let mut changes = Changes::new();
        for number in 0..4 {
            let key = format!("key{}", (number * 7 + round * 3) % 40);
            let value = vec![round; 1700];
            changes.set(&key, value).unwrap();
        }
        changes.delete(format!("key{round}")).unwrap();
        commit(&mut store, &[changes]).unwrap();
        if round < 14 {
            merge_all(&store, false);
        }
    }
    let objects = objects(&store);
    (disk, objects)
}

/// Each step of merging does as little as possible.
const MANY_STEPS: Settings = Settings {
    merging: Limits {
        new_tables: 2,
        step: 1,
        ..SMALL.merging
    },
    ..SMALL
};

/// Fails and cuts the power at every step of some merges.
#[test]
fn a_failed_merge_changes_nothing() {
    let (start, expected) = before_merging();
    let work = |disk: &FakeDisk| -> io::Result<Store> {
        let (store, _) = open(disk, MANY_STEPS).unwrap();
        disk.plan(Fault::None);
        while merge(&store, true)? {}
        Ok(store)
    };
    let disk = start.after_kill();
    let store = work(&disk).unwrap();
    assert_eq!(objects(&store), expected);
    let steps = disk.steps();
    assert!(steps > 60, "{steps}");

    let try_fault = |fault: Fault| -> [u32; 2] {
        let disk = start.after_kill();
        let (store, _) = open(&disk, MANY_STEPS).unwrap();
        disk.plan(fault);
        let error = loop {
            match merge(&store, true) {
                Ok(true) => {}
                Ok(false) => panic!("{fault:?} never happened"),
                Err(error) => break error,
            }
        };
        assert_eq!(objects(&store), expected, "{fault:?}: {error}");
        check_slots(&store);
        let mut outcomes = [0; 2];
        if store.is_stopped() {
            assert!(merge(&store, true).is_err());
            outcomes[0] = 1;
        } else if matches!(fault, Fault::Fail(_) | Fault::Forget(_)) {
            merge_all(&store, true);
            assert_eq!(objects(&store), expected);
            outcomes[1] = 1;
        }
        for seed in 0..5 {
            let (store, _) = open(&disk.after_power_cut(seed), MANY_STEPS).unwrap();
            assert_eq!(objects(&store), expected, "{fault:?}, seed {seed}");
            check_slots(&store);
            merge_all(&store, true);
            assert_eq!(objects(&store), expected, "{fault:?}, seed {seed}");
        }
        outcomes
    };
    let faults = [Fault::Fail, Fault::Forget, Fault::Broken, Fault::PowerCut];
    let outcomes = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..16)
            .map(|thread| {
                let steps = (1 + thread..=steps).step_by(16);
                let faults = steps.flat_map(|step| faults.map(|fault| fault(step)));
                scope.spawn(|| faults.map(try_fault).collect::<Vec<_>>())
            })
            .collect();
        let outcomes = threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap());
        outcomes.fold([0; 2], |a, b| [a[0] + b[0], a[1] + b[1]])
    });
    assert!(outcomes.iter().all(|&count| count > 20), "{outcomes:?}");
}

/// A read can find a large value just before a commit replaces it. Then its slots may
/// already have other data, so it has to look again.
#[test]
fn a_value_that_was_just_replaced_is_looked_up_again() {
    let disk = FakeDisk::new(1);
    let settings = Settings { cache: 0, ..SMALL };
    let (mut store, _) = open(&disk, settings).unwrap();
    let shared = Arc::clone(store.shared());
    let mut file = shared.open_file().unwrap();
    commit(&mut store, &[set("key", &[1; 50_000])]).unwrap();
    store.save_early().unwrap();
    shared.save_full_table().unwrap();
    // The table is opened again, so that its filter is not in memory yet.
    let Ok(Answer::OnDisk(search)) = shared.look(b"key", shared.view()) else {
        panic!("it is in a sorted table");
    };
    let old = shared.find(&search, &mut file).unwrap();
    assert!(shared.resolve(b"key", old.clone()).is_some());

    commit(&mut store, &[set("key", &[2; 50_000])]).unwrap();
    assert!(shared.resolve(b"key", old.clone()).is_none());
    let Some(value) = shared.search(&search, &mut file).unwrap() else {
        panic!("it has a new value");
    };
    assert_eq!(read(value.0, &mut file)[..], [2; 50_000]);
    assert_eq!(value.1, Version(CommitNo(2)));

    let mut delete = Changes::new();
    delete.delete("key").unwrap();
    commit(&mut store, &[delete]).unwrap();
    assert!(shared.resolve(b"key", old).is_none());
    let found = shared.search(&search, &mut file).unwrap();
    assert!(found.is_none());
}

/// The lists of a store can only disagree after damage. Reading has to end even then.
#[test]
fn a_large_value_that_is_not_listed_is_damage() {
    (0..3).for_each(|seed| unlisted_value_is_damage(with_cache(SMALL, seed)));
}

fn unlisted_value_is_damage(settings: Settings) {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, settings).unwrap();
    commit(&mut store, &[set("large", &[1; 50_000]), set("a", b"1")]).unwrap();
    let is_damaged = |store: &Store| {
        let mut file = store.shared().open_file().unwrap();
        let result = match store.shared().get(b"large") {
            Ok(Answer::OnDisk(search)) => store.shared().search(&search, &mut file).map(drop),
            result => result.map(drop),
        };
        matches!(result, Err(Error::Damaged { .. }))
    };
    assert!(!is_damaged(&store));
    let id = store.shared().hasher.id(b"large");
    let value = store.shared().large.write().unwrap().set(id, None);
    assert!(is_damaged(&store));
    // The same once it is in a sorted table.
    store.save_early().unwrap();
    store.shared().save_full_table().unwrap();
    assert!(is_damaged(&store));
    store.shared().large.write().unwrap().set(id, value);
    assert!(!is_damaged(&store));
}

#[test]
fn a_missing_store_file_does_not_start_over() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();

    // Without commits it is an unfinished new store. It simply starts over.
    disk.delete(STORE);
    assert!(open(&disk, LARGE).is_ok());

    let (mut again, _) = open(&disk, LARGE).unwrap();
    again.commit(&[set("a", b"1")]).unwrap();
    disk.delete(STORE);
    assert!(matches!(open(&disk, LARGE), Err(Error::Damaged { .. })));
    // The first store still holds a file that was replaced. That must not panic.
    let _ = store.commit(&[set("b", b"1")]);
}

/// Values can hold anything, even copies of the WAL itself. Cutting the WAL anywhere
/// inside them must never make them look like commits or like damage.
#[test]
fn values_are_never_taken_for_commits() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    store.commit(&[set("a", b"1")]).unwrap();
    store.commit(&[set("b", b"2")]).unwrap();

    // Another WAL with higher group numbers.
    let other = FakeDisk::new(2);
    let (mut other_store, _) = open(&other, LARGE).unwrap();
    for _ in 0..6 {
        other_store.commit(&[set("fake", b"fake")]).unwrap();
    }
    // A group from someone who has to guess the marker.
    let mut guess = Vec::new();
    write_group(&mut guess, [0xFF; 8], 99, |out| {
        write_commits(out, [(CommitNo(99), &set("x", b"x"))]);
    });

    let own = disk.read(FIRST_WAL);
    let every_byte: Vec<u8> = (0..=255).collect();
    let mut changes = Changes::new();
    for (key, value) in [
        ("own", &own),
        ("other", &other.read(FIRST_WAL)),
        ("guess", &guess),
        ("every byte", &every_byte),
        ("empty", &Vec::new()),
        ("store", &disk.read(STORE)),
    ] {
        changes.set(key, &value[..]).unwrap();
    }
    let before = objects(&store);
    store.commit(&[changes]).unwrap();
    let complete = objects(&store);
    assert_eq!(complete[&b"own"[..]][..], own);

    let bytes = disk.read(FIRST_WAL);
    for cut in own.len()..=bytes.len() {
        disk.overwrite(FIRST_WAL, &bytes[..cut]);
        let (store, _) = open(&disk, LARGE).unwrap_or_else(|error| panic!("cut {cut}: {error}"));
        let expected = if cut == bytes.len() {
            &complete
        } else {
            &before
        };
        assert_eq!(&objects(&store), expected, "cut {cut}");
    }
    // The same with a damaged start, so that every byte after it is searched.
    let mut bad = bytes;
    bad[own.len() + GROUP_HEAD - 1] ^= 1;
    disk.overwrite(FIRST_WAL, &bad);
    let (store, _) = open(&disk, LARGE).unwrap();
    assert_eq!(objects(&store), before);
}

/// The caller was told that nothing was saved. That has to stay true, even if the
/// power goes off right after.
#[test]
fn a_commit_that_was_not_saved_never_comes_back() {
    for seed in 0..500 {
        let disk = FakeDisk::new(seed);
        let (mut store, _) = open(&disk, LARGE).unwrap();
        store.commit(&[set("a", b"1")]).unwrap();
        let before = objects(&store);
        disk.plan(Fault::Fail(1));
        let error = store
            .commit(&[set("a", &vec![2; seed as usize * 3])])
            .unwrap_err();
        assert!(matches!(error, Error::NotSaved { .. }));
        let (after_cut, _) = open(&disk.after_power_cut(seed), LARGE).unwrap();
        assert_eq!(objects(&after_cut), before, "seed {seed}");

        // Trying again works without opening the store again.
        store.commit(&[set("a", b"3")]).unwrap();
        let (after_cut, _) = open(&disk.after_power_cut(seed), LARGE).unwrap();
        assert_eq!(objects(&after_cut), objects(&store), "seed {seed}");
    }
}

/// Readers never see a commit half done, also while tables are saved.
#[test]
fn readers_see_whole_commits() {
    (0..3).for_each(|seed| check_whole_commits(with_cache(SMALL, seed)));
}

fn check_whole_commits(settings: Settings) {
    let disk = FakeDisk::new(1);
    let settings = Settings {
        memory_table: 500_000,
        ..settings
    };
    let (mut store, _) = open(&disk, settings).unwrap();
    let keys: Vec<_> = (0..1000).map(|i| format!("key{i}")).collect();
    let commit_all = |store: &mut Store, number: u32| {
        let mut changes = Changes::new();
        for key in &keys {
            changes.set(key, number.to_le_bytes()).unwrap();
        }
        while store.must_wait() {
            step_aside();
        }
        store.commit(&[changes]).unwrap();
    };
    commit_all(&mut store, 0);
    let shared = Arc::clone(store.shared());
    let done = AtomicBool::new(false);
    let checked = [(); 4].map(|()| AtomicU64::new(0));
    std::thread::scope(|scope| {
        let _end = SetOnDrop(&done);
        scope.spawn(|| save_tables_until(&done, &shared));
        scope.spawn(|| merge_tables_until(&done, &shared));
        let readers: Vec<_> = checked
            .iter()
            .map(|checked| {
                let (shared, keys, done) = (&shared, &keys, &done);
                scope.spawn(move || {
                    let mut file = shared.open_file().unwrap();
                    while !done.load(Ordering::Relaxed) {
                        let view = shared.view();
                        let limit = view.limit;
                        let mut read = |key: &String| {
                            let stored = match shared.look(key.as_bytes(), view.clone()).unwrap() {
                                Answer::Known(stored) => stored,
                                Answer::OnDisk(search) => shared.find(&search, &mut file).unwrap(),
                            };
                            let (stored, version) = stored.unwrap();
                            assert_eq!(version, Version(limit));
                            u32::from_le_bytes(small(stored)[..].try_into().unwrap())
                        };
                        let first = read(&keys[0]);
                        assert_eq!(u64::from(first) + 1, limit.0);
                        assert!(keys.iter().all(|key| read(key) == first));
                        checked.fetch_add(1, Ordering::Relaxed);
                        step_aside();
                    }
                })
            })
            .collect();
        for number in 1.. {
            commit_all(&mut store, number);
            // On a busy machine, the readers can take longer. One that failed has ended.
            let mut counts = checked.iter().map(|count| count.load(Ordering::Relaxed));
            let is_enough = number >= 40 && counts.all(|count| count > 5);
            if is_enough || readers.iter().any(|reader| reader.is_finished()) {
                break;
            }
        }
    });
    check_slots(&store);
}

fn small(stored: Stored) -> Arc<[u8]> {
    match stored {
        Stored::Small(bytes) => bytes,
        Stored::Large(_) => panic!("there are no large values here"),
    }
}

/// Ends the other threads of a test, also when it fails.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Lets other threads go on. `yield_now` is not enough: on Windows Server, whoever has nothing to do can
/// still keep a processor for a fifth of a second each time.
pub fn step_aside() {
    std::thread::sleep(std::time::Duration::from_micros(50));
}

fn save_tables_until(done: &AtomicBool, shared: &Shared) {
    while !done.load(Ordering::Relaxed) {
        shared.save_full_table().unwrap();
        step_aside();
    }
}

fn merge_tables_until(done: &AtomicBool, shared: &Shared) {
    let mut files = [(); 3].map(|()| shared.open_file().unwrap());
    while !done.load(Ordering::Relaxed) {
        if shared.merge_tables(&mut files, None).unwrap() == Done::Nothing {
            step_aside();
        }
    }
}

/// Every commit starts a new memory table, so the layers change all the time. The last
/// visible commit always has to be in the layers that a read gets with it, and no newer
/// one may be in their sorted tables. Commits that are just being saved must not vanish.
#[test]
fn layers_and_commits_always_fit_together() {
    (0..3).for_each(|seed| check_layers_and_commits(with_cache(SMALL, seed)));
}

fn check_layers_and_commits(settings: Settings) {
    let disk = FakeDisk::new(1);
    let settings = Settings {
        memory_table: 1,
        ..settings
    };
    let (mut store, _) = open(&disk, settings).unwrap();
    let commit = |store: &mut Store, number: u64| {
        let mut changes = set("last", &number.to_le_bytes());
        let key = format!("commit{number}");
        changes.set(&key, []).unwrap();
        store.commit(&[changes]).unwrap();
    };
    commit(&mut store, 1);
    let shared = Arc::clone(store.shared());
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _end = SetOnDrop(&done);
        scope.spawn(|| save_tables_until(&done, &shared));
        scope.spawn(|| merge_tables_until(&done, &shared));
        // Some check only one key, so that they get more snapshots.
        for older in [0, 0, 0, 0, 3, 3] {
            let (shared, done) = (&shared, &done);
            scope.spawn(move || {
                let mut file = shared.open_file().unwrap();
                let mut turn = 0;
                while !done.load(Ordering::Relaxed) {
                    turn += 1;
                    if turn % 16 == 0 {
                        step_aside();
                    }
                    let view = shared.view();
                    let limit = view.limit;
                    let mut read = |key: &str| {
                        let found = shared.look(key.as_bytes(), view.clone());
                        let stored = match found.unwrap() {
                            Answer::Known(stored) => stored,
                            Answer::OnDisk(search) => shared.find(&search, &mut file).unwrap(),
                        };
                        small(stored.unwrap_or_else(|| panic!("{key} is missing")).0)
                    };
                    assert_eq!(read("last")[..], limit.0.to_le_bytes());
                    for number in limit.0.saturating_sub(older).max(1)..limit.0 {
                        read(&format!("commit{number}"));
                    }
                }
            });
        }
        for number in 2..=2000 {
            while store.must_wait() {
                step_aside();
            }
            commit(&mut store, number);
        }
    });
    assert_eq!(objects(&store).len(), 2001);
    check_slots(&store);
}

/// Saves everything that is in memory as sorted tables.
fn save_all(store: &mut Store) -> Result<(), Error> {
    store.save_early()?;
    while store.shared().has_full_table() {
        store.shared().save_full_table()?;
    }
    Ok(())
}

/// Keys that are not text come back from everywhere: from memory, the WAL, new and merged
/// tables, and the manifest. Some of them have large values.
#[test]
fn any_bytes_can_be_a_key() {
    for seed in 0..3 {
        any_bytes_come_back(with_cache(LARGE, seed), with_cache(SMALL, seed));
    }
}

fn any_bytes_come_back(large: Settings, small: Settings) {
    let keys = all_kinds_of_keys();
    let mut random = Random(1);
    let check = |store: &Store, expected: &Objects| {
        assert!(objects(store) == *expected);
        let missing = keys.iter().map(|key| joined(&[key, b"?"]));
        check_keys(store, keys.iter().cloned().chain(missing), expected);
        check_slots(store);
    };
    let mut expected = Objects::new();
    let mut set_all = |store: &mut Store, keys: &[Key], expected: &mut Objects| {
        let mut changes = Changes::new();
        for key in keys {
            let is_large = random.chance(10) || key.len() == MAX_KEY;
            let value = random.bytes(if is_large { 9000 } else { 200 });
            changes.set(key, value).unwrap();
        }
        *expected = after(expected, std::slice::from_ref(&changes));
        commit(store, &[changes]).unwrap();
    };

    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, large).unwrap();
    for keys in keys.chunks(50) {
        set_all(&mut store, keys, &mut expected);
    }
    assert!(tables(&store) == 0 && store.shared().large_values() > 10);
    check(&store, &expected);
    // Now all of them come from the WAL.
    let disk = disk.after_power_cut(1);
    let (mut store, recovery) = open(&disk, small).unwrap();
    assert_eq!(recovery.commits, keys.len().div_ceil(50) as u64);
    check(&store, &expected);
    save_all(&mut store).unwrap();
    check(&store, &expected);

    let mut changes = Changes::new();
    for key in keys.iter().step_by(3) {
        changes.delete(key).unwrap();
    }
    expected = after(&expected, std::slice::from_ref(&changes));
    commit(&mut store, &[changes]).unwrap();
    save_all(&mut store).unwrap();
    merge_all(&store, true);
    check(&store, &expected);
    // The group is in several tables, so the manifest has the keys that they start with.
    let tables = infos(&store);
    let starts = tables.iter().filter_map(|table| table.start.key.as_ref());
    let group = in_group(ODD_GROUP, b"");
    assert!(starts.filter(|key| key.starts_with(&group)).count() > 5);
    let disk = disk.after_power_cut(1);
    let (store, _) = open(&disk, small).unwrap();
    assert_eq!(infos(&store), tables);
    check(&store, &expected);
}

/// What the manifest should say about the tables.
fn infos(store: &Store) -> Vec<TableInfo> {
    let tables = &store.shared().now().0.tables;
    let levels = tables.levels.iter().flatten().map(|part| part.info(1));
    let new = tables.new.iter().map(|part| part.info(0));
    levels.chain(new).collect()
}
