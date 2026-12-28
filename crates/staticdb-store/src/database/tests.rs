//! Tests with several stores. Those in `crashes` run on one thread and repeat exactly.

mod collections;
mod crashes;
mod folders;
mod streams;

use std::pin::pin;
use std::time::Duration;

use super::*;
use crate::opening::OpenDisk;
use crate::options::Pace;
use crate::placement::ByRoom;
use staticdb_disk::testing::{NO_LIMIT, SMALL, with_cache};
use staticdb_files::Disk;
use staticdb_files::fake::{FakeDisk, Fault};
use staticdb_types::DataType;

/// Everything small, so that much happens with little data.
pub(crate) const SMALL_STEPS: Settings = Settings {
    disk: SMALL,
    moving: Pace {
        step: 5000,
        large_step: 30_000,
        check: Duration::from_millis(5),
    },
    placement: &ByRoom,
};

/// Options for a cache that keeps nothing, hardly anything or everything.
pub(crate) fn some_cache(seed: u64) -> Options {
    Options {
        cache_memory: with_cache(SMALL, seed).cache,
        ..Options::default()
    }
}

/// Opens a database on these disks, with small tables.
pub(crate) async fn open(disks: &[FakeDisk], options: Options) -> Result<Database, Error> {
    open_with(disks, SMALL_STEPS, options).await
}

pub(crate) async fn open_with(
    disks: &[FakeDisk],
    settings: Settings,
    options: Options,
) -> Result<Database, Error> {
    let disks = disks.iter().map(|disk| {
        let disk = disk.clone();
        let open: OpenDisk = Box::new(move || Ok(Arc::new(disk) as Arc<dyn Disk>));
        (open, NO_LIMIT)
    });
    Database::open_disks(disks.collect(), settings, options).await
}

pub(crate) fn new_disks(count: u64) -> Vec<FakeDisk> {
    (1..=count).map(FakeDisk::new).collect()
}

pub(crate) fn set(key: impl AsRef<[u8]>, value: impl Into<Arc<[u8]>>) -> Changes {
    let mut changes = Changes::new();
    changes.set(key, value, DataType::Block).unwrap();
    changes
}

/// A key that belongs to this store. Another number gives another key.
pub(crate) fn key_in(database: &Database, store_no: u32, number: u32) -> String {
    let is_there = |key: &String| {
        let store = database.router.store_of(key.as_bytes());
        store.is_ok_and(|store| store.number() == store_no)
    };
    let mut keys = (0..).map(|try_no: u32| format!("key{number}-{try_no}"));
    keys.find(is_there).unwrap()
}

pub(crate) async fn value(database: &Database, key: impl AsRef<[u8]>) -> Option<Vec<u8>> {
    let object = database.get(key).await.unwrap();
    object.map(|object| object.bytes.to_vec())
}

/// Every commit sets one key in each store to its own number. A reader that has seen a number
/// in one store must find at least the same one in all others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_joint_commit_is_visible_everywhere_at_once() {
    let disks = new_disks(3);
    let database = Arc::new(open(&disks, Options::default()).await.unwrap());
    let keys: Vec<_> = (1..=3)
        .map(|store_no| key_in(&database, store_no, 0))
        .collect();
    let commit = |number: u32| {
        let mut changes = Changes::new();
        for key in &keys {
            changes
                .set(key, number.to_le_bytes(), DataType::Block)
                .unwrap();
        }
        changes
    };
    database.commit(commit(0)).await.unwrap();

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for start in 0..3 {
        let (database, keys, done) = (Arc::clone(&database), keys.clone(), Arc::clone(&done));
        readers.push(tokio::spawn(async move {
            let (mut last, mut count) = (0, 0);
            for at in (0..3).cycle().skip(start) {
                let bytes = value(&database, &keys[at]).await.unwrap();
                let now = u32::from_le_bytes(bytes.try_into().unwrap());
                assert!(
                    now >= last,
                    "store {} is behind: {now} after {last}",
                    at + 1
                );
                (last, count) = (now, count + 1);
                if done.load(std::sync::atomic::Ordering::Relaxed) {
                    return count;
                }
            }
            unreachable!("it goes round and round");
        }));
    }
    for number in 1..=1500 {
        // Some others come in between.
        let other = key_in(&database, number % 3 + 1, 1);
        let other = database.commit(set(&other, *b"other"));
        let (joint, other) = tokio::join!(database.commit(commit(number)), other);
        joint.and(other).unwrap();
        // It is visible as soon as it is confirmed.
        let bytes = value(&database, &keys[number as usize % 3]).await.unwrap();
        assert_eq!(bytes, number.to_le_bytes());
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    for reader in readers {
        assert!(reader.await.unwrap() > 100);
    }
    Arc::into_inner(database).unwrap().close().await;
}

