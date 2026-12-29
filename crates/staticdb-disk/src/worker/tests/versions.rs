//! Reading objects together with their versions, and saves that are based on them.

use std::collections::BTreeSet;

use tokio::time::timeout;

use super::streams::{PART, put, read_all, uploaded};
use super::*;
use staticdb_files::fake::Work;
use staticdb_types::Version;

/// The object of this key and its version. A stream has to say the same.
async fn read(store: &Store, key: &str) -> Option<(Vec<u8>, Version)> {
    let found = store.store.get_with_version(key.as_bytes()).await;
    let found = found
        .unwrap()
        .map(|(object, version)| (object.bytes.to_vec(), version));
    let stream = store
        .store
        .get_stream_with_version(key.as_bytes(), &store.buffers);
    let stream = match stream.await.unwrap() {
        Some((stream, version)) => Some((read_all(stream).await.unwrap(), version)),
        None => None,
    };
    assert!(found == stream);
    found
}

/// Small and large values, deleted ones, and those that never were there, from memory, from the
/// disk and after a restart.
#[tokio::test]
async fn every_read_can_give_the_version() {
    for seed in 0..3 {
        let settings = with_cache(SMALL, seed);
        let mut disk = FakeDisk::new(seed);
        let mut store = start(&disk, settings).await.unwrap();
        let (small, large) = (vec![1; 100], vec![2; 3 * PART]);
        store.commit(set("small", small.clone())).await.unwrap();
        put(&store, "large", &large).await;
        store.commit(set("gone", small.clone())).await.unwrap();
        let mut delete = Changes::new();
        delete.delete("gone").unwrap();
        store.commit(delete).await.unwrap();
        store.commit(set("both", small.clone())).await.unwrap();
        store.commit(set("both", large.clone())).await.unwrap();
        for step in 0..3 {
            for _ in 0..2 {
                let found =
                    |bytes: &[u8], commit| Some((bytes.to_vec(), Version(CommitNo(commit))));
                assert_eq!(read(&store, "small").await, found(&small, 1));
                assert!(read(&store, "large").await == found(&large, 2));
                assert_eq!(read(&store, "gone").await, None);
                assert_eq!(read(&store, "never").await, None);
                assert!(read(&store, "both").await == found(&large, 6));
            }
            if step == 0 {
                store.compact().await.unwrap();
            } else {
                store.close().await;
                disk = disk.after_power_cut(seed);
                store = start(&disk, settings).await.unwrap();
            }
        }
        store.close().await;
    }
}

/// A stream may have to wait for buffers. If its value is replaced meanwhile, it gives the new one,
/// with the version of that one.
#[tokio::test]
async fn a_stream_that_waited_gives_the_new_version() {
    let disk = FakeDisk::new(1);
    let options = Options {
        stream_memory: 2 * PART,
        ..Options::default()
    };
    let store = Store::start(move || Ok(disk), SMALL, options)
        .await
        .unwrap();
    let (old, new) = (vec![1; 2 * PART], vec![2; 2 * PART]);
    store.commit(set("key", old)).await.unwrap();
    let taken = store.buffers.take_pair().await;
    let mut stream = Box::pin(store.store.get_stream_with_version(b"key", &store.buffers));
    let waits = timeout(Duration::from_millis(50), &mut stream).await;
    assert!(waits.is_err(), "it has no buffers");
    store.commit(set("key", new.clone())).await.unwrap();
    drop(taken);
    let (stream, version) = stream.await.unwrap().unwrap();
    assert!(read_all(stream).await.unwrap() == new);
    assert_eq!(version, Version(CommitNo(2)));
    store.close().await;
}

