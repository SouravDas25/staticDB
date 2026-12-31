//! Tests with several stores.

mod closing;
mod collections;
mod crashes;
mod deleting;
mod folders;
mod listing;
mod random;
mod streams;
mod using;
mod versions;

use std::pin::pin;
use std::sync::LazyLock;
use std::time::Duration;

use super::*;
use crate::address::{Address, OwnedPart, Part};
use crate::collections::KeyType;
use crate::collections::testing::kind;
use crate::listing::{List, Listed};
use crate::opening::OpenDisk;
use crate::placement::ByRoom;
use staticdb_disk::Upload;
use staticdb_disk::testing::{NO_LIMIT, SMALL, with_cache};
use staticdb_files::Disk;
use staticdb_files::fake::{FakeDisk, Fault};

/// Everything small, so that much happens with little data.
const SMALL_SIZES: Settings = Settings {
    disk: SMALL,
    placement: &ByRoom,
};

/// Options for a cache that keeps nothing, hardly anything or everything.
fn some_cache(seed: u64) -> Options {
    Options {
        cache_memory: with_cache(SMALL, seed).cache,
        ..Options::default()
    }
}

/// Opens a database on these disks, with small tables.
async fn open(disks: &[FakeDisk], options: Options) -> Result<Database, Error> {
    let limits = vec![NO_LIMIT; disks.len()];
    open_with(disks, &limits, SMALL_SIZES, options).await
}

/// The same with other sizes. Each disk has a limit of its own.
async fn open_with(
    disks: &[FakeDisk],
    limits: &[Option<u64>],
    settings: Settings,
    options: Options,
) -> Result<Database, Error> {
    let disks = disks.iter().zip(limits).map(|(disk, limit)| {
        let disk = disk.clone();
        let open: OpenDisk = Box::new(move || Ok(Arc::new(disk) as Arc<dyn Disk>));
        (open, *limit)
    });
    Database::open_disks(disks.collect(), settings, options).await
}

fn new_disks(count: u64) -> Vec<FakeDisk> {
    (1..=count).map(FakeDisk::new).collect()
}

/// All keys are text, without and with a partition key.
static PLAIN: LazyLock<Kind> = LazyLock::new(|| kind(None, KeyType::Text));
static GROUPED: LazyLock<Kind> = LazyLock::new(|| kind(Some(KeyType::Text), KeyType::Text));

/// A collection for tests that only need simple keys.
async fn plain(database: &Database) -> Collection {
    let created = database.create_collection("plain", &PLAIN).await;
    created.unwrap()
}

fn set<'a>(
    collection: &Collection,
    address: impl Into<Address<'a>>,
    value: impl Into<Arc<[u8]>>,
) -> Changes {
    let mut changes = Changes::new();
    let result = changes.set(collection, address, value);
    result.unwrap();
    changes
}

/// The number of the store that has this partition key.
fn store_of(database: &Database, partition_key: &[u8]) -> Result<u32, Error> {
    let store = database.router.store_for(partition_key)?;
    Ok(store.number())
}

/// A key or partition key that belongs to this store. Another number gives another one.
fn key_in(database: &Database, store_no: u32, number: u32) -> String {
    let is_there = |key: &String| {
        let store = store_of(database, key.as_bytes());
        store.is_ok_and(|store| store == store_no)
    };
    let mut keys = (0..).map(|try_no: u32| format!("key{number}-{try_no}"));
    keys.find(is_there).unwrap()
}

/// The address of something in a list.
fn address_of(listed: &Listed) -> Address<'_> {
    fn part(part: &OwnedPart) -> Part<'_> {
        match part {
            OwnedPart::Text(text) => text.into(),
            OwnedPart::Number(number) => (*number).into(),
            OwnedPart::Bytes(bytes) => bytes.into(),
        }
    }
    Address {
        partition_key: listed.partition_key.as_ref().map(part),
        id: part(&listed.id),
    }
}