/// Many tasks commit to random stores at the same time. Everything that was confirmed is there
/// after a power cut.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tasks_share_several_stores() {
    let disks = new_disks(4);
    let database = Arc::new(open(&disks, Options::default()).await.unwrap());
    let mut tasks = Vec::new();
    for task in 0..100_u32 {
        let database = Arc::clone(&database);
        tasks.push(tokio::spawn(async move {
            let mut all = Vec::new();
            for round in 0..20_u32 {
                let mut changes = Changes::new();
                for number in 0..=(task + round) % 5 {
                    let key = format!("key{task}-{round}-{number}");
                    // Some have slots of their own.
                    let size = if (task + round + number) % 40 == 0 {
                        20_000
                    } else {
                        100
                    };
                    let value = vec![(task + round) as u8; size];
                    changes.set(&key, value.clone(), DataType::Block).unwrap();
                    all.push((key, value));
                }
                database.commit(changes).await.unwrap();
            }
            all
        }));
    }
    let mut all = Vec::new();
    for task in tasks {
        all.extend(task.await.unwrap());
    }
    let disks: Vec<_> = disks.iter().map(|disk| disk.after_power_cut(7)).collect();
    drop(database);
    let database = open(&disks, Options::default()).await.unwrap();
    for (key, expected) in &all {
        assert_eq!(
            value(&database, key).await.as_ref(),
            Some(expected),
            "{key}"
        );
    }
    assert!(database.stores().iter().all(|store| store.share == 0.25));
    database.close().await;
}

/// One disk breaks. Whatever needs it is refused, and everything else goes on.
#[tokio::test]
async fn a_broken_store_does_not_stop_the_others() {
    let disks = new_disks(3);
    let database = open(&disks, Options::default()).await.unwrap();
    let keys: Vec<_> = (1..=3)
        .map(|store_no| key_in(&database, store_no, 0))
        .collect();
    let both = |other: usize| {
        let mut changes = set(&keys[1], *b"new");
        changes.set(&keys[other], *b"new", DataType::Block).unwrap();
        changes
    };
    for key in &keys {
        database.commit(set(key, *b"old")).await.unwrap();
    }

    // The flush of its part fails, so nobody knows whether that is on the disk. The other
    // store gives the commit up, so the answer is certain.
    disks[1].plan(Fault::Fail(2));
    let error = database.commit(both(0)).await.unwrap_err();
    assert!(matches!(error, Error::NotSaved(_)), "{error}");
    for key in &keys {
        assert_eq!(value(&database, key).await.unwrap(), b"old");
    }
    // Now this store has stopped.
    for changes in [both(2), set(&keys[1], *b"new")] {
        let error = database.commit(changes).await.unwrap_err();
        assert!(matches!(error, Error::Unavailable), "{error}");
    }
    let mut changes = set(&keys[0], *b"newer");
    changes.set(&keys[2], *b"newer", DataType::Block).unwrap();
    database.commit(changes).await.unwrap();
    let is_stopped: Vec<_> = database
        .stores()
        .iter()
        .map(|store| store.is_stopped)
        .collect();
    assert_eq!(is_stopped, [false, true, false]);
    database.close().await;

    // The part did reach this disk, but it still does not count.
    let disks: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
    let database = open(&disks, Options::default()).await.unwrap();
    for (key, expected) in keys.iter().zip([&b"newer"[..], b"old", b"newer"]) {
        assert_eq!(value(&database, key).await.unwrap(), expected);
    }
    database.commit(both(0)).await.unwrap();
    database.close().await;
}