pub(super) fn number_in(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

/// What a program does to raise a number: it reads both keys, checks both, and tries again if one of
/// them has changed since. They always have the same number. Gives the new number, and why the save
/// failed if it did.
async fn raise(store: &Store, pair: usize, random: &mut Random) -> (u64, Result<Version, Error>) {
    let keys = ["a", "b"].map(|half| format!("{half}{pair}"));
    let mut failed = None;
    loop {
        let mut checks = Checks::new();
        let mut numbers = [0; 2];
        let mut versions = [None; 2];
        for ((key, number), version) in keys.iter().zip(&mut numbers).zip(&mut versions) {
            let found = match store.store.get_with_version(key.as_bytes()).await {
                Ok(found) => found,
                Err(error) => return (0, Err(error)),
            };
            if let Some((object, found)) = found {
                (*number, *version) = (number_in(&object.bytes), Some(found));
            }
            checks.add(key, *version).unwrap();
        }
        // Whoever was told that something has changed can see it.
        assert_ne!(failed, Some(versions), "nothing has changed");
        if random.chance(20) {
            tokio::task::yield_now().await;
        }
        let new = numbers[0] + 1;
        let mut changes = Changes::new();
        for (key, half) in keys.iter().zip(0..) {
            // Some have a place of their own, so their slots are used again and again.
            let size = if half == 1 && random.chance(5) {
                2 * PART
            } else {
                8 + random.below(300)
            };
            let mut bytes = vec![7; size];
            bytes[..8].copy_from_slice(&new.to_le_bytes());
            changes.set(key, bytes, DataType::Block).unwrap();
        }
        match store.save_if(changes, checks).await {
            Err(Error::Changed) => failed = Some(versions),
            result => {
                // They can only differ if they were read before and after somebody else's save.
                assert!(numbers[0] == numbers[1] || result.is_err());
                return (new, result);
            }
        }
    }
}

const PAIRS: usize = 3;

/// The numbers of all pairs.
async fn numbers(store: &Store) -> [u64; PAIRS] {
    let mut numbers = [0; PAIRS];
    for (pair, number) in numbers.iter_mut().enumerate() {
        let halves = [format!("a{pair}"), format!("b{pair}")];
        let [a, b] = [store.get(&halves[0]).await, store.get(&halves[1]).await];
        let [a, b] = [a, b].map(|half| half.unwrap().map(|object| number_in(&object.bytes)));
        assert_eq!(a, b);
        *number = a.unwrap_or(0);
    }
    numbers
}

/// Memory tables are saved and merged all the time.
fn busy(cache: usize) -> Settings {
    Settings {
        memory_table: 5000,
        cache,
        ..crate::store::testing::SMALL
    }
}

/// Many tasks raise the same few numbers. No change is ever lost, so at the end, the numbers are
/// exactly right.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn no_change_is_lost() {
    const TASKS: u64 = 40;
    const ROUNDS: u64 = 40;
    for cache in [0, 1500, 1 << 20] {
        let disk = FakeDisk::new(1);
        let store = Arc::new(start(&disk, busy(cache)).await.unwrap());
        let tasks = (0..TASKS).map(|task| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let mut random = Random(task);
                let mut raised = Vec::new();
                for round in 0..ROUNDS {
                    let pair = random.below(PAIRS);
                    let (number, result) = raise(&store, pair, &mut random).await;
                    raised.push((pair, number, result.unwrap()));
                    if round % 8 == 0 {
                        let filler = set(&format!("filler{task}"), vec![1; 1000]);
                        store.commit(filler).await.unwrap();
                    }
                }
                raised
            })
        });
        let mut raised = Vec::new();
        for task in tasks.collect::<Vec<_>>() {
            raised.extend(task.await.unwrap());
        }
        let now = numbers(&store).await;
        assert_eq!(now.iter().sum::<u64>(), TASKS * ROUNDS);
        // Each number was given to one task only, and so was each version.
        let saves: BTreeSet<_> = raised
            .iter()
            .map(|(pair, number, _)| (pair, number))
            .collect();
        let versions: BTreeSet<_> = raised.iter().map(|(.., version)| version.0).collect();
        assert_eq!((saves.len(), versions.len()), (raised.len(), raised.len()));
        assert!(store.status().saves > 100 && store.shared.last_commit().0 > 1000);
        store.compact().await.unwrap();
        assert_eq!(numbers(&store).await, now);
        Arc::into_inner(store).unwrap().close().await;
        let store = start(&disk.after_power_cut(1), busy(cache)).await.unwrap();
        assert_eq!(numbers(&store).await, now);
        store.close().await;
    }
}