async fn value(collection: &Collection, address: impl Into<Address<'_>>) -> Option<Vec<u8>> {
    let object = collection.get(address).await.unwrap();
    object.map(|object| object.to_vec())
}

/// Two collections with partition keys, and one without.
async fn collections(database: &Database) -> [Collection; 3] {
    collections_of(database, KeyType::Text).await
}

/// The same with keys of this type.
async fn collections_of(database: &Database, ty: KeyType) -> [Collection; 3] {
    let mut all = Vec::with_capacity(3);
    for (name, partition_key) in [
        ("orders", Some(ty)),
        ("notes", Some(ty)),
        ("profiles", None),
    ] {
        let kind = kind(partition_key, ty);
        all.push(database.create_collection(name, &kind).await.unwrap());
    }
    all.try_into().unwrap()
}

/// Every commit sets one object in each collection to its own number. A reader that has seen a
/// number in one of them must find at least the same one in all others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_is_visible_in_all_collections_at_once() {
    let disks = new_disks(3);
    let database = Arc::new(open(&disks, Options::default()).await.unwrap());
    let all = collections(&database).await;
    let [orders, notes, profiles] = &all;
    let commit = |number: u32| {
        let bytes = number.to_le_bytes();
        let mut changes = set(orders, ("user", "one"), bytes);
        let note = changes.set(notes, ("user", "one"), bytes);
        let profile = changes.set(profiles, "user", bytes);
        note.and(profile).unwrap();
        changes
    };
    async fn read([orders, notes, profiles]: &[Collection; 3], at: usize) -> u32 {
        let bytes = match at {
            0 => value(orders, ("user", "one")).await,
            1 => value(notes, ("user", "one")).await,
            _ => value(profiles, "user").await,
        };
        u32::from_le_bytes(bytes.unwrap().try_into().unwrap())
    }
    database.commit(commit(0)).await.unwrap();

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for start in 0..3 {
        let (all, done) = (all.clone(), Arc::clone(&done));
        readers.push(tokio::spawn(async move {
            let (mut last, mut count) = (0, 0);
            for at in (0..3).cycle().skip(start) {
                let now = read(&all, at).await;
                assert!(now >= last, "{at} is behind: {now} after {last}");
                (last, count) = (now, count + 1);
                if done.load(std::sync::atomic::Ordering::Relaxed) {
                    return count;
                }
            }
            unreachable!("it goes round and round");
        }));
    }
    for number in 1..=1500 {
        // Some others come in between, also in the same store.
        let other = key_in(&database, number % 3 + 1, 1);
        let other = database.commit(set(profiles, &other, *b"other"));
        let (one, other) = tokio::join!(database.commit(commit(number)), other);
        one.and(other).unwrap();
        // It is visible as soon as it is confirmed.
        assert_eq!(read(&all, number as usize % 3).await, number);
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    for reader in readers {
        assert!(reader.await.unwrap() > 100);
    }
    Arc::into_inner(database).unwrap().close().await;
}