/// If neither store can write any more, nobody knows the result. Opening again settles it.
#[tokio::test]
async fn an_unknown_result_is_settled_later() {
    let mut seen = [0; 2];
    for seed in 0..20 {
        let disks: Vec<_> = (0..2).map(|at| FakeDisk::new(seed * 2 + at)).collect();
        let database = open(&disks, Options::default()).await.unwrap();
        let keys = [1, 2].map(|store_no| key_in(&database, store_no, 0));
        let mut changes = set(&keys[0], *b"new");
        changes.set(&keys[1], *b"new", DataType::Block).unwrap();
        disks[0].plan(Fault::Broken(2));
        disks[1].plan(Fault::Broken(2));
        let error = database.commit(changes).await.unwrap_err();
        assert!(matches!(error, Error::ResultUnknown(_)), "{error}");
        for key in &keys {
            // These cannot be written any more either.
            let error = database.commit(set(key, *b"other")).await.unwrap_err();
            assert!(matches!(error, Error::Unavailable), "{error}");
        }
        database.close().await;
        let disks: Vec<_> = disks
            .iter()
            .map(|disk| disk.after_power_cut(seed))
            .collect();
        let database = open(&disks, Options::default()).await.unwrap();
        let found = [
            value(&database, &keys[0]).await,
            value(&database, &keys[1]).await,
        ];
        assert_eq!(found[0], found[1]);
        seen[usize::from(found[0].is_some())] += 1;
        database.close().await;
    }
    assert!(seen.iter().all(|&count| count > 1), "{seen:?}");
}

/// A value is written to the disk before its commit. If the key is on another one, it has to
/// be copied.
#[tokio::test]
async fn an_upload_can_be_used_for_any_key() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let bytes: Vec<u8> = (0..200_000_u32).map(|at| (at % 251) as u8).collect();
    let mut changes = Changes::new();
    let mut keys = Vec::new();
    for (from, to) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
        let first_key = key_in(&database, from, 9);
        let upload = database.upload(&first_key, &bytes[..], None).await.unwrap();
        let key = key_in(&database, to, from);
        changes.set_uploaded(&key, upload, DataType::Block).unwrap();
        keys.push(key);
    }
    database.commit(changes).await.unwrap();
    for key in &keys {
        assert_eq!(value(&database, key).await.unwrap(), bytes);
    }
    let count = |store: &Status| store.large_values;
    assert_eq!(
        database.stores().iter().map(count).collect::<Vec<_>>(),
        [2, 2]
    );
    // The copies that were left behind take no space.
    for store_no in [1, 2] {
        let start = std::time::Instant::now();
        while database.shared(store_no).unknown_slots() > 0 {
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    // A value from another database cannot be used.
    let other = open(&new_disks(1), Options::default()).await.unwrap();
    let upload = other.upload("a", &bytes[..], None).await.unwrap();
    let mut changes = Changes::new();
    changes.set_uploaded("a", upload, DataType::Block).unwrap();
    let error = database.commit(changes).await.unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    other.close().await;
    database.close().await;
}

/// Readers go on while a commit waits for a store that is slow.
#[tokio::test]
async fn nothing_is_shown_before_all_stores_have_it() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let keys = [1, 2].map(|store_no| key_in(&database, store_no, 0));
    // The second store writes nothing for a while.
    let gate = disks[1].hold();
    let mut changes = set(&keys[0], *b"new");
    changes.set(&keys[1], *b"new", DataType::Block).unwrap();
    let later = set(key_in(&database, 1, 1), *b"later");
    {
        let mut joint = pin!(database.commit(changes));
        let mut later = pin!(database.commit(later));
        let wait = Duration::from_millis(100);
        let result = tokio::time::timeout(wait, joint.as_mut()).await;
        assert!(result.is_err());
        let result = tokio::time::timeout(wait, later.as_mut()).await;
        assert!(result.is_err());
        assert_eq!(value(&database, &keys[0]).await, None);
        drop(gate);
        joint.await.unwrap();
        later.await.unwrap();
    }
    for key in &keys {
        assert_eq!(value(&database, key).await.unwrap(), b"new");
    }
    database.close().await;
}

/// The limit in the options is for each folder, and 0 switches the cache off.
#[tokio::test]
async fn the_cache_has_the_limit_from_the_options() {
    assert_eq!(Options::default().cache_memory, 256 << 20);
    for (seed, is_kept) in [(0, false), (1, true), (2, true)] {
        let disks = new_disks(2);
        let database = open(&disks, some_cache(seed)).await.unwrap();
        for number in 0..40 {
            for store_no in [1, 2] {
                let key = key_in(&database, store_no, number);
                database.commit(set(&key, [7; 1000])).await.unwrap();
            }
        }
        database.compact().await.unwrap();
        for store_no in [1, 2] {
            let count = database.shared(store_no).cached_objects();
            assert_eq!(count > 0, is_kept, "{count}");
            // Only the largest of them has room for all.
            assert_eq!(count == 40, seed == 2, "{count}");
        }
        let key = key_in(&database, 1, 0);
        for _ in 0..3 {
            assert_eq!(value(&database, &key).await, Some(vec![7; 1000]));
        }
        database.close().await;
    }
}
