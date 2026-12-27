//! Crash, damage and random tests. They all run on the test disk, on one thread, and
//! print a seed or step that repeats a failure exactly.

use std::collections::BTreeMap;

use super::*;
use crate::disk::fake::{FakeDisk, Fault, Random};
use crate::format::{GROUP_HEAD, HEADER, write_group};
use crate::object::DataType;

const FIRST_WAL: &str = "wal/000001.wal";
/// Small WAL files, so that tests use several.
const SMALL: u64 = 2000;
const LARGE: u64 = 1 << 30;

type Objects = BTreeMap<String, Object>;

fn open(disk: &FakeDisk, wal_file_size: u64) -> Result<(Store, Recovery), Error> {
    Store::open(Arc::new(disk.clone()), wal_file_size)
}

fn objects(store: &Store) -> Objects {
    store.view().objects()
}

fn set(key: &str, value: &[u8]) -> Changes {
    let mut changes = Changes::new();
    changes.set(key, value, DataType::Block).unwrap();
    changes
}

/// A few random changes. There are few keys, so they are often replaced and deleted.
fn random_changes(random: &mut Random) -> Changes {
    let types = ["block", "text/plain", "image/png"];
    let mut changes = Changes::new();
    for _ in 0..=random.below(3) {
        let key = format!("{{group{}}}key{}", random.below(3), random.below(4));
        if random.chance(25) {
            changes.delete(&key).unwrap();
        } else {
            let size = match random.below(4) {
                0 => 0,
                1 => random.below(20),
                2 => random.below(700),
                _ => random.below(3000),
            };
            let data_type = DataType::label(types[random.below(3)]).unwrap();
            changes.set(&key, random.bytes(size), data_type).unwrap();
        }
    }
    changes
}

/// The simple model that the store has to agree with.
fn after(objects: &Objects, group: &[Changes]) -> Objects {
    let mut objects = objects.clone();
    for (key, object) in group.iter().flat_map(Changes::iter) {
        match object {
            Some(object) => objects.insert(key.to_owned(), object.clone()),
            None => objects.remove(key),
        };
    }
    objects
}

/// Reads the way a program does, and compares every key that ever existed.
fn check_reads(store: &Store, expected: &Objects) {
    let view = store.view();
    for group in 0..3 {
        for key in 0..4 {
            let key = format!("{{group{group}}}key{key}");
            assert_eq!(view.get(&key).as_ref(), expected.get(&key));
        }
    }
}

/// One store that lives through many faults, crashes and restarts.
///
/// `possible` holds every state that the store may be in. It has more than one only
/// while the result of a commit is unknown.
fn live(seed: u64) -> [u64; 4] {
    let mut random = Random(seed);
    let mut disk = FakeDisk::new(seed);
    let mut possible = vec![Objects::new()];
    let [mut saved, mut not_saved, mut unknown, mut failed_opens] = [0; 4];
    for _ in 0..12 {
        let step = 1 + random.below(40) as u64;
        disk.plan(match random.below(8) {
            0 | 1 => Fault::None,
            2..=4 => Fault::PowerCut(step),
            5 => Fault::Fail(step),
            6 => Fault::Forget(step),
            _ => Fault::Broken(step),
        });
        match open(&disk, SMALL) {
            Ok((mut store, _)) => {
                let mut now = objects(&store);
                assert!(possible.contains(&now), "a commit was lost or invented");
                possible = vec![now.clone()];
                for _ in 0..random.below(20) {
                    let group: Vec<_> = (0..=random.below(3))
                        .map(|_| random_changes(&mut random))
                        .collect();
                    let next = after(&now, &group);
                    match store.commit(&group) {
                        Ok(_) => {
                            now = next;
                            possible = vec![now.clone()];
                            saved += 1;
                        }
                        Err(Error::NotSaved(_)) => not_saved += 1,
                        Err(Error::ResultUnknown(_)) => {
                            possible.push(next);
                            unknown += 1;
                        }
                        Err(Error::Unavailable) => assert!(store.is_stopped()),
                        Err(error) => panic!("{error}"),
                    }
                    assert_eq!(objects(&store), now);
                    check_reads(&store, &now);
                }
            }
            Err(Error::Io(_)) => failed_opens += 1,
            Err(error) => panic!("{error}"),
        }
        disk = if disk.power_is_off() || random.chance(50) {
            disk.after_power_cut(random.next())
        } else {
            disk.after_kill()
        };
    }
    [saved, not_saved, unknown, failed_opens]
}

#[test]
fn random_lives() {
    const THREADS: u64 = 8;
    let totals = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|thread| scope.spawn(move || live_all((thread..3000).step_by(THREADS as usize))))
            .collect();
        let counts = threads.into_iter().map(|thread| thread.join().unwrap());
        counts.fold([0; 4], add)
    });
    println!("saved, not saved, unknown, failed opens: {totals:?}");
    assert!(totals.iter().all(|&total| total > 500), "{totals:?}");
}

fn live_all(seeds: impl Iterator<Item = u64>) -> [u64; 4] {
    seeds
        .map(|seed| {
            let result = std::panic::catch_unwind(|| live(seed));
            result.unwrap_or_else(|_| panic!("seed {seed} failed, see above"))
        })
        .fold([0; 4], add)
}