/// Many tasks commit to random stores at the same time. Everything that was confirmed is there
/// after a power cut, and nothing is in the wrong collection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tasks_share_several_stores() {
    let disks = new_disks(4);
    let database = Arc::new(open(&disks, Options::default()).await.unwrap());
    let all = collections(&database).await;
    let mut tasks = Vec::new();
    for task in 0..100_u32 {
        let (database, [orders, notes, profiles]) = (Arc::clone(&database), all.clone());
        tasks.push(tokio::spawn(async move {
            let mut saved = Vec::new();
            for round in 0..20_u32 {
                let user = format!("user{task}-{round}");
                let profile = format!("profile {task} {round}").into_bytes();
                let mut changes = set(&profiles, &user, profile.clone());
                let mut objects = Vec::new();
                for number in 0..(task + round) % 5 {
                    let key = format!("{number}");
                    // Some have slots of their own.
                    let size = if (task + round + number) % 40 == 0 {
                        20_000
                    } else {
                        100
                    };
                    let value = vec![(task + round) as u8; size];
                    let collection = if number % 2 == 0 { &orders } else { &notes };
                    let result = changes.set(collection, (&user, &key), value.clone());
                    result.unwrap();
                    objects.push((key, value));
                }
                database.commit(changes).await.unwrap();
                saved.push((user, profile, objects));
            }
            saved
        }));
    }
    let mut saved = Vec::new();
    for task in tasks {
        saved.extend(task.await.unwrap());
    }
    let disks: Vec<_> = disks.iter().map(|disk| disk.after_power_cut(7)).collect();
    drop(database);
    let database = open(&disks, Options::default()).await.unwrap();
    let [orders, notes, profiles] = collections(&database).await;
    for (user, profile, objects) in &saved {
        assert_eq!(value(&profiles, user).await.as_ref(), Some(profile));
        for (number, (key, expected)) in objects.iter().enumerate() {
            let (here, other) = if number % 2 == 0 {
                (&orders, &notes)
            } else {
                (&notes, &orders)
            };
            let found = value(here, (user, key)).await;
            assert_eq!(found.as_ref(), Some(expected), "{user} {key}");
            assert_eq!(value(other, (user, key)).await, None);
        }
    }
    // All stores had something to do.
    for store_no in 1..=4 {
        let users = saved.iter().map(|(user, ..)| user.as_bytes());
        let count = users.filter(|user| store_of(&database, user).unwrap() == store_no);
        assert!(count.count() > 400);
    }
    database.close().await;
}

/// One disk breaks. Whatever needs it is refused, and everything else goes on.
#[tokio::test]
async fn a_broken_store_does_not_stop_the_others() {
    let disks = new_disks(3);
    let database = open(&disks, Options::default()).await.unwrap();
    let plain = plain(&database).await;
    let keys = [1, 2, 3].map(|store_no| key_in(&database, store_no, 0));
    for key in &keys {
        database.commit(set(&plain, key, *b"old")).await.unwrap();
    }

    // The flush fails, so nobody knows whether the commit is on the disk.
    disks[1].plan(Fault::Fail(2));
    let error = database.commit(set(&plain, &keys[1], *b"new")).await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::ResultUnknown { .. }), "{error}");
    for key in &keys {
        assert_eq!(value(&plain, key).await.unwrap(), b"old");
    }
    // Now this store has stopped.
    let error = database.commit(set(&plain, &keys[1], *b"newer")).await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::Unavailable), "{error}");
    for key in [&keys[0], &keys[2]] {
        database.commit(set(&plain, key, *b"newer")).await.unwrap();
    }
    let stores = database.stores();
    let is_stopped: Vec<_> = stores.iter().map(|store| store.is_stopped).collect();
    assert_eq!(is_stopped, [false, true, false]);
    database.close().await;

    // The commit did reach this disk, so opening again shows it.
    let disks: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
    let database = open(&disks, Options::default()).await.unwrap();
    let plain = super::tests::plain(&database).await;
    for (key, expected) in keys.iter().zip([&b"newer"[..], b"new", b"newer"]) {
        assert_eq!(value(&plain, key).await.unwrap(), expected);
    }
    database
        .commit(set(&plain, &keys[1], *b"last"))
        .await
        .unwrap();
    database.close().await;
}