/// The same while the disk fails and the power goes off. A save whose result is unknown may be
/// there or not, but all the others have to be right.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn no_change_is_lost_when_the_disk_fails() {
    let [mut confirmed, mut unknown, mut kept, mut refused] = [0; 4];
    for seed in 0..60 {
        let mut random = Random(seed);
        let settings = busy([0, 1500, 1 << 20][random.below(3)]);
        let mut disk = FakeDisk::new(seed);
        let mut before = [0; PAIRS];
        for _ in 0..4 {
            disk.plan(Fault::None);
            let store = Arc::new(start(&disk, settings).await.unwrap());
            assert_eq!(numbers(&store).await, before);
            let step = disk.steps() + 1 + random.below(150) as u64;
            disk.plan(match random.below(4) {
                0 => Fault::Fail(step),
                1 => Fault::Forget(step),
                2 => Fault::Broken(step),
                _ => Fault::PowerCut(step),
            });
            let tasks = (0..12).map(|task| {
                let store = Arc::clone(&store);
                let mut random = Random(random.next() ^ task);
                tokio::spawn(async move {
                    let mut saves = Vec::new();
                    for _ in 0..20 {
                        let pair = random.below(PAIRS);
                        let (number, result) = raise(&store, pair, &mut random).await;
                        match result {
                            Ok(_) => saves.push((pair, number, true)),
                            Err(Error::ResultUnknown(_)) => {
                                saves.push((pair, number, false));
                                break;
                            }
                            Err(Error::NotSaved(_)) => {}
                            Err(Error::Unavailable | Error::Io(_)) => break,
                            Err(error) => panic!("{error}"),
                        }
                    }
                    saves
                })
            });
            let mut saves = Vec::new();
            for task in tasks.collect::<Vec<_>>() {
                saves.extend(task.await.unwrap());
            }
            refused += u64::from(store.store.is_stopped());
            Arc::into_inner(store).unwrap().close().await;
            disk = match disk.power_is_off() || random.chance(50) {
                true => disk.after_power_cut(random.next()),
                false => disk.after_kill(),
            };

            let store = start(&disk, settings).await.unwrap();
            let now = numbers(&store).await;
            store.close().await;
            for pair in 0..PAIRS {
                let all = saves.iter().filter(|save| save.0 == pair);
                let mut all: Vec<_> = all
                    .map(|(_, number, is_sure)| (*number, *is_sure))
                    .collect();
                all.sort_unstable();
                // Nobody else ever has the same number, not even if one of them is unknown.
                let expected = before[pair] + 1..;
                let is_right = all
                    .iter()
                    .map(|(number, _)| *number)
                    .eq(expected.take(all.len()));
                assert!(is_right, "seed {seed}: {all:?} after {}", before[pair]);
                let sure = all
                    .iter()
                    .filter(|(_, is_sure)| *is_sure)
                    .map(|(number, _)| *number);
                let least = sure.max().unwrap_or(before[pair]);
                let most = all.last().map_or(before[pair], |(number, _)| *number);
                assert!((least..=most).contains(&now[pair]), "seed {seed}");
                confirmed += least - before[pair];
                unknown += most - least;
                kept += now[pair] - least;
            }
            before = now;
        }
    }
    println!("confirmed, unknown, of these kept, stopped: {confirmed} {unknown} {kept} {refused}");
    assert!(confirmed > 2000 && unknown > 20 && kept > 5 && refused > 50);
}

/// The disk is slow while a save looks up its object. Meanwhile, a whole memory table is saved, so
/// the writer cannot tell whether the lookup is still right. The save finds out by itself.
#[tokio::test]
async fn a_slow_lookup_is_done_again() {
    for is_changed in [false, true] {
        let disk = FakeDisk::new(1);
        let settings = Settings { cache: 0, ..SMALL };
        let store = Arc::new(start(&disk, settings).await.unwrap());
        store.commit(set("key", vec![1])).await.unwrap();
        store.compact().await.unwrap();
        // The commit after this one starts a new table.
        let held = disk.hold_only(&[Work::Read]);
        let checks = check("key", Some(Version(CommitNo(1))));
        let changes = set("target", vec![1; 2 * PART]);
        let save = tokio::spawn({
            let store = Arc::clone(&store);
            async move { store.save_if(changes, checks).await }
        });
        wait_for("the lookup", || disk.waiting() == 1).await;
        let key = if is_changed { "key" } else { "other" };
        store.commit(set(key, vec![2])).await.unwrap();
        // This saves what is in memory. Nobody waits until it is merged.
        drop(store.store.compact());
        wait_for("a second table", || store.shared.new_tables() == 1).await;
        drop(held);
        let result = save.await.unwrap();
        let target = store.get("target").await.unwrap();
        if is_changed {
            assert!(matches!(result, Err(Error::Changed)), "{result:?}");
            assert_eq!(target, None);
        } else {
            assert_eq!(result.unwrap(), Version(CommitNo(3)));
            assert_eq!(target.unwrap().bytes[..], [1; 2 * PART]);
        }
        wait_for("free slots", || store.shared.unknown_slots() == 0).await;
        Arc::into_inner(store).unwrap().close().await;
    }
}