fn add(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    std::array::from_fn(|i| a[i] + b[i])
}

/// Cuts the power at every single step of making a store and committing to it.
#[test]
fn power_cut_at_every_step() {
    let work = |disk: &FakeDisk| -> (Objects, Objects) {
        let mut random = Random(7);
        let mut sure = Objects::new();
        let Ok((mut store, _)) = open(disk, SMALL) else {
            return (sure.clone(), sure);
        };
        for _ in 0..25 {
            let group = [random_changes(&mut random), random_changes(&mut random)];
            let next = after(&sure, &group);
            if store.commit(&group).is_err() {
                return (sure, next);
            }
            sure = next;
        }
        (sure.clone(), sure)
    };
    let disk = FakeDisk::new(1);
    let (complete, _) = work(&disk);
    let steps = disk.steps();
    assert!(steps > 80 && !complete.is_empty());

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
            store.commit(&[set("later", b"1")]).unwrap();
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
        store.commit(&[random_changes(&mut random)]).unwrap();
    }
    let before = objects(&store);
    let start = disk.read(FIRST_WAL).len();
    let mut last = random_changes(&mut random);
    last.set("empty", *b"", DataType::Block).unwrap();
    last.set("photo", *b"\x89PNG", DataType::label("image/png").unwrap())
        .unwrap();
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
        store.commit(&[set(&format!("key{i}"), b"1")]).unwrap();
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
            (start as u64, "commits are missing or repeated")
        );
    }
}

#[test]
fn damage_in_an_older_file_is_noticed() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, 100).unwrap();
    for i in 0..3 {
        store.commit(&[set(&format!("key{i}"), &[1; 100])]).unwrap();
    }
    let name = |number| format!("wal/{number:06}.wal");
    let bytes = disk.read(&name(2));

    // Even a file that was only cut off, because the next one exists.
    for cut in 0..bytes.len() {
        disk.overwrite(&name(2), &bytes[..cut]);
        let error = open(&disk, 100).err().expect("the file is not complete");
        // A cut between groups leaves a good file, but the next group is missing.
        let expected = if cut == HEADER { name(3) } else { name(2) };
        assert!(matches!(error, Error::Damaged { file, .. } if file == expected));
    }
    disk.overwrite(&name(2), &bytes);
    assert!(open(&disk, 100).is_ok());

    for missing in 1..=2 {
        let disk = disk.after_kill();
        disk.delete(&name(missing));
        let error = open(&disk, 100).err().expect("a file is missing");
        assert!(matches!(error, Error::Damaged { file, .. } if file == name(missing)));
    }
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

#[test]
fn a_damaged_store_file_is_noticed() {
    let disk = FakeDisk::new(1);
    open(&disk, LARGE).unwrap();
    let bytes = disk.read(STORE);
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 1;
        disk.overwrite(STORE, &bad);
        assert!(matches!(open(&disk, LARGE), Err(Error::Damaged { .. })));
    }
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
    write_group(
        &mut guess,
        [0xFF; 8],
        99,
        [(ONLY_SHARD, CommitNo(99), &set("x", b"x"))],
    );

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
        changes.set(key, &value[..], DataType::Block).unwrap();
    }
    let before = objects(&store);
    store.commit(&[changes]).unwrap();
    let complete = objects(&store);
    assert_eq!(complete["own"].bytes[..], own);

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
        assert!(matches!(error, Error::NotSaved(_)));
        let (after_cut, _) = open(&disk.after_power_cut(seed), LARGE).unwrap();
        assert_eq!(objects(&after_cut), before, "seed {seed}");

        // Trying again works without opening the store again.
        store.commit(&[set("a", b"3")]).unwrap();
        let (after_cut, _) = open(&disk.after_power_cut(seed), LARGE).unwrap();
        assert_eq!(objects(&after_cut), objects(&store), "seed {seed}");
    }
}

/// Readers never see a commit half done.
#[test]
fn readers_see_whole_commits() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    let keys: Vec<_> = (0..2000).map(|i| format!("key{i}")).collect();
    let commit = |store: &mut Store, number: u32| {
        let mut changes = Changes::new();
        for key in &keys {
            changes
                .set(key, number.to_le_bytes(), DataType::Block)
                .unwrap();
        }
        store.commit(&[changes]).unwrap();
    };
    commit(&mut store, 0);
    let view = store.view();
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut checked = 0;
                    loop {
                        let limit = view.last_commit();
                        let read = |key: &String| {
                            let hash = view.hasher.hash(key);
                            let object = view.memory.get(hash, key, limit).unwrap().unwrap();
                            u32::from_le_bytes(object.bytes[..].try_into().unwrap())
                        };
                        let first = read(&keys[0]);
                        assert_eq!(u64::from(first) + 1, limit.0);
                        assert!(keys.iter().all(|key| read(key) == first));
                        checked += 1;
                        if first == 30 {
                            return checked;
                        }
                    }
                })
            })
            .collect();
        for number in 1..=30 {
            commit(&mut store, number);
        }
        for reader in readers {
            assert!(reader.join().unwrap() > 0);
        }
    });
}