/// If nobody knows the result, opening again settles it. Then the commit is there in all collections
/// or in none.
#[tokio::test]
async fn an_unknown_result_is_settled_later() {
    let mut seen = [0; 2];
    for seed in 0..20 {
        let disks: Vec<_> = (0..2).map(|at| FakeDisk::new(seed * 2 + at)).collect();
        let database = open(&disks, Options::default()).await.unwrap();
        let [orders, notes, profiles] = collections(&database).await;
        let user = key_in(&database, 2, 0);
        let mut changes = set(&orders, (&user, "one"), *b"new");
        let result = changes.set(&notes, (&user, "one"), vec![7; 2000]);
        result.unwrap();
        let result = changes.set(&profiles, &user, *b"new");
        result.unwrap();
        disks[1].plan(Fault::Broken(2));
        let error = database.commit(changes).await.unwrap_err();
        assert!(matches!(error, Error::ResultUnknown { .. }), "{error}");
        // Nobody sees it before that, and nothing else can be written there either.
        assert_eq!(value(&profiles, &user).await, None);
        let error = database.commit(set(&profiles, &user, *b"other")).await;
        assert!(matches!(error, Err(Error::Unavailable)), "{error:?}");
        database.close().await;
        let disks: Vec<_> = disks
            .iter()
            .map(|disk| disk.after_power_cut(seed))
            .collect();
        let database = open(&disks, Options::default()).await.unwrap();
        let [orders, notes, profiles] = collections(&database).await;
        let found = [
            value(&orders, (&user, "one")).await.is_some(),
            value(&notes, (&user, "one")).await.is_some(),
            value(&profiles, &user).await.is_some(),
        ];
        assert!(found == [true; 3] || found == [false; 3]);
        seen[usize::from(found[0])] += 1;
        database.close().await;
    }
    assert!(seen.iter().all(|&count| count > 1), "{seen:?}");
}

/// A value is written to the disk before its commit. If the object is on another one, it has to
/// be copied.
#[tokio::test]
async fn an_upload_can_be_used_for_any_key() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let [orders, _, profiles] = collections(&database).await;
    let bytes: Vec<u8> = (0..200_000_u32).map(|at| (at % 251) as u8).collect();
    let mut keys = Vec::new();
    for (from, to) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
        // It can also be for another collection.
        let first = key_in(&database, from, 9);
        let upload = orders.upload((&first, "x"), &bytes[..], None).await;
        let key = key_in(&database, to, from);
        let mut changes = Changes::new();
        let result = changes.set_uploaded(&profiles, &key, upload.unwrap());
        result.unwrap();
        database.commit(changes).await.unwrap();
        keys.push(key);
    }
    for key in &keys {
        assert_eq!(value(&profiles, key).await.unwrap(), bytes);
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
    let there = plain(&other).await;
    let upload = there.upload("a", &bytes[..], None).await.unwrap();
    let mut changes = Changes::new();
    let result = changes.set_uploaded(&profiles, "a", upload);
    result.unwrap();
    let error = database.commit(changes).await.unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    other.close().await;
    database.close().await;
}

/// A slow disk does not hold up what is on others, and nobody sees a commit before it is saved.
#[tokio::test]
async fn a_slow_disk_only_holds_up_its_own_commits() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let plain = plain(&database).await;
    let keys = [1, 2].map(|store_no| key_in(&database, store_no, 0));
    let gate = disks[1].hold();
    {
        let mut slow = pin!(database.commit(set(&plain, &keys[1], *b"new")));
        let wait = Duration::from_millis(100);
        let result = tokio::time::timeout(wait, slow.as_mut()).await;
        assert!(result.is_err());
        let other = database.commit(set(&plain, &keys[0], *b"new"));
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, other).await.unwrap().unwrap();
        assert_eq!(value(&plain, &keys[0]).await.unwrap(), b"new");
        assert_eq!(value(&plain, &keys[1]).await, None);
        drop(gate);
        slow.await.unwrap();
    }
    assert_eq!(value(&plain, &keys[1]).await.unwrap(), b"new");
    database.close().await;
}

/// The limit in the options is for each folder, and 0 switches the cache off.
#[tokio::test]
async fn the_cache_has_the_limit_from_the_options() {
    assert_eq!(Options::default().cache_memory, 256 << 20);
    for (seed, is_kept) in [(0, false), (1, true), (2, true)] {
        let disks = new_disks(2);
        let database = open(&disks, some_cache(seed)).await.unwrap();
        let plain = plain(&database).await;
        for number in 0..40 {
            for store_no in [1, 2] {
                let key = key_in(&database, store_no, number);
                database.commit(set(&plain, &key, [7; 1000])).await.unwrap();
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
            assert_eq!(value(&plain, &key).await, Some(vec![7; 1000]));
        }
        database.close().await;
    }
}