/// Commits with checks wait together with the others, and one flush is enough for all.
#[test]
fn saves_with_checks_share_one_flush() {
    let disk = FakeDisk::new(1);
    let (store, _) = open(&disk, Settings::NORMAL);
    let look_up = |key: &str| {
        let looked = store.shared().look_up(&Arc::new(check(key, None)));
        let Ok(LookUp::Known(looked)) = looked else {
            panic!("there is nothing yet");
        };
        looked
    };
    let (mut jobs, mut results) = (Vec::new(), Vec::new());
    for number in 0..300 {
        // Three of them want to be the first one for each key.
        let key = format!("key{}", number / 3);
        let (reply, result) = oneshot::channel();
        let attempt = Attempt {
            looked: look_up(&key),
            reply,
        };
        let ticket = Ticket::Checked(Box::new(attempt));
        let waiting = Waiting::new(set(&key, vec![1; 100]), ticket);
        jobs.push(Job::Commit(waiting, a_place()));
        results.push(result);
    }
    drop(store);
    assert_eq!(save(&disk, jobs), 1);
    for (number, mut result) in results.into_iter().enumerate() {
        let result = result.try_recv().unwrap();
        if number % 3 == 0 {
            let expected = Version(CommitNo(number as u64 / 3 + 1));
            assert!(matches!(result, Ok(Tried::Saved(version)) if version == expected));
        } else {
            assert!(matches!(result, Err(Error::Changed)));
        }
    }
}

/// A large value that was written for nothing takes no room, whether it was uploaded or not. The
/// one from before stays.
#[tokio::test]
async fn a_failed_save_leaves_nothing_behind() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let (old, new) = (vec![1; 3 * PART], vec![2; 5 * PART]);
    let first = store
        .save_if(set("key", old), check("key", None))
        .await
        .unwrap();
    let size = store.status().used;
    for _ in 0..3 {
        let failed = store
            .save_if(set("key", new.clone()), check("key", None))
            .await;
        assert!(matches!(failed, Err(Error::Changed)));
        let value = store.upload(&new[..], None).await.unwrap();
        let failed = store
            .save_if(uploaded("key", value), check("key", None))
            .await;
        assert!(matches!(failed, Err(Error::Changed)));
    }
    assert_eq!(
        (store.shared.unknown_slots(), store.status().used),
        (0, size)
    );
    assert_eq!(read(&store, "key").await.unwrap().1, first);
    let value = store.upload(&new[..], None).await.unwrap();
    let second = store
        .save_if(uploaded("key", value), check("key", Some(first)))
        .await;
    assert!(read(&store, "key").await == Some((new, second.unwrap())));
    store.close().await;
}

/// It fails like any other commit if the store is full, has stopped or is closed.
#[tokio::test]
async fn a_save_with_checks_fails_like_any_other() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let first = store
        .save_if(set("key", vec![1]), check("key", None))
        .await
        .unwrap();
    let limit = store.status().limit;
    store.set_limit(1).unwrap();
    let full = store
        .save_if(set("key", vec![2]), check("key", Some(first)))
        .await;
    assert!(matches!(full, Err(Error::StoreFull(1))), "{full:?}");
    // Deleting still works.
    let mut delete = Changes::new();
    delete.delete("key").unwrap();
    store
        .save_if(delete, check("key", Some(first)))
        .await
        .unwrap();
    store.set_limit(limit).unwrap();
    let save = || store.save_if(set("key", vec![3]), check("key", None));

    // Nothing else may use the disk now.
    wait_for("nothing left to do", || store.shared.is_idle()).await;
    disk.plan(Fault::Fail(2));
    let unknown = save().await;
    assert!(
        matches!(unknown, Err(Error::ResultUnknown(_))),
        "{unknown:?}"
    );
    assert!(matches!(save().await, Err(Error::Unavailable)));
    let changed = store.save_if(set("key", vec![4]), check("key", Some(first)));
    assert!(matches!(changed.await, Err(Error::Changed)));
    store.close().await;

    let store = start(&FakeDisk::new(2), SMALL).await.unwrap();
    let _closed = store.store.close();
    // The writer takes a moment to end.
    while store.store.place().await.is_ok() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let closed = store.save_if(set("key", vec![1]), check("key", None)).await;
    assert!(matches!(closed, Err(Error::Unavailable)), "{closed:?}");
}
