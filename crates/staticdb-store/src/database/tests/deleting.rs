//! Deleting collections: what is gone, what stays, and what happens if it fails.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Waker};
use std::time::Instant;

use tokio::io::AsyncReadExt;
use tokio::time::{sleep, timeout};

use super::collections::file_of;
use super::crashes::block_on;
use super::random::{World, pull_the_plug};
use super::*;
use crate::address::split;
use staticdb_disk::testing::everything;
use staticdb_files::fake::Work;
use staticdb_types::testing::Random;

pub(super) const LIMIT: Duration = Duration::from_secs(20);

pub(super) fn assert_deleted<T: std::fmt::Debug>(result: Result<T, Error>) {
    let expected = "the collection was deleted";
    assert!(
        matches!(result, Err(Error::Invalid(problem)) if problem == expected),
        "{result:?}"
    );
}

/// Goes on with this until it waits for the disk.
pub(super) async fn go_on_until_held<T: std::fmt::Debug>(
    mut work: Pin<&mut impl Future<Output = T>>,
    disk: &FakeDisk,
) {
    let start = Instant::now();
    while disk.waiting() == 0 {
        assert!(start.elapsed() < LIMIT);
        let result = timeout(Duration::from_millis(1), work.as_mut()).await;
        assert!(result.is_err(), "{result:?}");
    }
}

/// Whether a disk still has something of this collection anywhere.
fn has_any(database: &Database, collection: &Collection) -> bool {
    let number = collection.entry().number;
    let of_it = |key: &[u8]| split(key).unwrap().1 == number;
    let stores = database.router.stores().iter();
    let stores = stores.map(|store| everything(&database.shared(store.number())));
    stores.flatten().any(|(key, _)| of_it(&key))
}

/// All that can be done with a collection, before and after it was deleted.
#[tokio::test]
async fn a_deleted_collection_is_gone_and_all_others_stay() {
    let disks = new_disks(2);
    let mut database = open(&disks, Options::default()).await.unwrap();
    let [orders, notes, profiles] = collections(&database).await;
    let users: Vec<_> = (0..40).map(|number| format!("user{number}")).collect();
    let large = Random(1).bytes(50_000);
    for user in &users {
        let mut changes = set(&orders, (user, "one"), *b"order");
        for (address, value) in [("two", &large[..]), ("three", b"last")] {
            let result = changes.set(&orders, (user, address), value);
            result.unwrap();
        }
        let note = changes.set(&notes, (user, "one"), *b"note");
        let profile = changes.set(&profiles, user, &large[1..]);
        note.and(profile).unwrap();
        database.commit(changes).await.unwrap();
    }
    let user = &users[0];
    let old = [orders.clone(), database.collection("orders").unwrap()];
    let ready = set(&orders, (user, "one"), *b"too late");
    let mut mixed = set(&notes, (user, "one"), *b"too late");
    mixed.delete(&orders, (user, "one")).unwrap();
    let found = orders.get_with_version((user, "one")).await.unwrap();
    let (_, version) = found.unwrap();
    let mut checked = set(&notes, (user, "one"), *b"too late");
    checked.check(&orders, (user, "one"), version).unwrap();
    let stream = orders.get_stream((user, "two")).await.unwrap();

    assert!(database.delete_collection("orders").await.unwrap());
    for name in ["orders", "never there", "Orders", "", "a\nb"] {
        assert!(!database.delete_collection(name).await.unwrap());
        // Nothing was written for that.
        assert_eq!(file_of(&disks[0]).version, 6);
    }
    let old_ones = async |database: &Database| {
        for orders in &old {
            assert_eq!(orders.name(), "orders");
            assert_deleted(orders.get((user, "one")).await);
            assert_deleted(orders.get((user, "never there")).await);
            assert_deleted(orders.get_stream((user, "two")).await.map(drop));
            let upload = orders.upload((user, "one"), &large[..], None).await;
            assert_deleted(upload.map(drop));
            let upload = notes.upload((user, "one"), &b"new"[..], None).await;
            let mut changes = Changes::new();
            let address = (user, "one");
            assert_deleted(changes.set(orders, address, *b"new"));
            assert_deleted(changes.set_uploaded(orders, address, upload.unwrap()));
            assert_deleted(changes.delete(orders, address));
            assert_deleted(changes.check(orders, address, version));
            assert!(changes.is_empty());
        }
        for changes in [&ready, &mixed, &checked] {
            assert_deleted(database.commit(changes.clone()).await);
        }
    };
    old_ones(&database).await;
    // Whoever reads already can go on.
    let mut found = Vec::new();
    stream.unwrap().read_to_end(&mut found).await.unwrap();
    assert!(found == large);
    let names = |database: &Database| {
        let all = database.collections().into_iter();
        all.map(|one| one.name().to_owned()).collect::<Vec<_>>()
    };
    assert_eq!(names(&database), ["notes", "profiles"]);
    assert!(database.collection("orders").is_none());

    // The new one has another kind of keys, and a number that nobody had before.
    let made = database.create_collection("orders", &PLAIN).await;
    assert_eq!(made.unwrap().entry().number.0, 4);
    old_ones(&database).await;
    for round in 0..3 {
        let [orders, notes, profiles] =
            ["orders", "notes", "profiles"].map(|name| database.collection(name).unwrap());
        for (number, user) in users.iter().enumerate() {
            let is_new = number < 5 && round > 0;
            let expected = is_new.then(|| b"new".to_vec());
            assert_eq!(value(&orders, user).await, expected);
            assert_eq!(value(&notes, (user, "one")).await.unwrap(), b"note");
            assert!(value(&profiles, user).await.unwrap() == large[1..]);
        }
        match round {
            0 => {
                for user in &users[..5] {
                    database.commit(set(&orders, user, *b"new")).await.unwrap();
                }
                database.compact().await.unwrap();
            }
            1 => {
                database.close().await;
                database = open(&disks, some_cache(0)).await.unwrap();
            }
            _ => assert!(!has_any(&database, &old[0])),
        }
    }
    database.close().await;
}

/// The room is free again after a while, also if the database is closed right after deleting. The
/// others keep all that they have.
#[tokio::test]
async fn the_space_of_a_deleted_collection_is_free_again() {
    for is_closed_early in [false, true] {
        let disks = new_disks(2);
        let mut database = open(&disks, Options::default()).await.unwrap();
        let [orders, notes, _] = collections(&database).await;
        let mut random = Random(7);
        for number in 0..300 {
            let user = format!("user{number}");
            // Every tenth has slots of its own.
            let size = if number % 10 == 0 { 30_000 } else { 700 };
            let changes = set(&orders, (&user, "one"), random.bytes(size));
            database.commit(changes).await.unwrap();
            if number % 50 == 0 {
                let changes = set(&notes, (&user, "one"), random.bytes(size));
                database.commit(changes).await.unwrap();
            }
        }
        let used = |database: &Database| -> u64 {
            let stores = database.stores();
            stores.iter().map(|store| store.used).sum()
        };
        let before = used(&database);
        assert!(before > 1_200_000 && has_any(&database, &orders));
        assert!(database.delete_collection("orders").await.unwrap());
        if is_closed_early {
            database.close().await;
            database = open(&disks, Options::default()).await.unwrap();
        }
        let start = Instant::now();
        while has_any(&database, &orders) || used(&database) > before / 2 {
            assert!(start.elapsed() < LIMIT, "{} of {before}", used(&database));
            sleep(Duration::from_millis(1)).await;
        }
        for _ in 0..2 {
            assert!(!has_any(&database, &orders));
            let large: usize = database.stores().iter().map(|one| one.large_values).sum();
            assert_eq!(large, 6);
            let notes = database.collection("notes").unwrap();
            for number in (0..300).step_by(50) {
                let user = format!("user{number}");
                assert_eq!(value(&notes, (&user, "one")).await.unwrap().len(), 30_000);
            }
            database.close().await;
            database = open(&disks, Options::default()).await.unwrap();
        }
        database.close().await;
    }
}

/// While a collection is being deleted, it can still be read, and commits to it wait. They do not hold
/// up others. Then they fail, or are saved if the collection is still there.
#[tokio::test]
async fn commits_wait_until_it_is_decided() {
    for fails in [false, true] {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let [orders, notes, _] = collections(&database).await;
        let user = key_in(&database, 1, 0);
        let changes = set(&orders, (&user, "one"), *b"old");
        database.commit(changes).await.unwrap();
        if fails {
            disks[1].plan(Fault::Fail(2));
        }
        let gate = disks[1].hold_only(&[Work::Write]);
        let mut delete = pin!(database.delete_collection("orders"));
        let mut both = set(&notes, (&user, "both"), *b"new");
        let (_, version) = orders
            .get_with_version((&user, "one"))
            .await
            .unwrap()
            .unwrap();
        both.check(&orders, (&user, "one"), version).unwrap();
        let result = both.set(&orders, (&user, "one"), *b"new");
        result.unwrap();
        go_on_until_held(delete.as_mut(), &disks[1]).await;
        let mut commit = pin!(database.commit(both));
        let short = Duration::from_millis(50);
        assert!(timeout(short, commit.as_mut()).await.is_err());
        assert_eq!(value(&orders, (&user, "one")).await.unwrap(), b"old");
        assert!(database.collection("orders").is_some());
        // These are more than there are places in the queue.
        let mut many = Vec::new();
        for _ in 0..2000 {
            let changes = set(&orders, (&user, "many"), *b"new");
            let mut one = Box::pin(database.commit(changes));
            let mut context = Context::from_waker(Waker::noop());
            assert!(one.as_mut().poll(&mut context).is_pending());
            many.push(one);
            tokio::task::yield_now().await;
        }
        let other = database.commit(set(&notes, (&user, "one"), *b"new"));
        timeout(LIMIT, other).await.unwrap().unwrap();
        assert_eq!(value(&notes, (&user, "both")).await, None);

        drop(gate);
        let (deleted, saved) = timeout(LIMIT, async { tokio::join!(delete, commit) })
            .await
            .unwrap();
        if fails {
            assert!(
                matches!(deleted, Err(Error::NotSaved { .. })),
                "{deleted:?}"
            );
            saved.unwrap();
            assert_eq!(value(&orders, (&user, "one")).await.unwrap(), b"new");
        } else {
            assert!(deleted.unwrap());
            assert_deleted(saved);
            assert_eq!(value(&notes, (&user, "both")).await, None);
        }
    }
}

/// A read waits for the disk while its collection is deleted. Its object may be gone by then, but the
/// answer is never that there was none.
#[tokio::test]
async fn a_slow_read_notices_that_the_collection_was_deleted() {
    let disks = new_disks(1);
    let database = open(&disks, some_cache(0)).await.unwrap();
    let [orders, ..] = collections(&database).await;
    for (key, size) in [("small", 100), ("large", 50_000)] {
        let changes = set(&orders, ("user", key), vec![7; size]);
        database.commit(changes).await.unwrap();
    }
    database.compact().await.unwrap();
    let gate = disks[0].hold_only(&[Work::Read]);
    let mut small = pin!(orders.get(("user", "small")));
    go_on_until_held(small.as_mut(), &disks[0]).await;
    let mut stream = pin!(orders.get_stream(("user", "large")));
    let result = timeout(Duration::from_millis(50), stream.as_mut()).await;
    assert!(result.is_err());
    let delete = timeout(LIMIT, database.delete_collection("orders"));
    assert!(delete.await.unwrap().unwrap());
    drop(gate);
    assert_deleted(small.await);
    assert_deleted(stream.await.map(drop));
}

/// A program begins with commits and does not go on with them. They wait for a place in the queue, or
/// for a collection that is being deleted. Nobody else has to wait for them.
#[tokio::test]
async fn nobody_waits_for_a_commit_that_stands_still() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    let [orders, notes, _] = collections(&database).await;
    let changes = set(&orders, ("user", "one"), *b"value");
    let mut context = Context::from_waker(Waker::noop());
    let mut places = Vec::new();
    let store = database.router.numbered(1).unwrap();
    while let Ok(place) = timeout(Duration::from_millis(50), store.place()).await {
        places.push(place.unwrap());
    }
    let mut first = pin!(database.commit(changes.clone()));
    assert!(first.as_mut().poll(&mut context).is_pending());

    // The first try fails, and the second commit has begun to wait before that.
    disks[0].plan(Fault::Fail(2));
    let gate = disks[0].hold_only(&[Work::Write]);
    let mut delete = pin!(database.delete_collection("orders"));
    go_on_until_held(delete.as_mut(), &disks[0]).await;
    drop(places);
    let mut second = pin!(database.commit(changes));
    assert!(second.as_mut().poll(&mut context).is_pending());
    drop(gate);
    let result = timeout(LIMIT, delete).await.unwrap();
    assert!(matches!(result, Err(Error::NotSaved { .. })), "{result:?}");

    let delete = timeout(LIMIT, database.delete_collection("orders"));
    assert!(delete.await.unwrap().unwrap());
    let other = database.commit(set(&notes, ("user", "one"), *b"value"));
    timeout(LIMIT, other).await.unwrap().unwrap();
    assert_deleted(first.await);
    assert_deleted(second.await);
}

/// The caller stops waiting. The collection is deleted all the same, and closing waits for that.
#[tokio::test]
async fn nobody_has_to_wait_for_deleting() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    collections(&database).await;
    let gate = disks[1].hold_only(&[Work::Write, Work::Flush]);
    {
        let mut delete = pin!(database.delete_collection("orders"));
        let result = timeout(Duration::from_millis(50), delete.as_mut()).await;
        assert!(result.is_err());
    }
    let mut close = pin!(database.close());
    let result = timeout(Duration::from_millis(200), close.as_mut()).await;
    assert!(result.is_err(), "it did not wait for the disk");
    drop(gate);
    timeout(LIMIT, close).await.unwrap();
    for file in disks.iter().map(file_of) {
        assert_eq!((file.collections.len(), file.deleted()), (2, 1));
    }
}

/// The second round fails on one of two disks. If the one that knows more is missing after that, the
/// collection can only be read, because nobody can tell whether it is deleted.
#[tokio::test]
async fn nothing_is_confirmed_that_a_missing_disk_could_delete() {
    // In the first round, each disk takes six steps.
    for (bad, step) in [(0, 7), (1, 7)] {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let [orders, notes, _] = collections(&database).await;
        let user = key_in(&database, 2, 0);
        let mut both = set(&orders, (&user, "one"), *b"value");
        let result = both.set(&notes, (&user, "one"), *b"value");
        result.unwrap();
        database.commit(both.clone()).await.unwrap();
        disks[bad].plan(Fault::Fail(step));
        let result = database.delete_collection("orders").await;
        assert!(
            matches!(result, Err(Error::ResultUnknown { .. })),
            "{result:?}"
        );
        assert_deleted(orders.get((&user, "one")).await);
        assert_deleted(database.commit(both).await);
        assert!(database.collection("orders").is_none());
        database.close().await;
        let closing = |disk: &FakeDisk| {
            let collections = file_of(disk).collections;
            let orders = collections.iter().find(|one| &*one.name == "orders");
            orders.map(|one| one.is_closing)
        };
        // The first disk comes first.
        let expected = [Some(true), None][bad];
        let found: Vec<_> = disks.iter().map(closing).collect();
        assert_eq!(found, [expected, Some(true)]);

        let options = Options {
            without_missing: true,
            ..Options::default()
        };
        let database = open(&disks[1..], options).await.unwrap();
        let [orders, notes] = ["orders", "notes"].map(|name| database.collection(name).unwrap());
        assert_eq!(value(&orders, (&user, "one")).await.unwrap(), b"value");
        let mut both = set(&notes, (&user, "one"), *b"new");
        let result = both.set(&orders, (&user, "one"), *b"new");
        result.unwrap();
        for changes in [both, set(&orders, (&user, "two"), *b"new")] {
            let result = database.commit(changes).await;
            assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
        }
        let changes = set(&notes, (&user, "two"), *b"new");
        database.commit(changes).await.unwrap();
        let result = database.delete_collection("orders").await;
        assert!(matches!(result, Err(Error::Missing(1))), "{result:?}");
        database.close().await;

        let database = open(&disks, Options::default()).await.unwrap();
        let notes = database.collection("notes").unwrap();
        assert_eq!(value(&notes, (&user, "one")).await.unwrap(), b"value");
        assert_eq!(value(&notes, (&user, "two")).await.unwrap(), b"new");
        match database.collection("orders") {
            Some(orders) => {
                assert_eq!(bad, 0);
                assert_eq!(value(&orders, (&user, "one")).await.unwrap(), b"value");
                let changes = set(&orders, (&user, "two"), *b"new");
                database.commit(changes).await.unwrap();
            }
            None => assert_eq!(bad, 1),
        }
        database.close().await;
    }
}

/// After an unknown result, deleting it again, deleting something else and creating something finish
/// it on every disk, and only then are the objects removed.
#[tokio::test]
async fn an_unknown_result_can_be_finished() {
    for next in 0..4 {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let [orders, ..] = collections(&database).await;
        for store_no in [1, 2] {
            let user = key_in(&database, store_no, 0);
            let changes = set(&orders, (&user, "one"), *b"value");
            database.commit(changes).await.unwrap();
        }
        disks[1].plan(Fault::Fail(8));
        let result = database.delete_collection("orders").await;
        assert!(
            matches!(result, Err(Error::ResultUnknown { .. })),
            "{result:?}"
        );
        sleep(Duration::from_millis(20)).await;
        for store_no in [1, 2] {
            assert_eq!(everything(&database.shared(store_no)).len(), 1);
        }
        match next {
            0 => assert!(!database.delete_collection("orders").await.unwrap()),
            1 => assert!(database.delete_collection("notes").await.unwrap()),
            2 => {
                let made = database.create_collection("other", &PLAIN).await;
                made.unwrap();
            }
            _ => {
                let made = database.create_collection("orders", &PLAIN).await;
                assert_eq!(value(&made.unwrap(), "user").await, None);
            }
        }
        for file in disks.iter().map(file_of) {
            assert!(file.collections.iter().all(|one| one.number.0 != 1));
            assert_eq!(file.deleted(), if next == 1 { 2 } else { 1 });
        }
        let start = Instant::now();
        while has_any(&database, &orders) {
            assert!(start.elapsed() < LIMIT);
            sleep(Duration::from_millis(1)).await;
        }
        database.close().await;
    }
}

/// Creating a collection fails, so nobody can use it, but some disks have it. It can be deleted.
#[tokio::test]
async fn a_collection_that_was_not_finished_can_be_deleted() {
    for is_finished in [false, true] {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        disks[1].plan(Fault::Fail(1));
        let result = database.create_collection("orders", &PLAIN).await;
        assert!(
            matches!(result, Err(Error::ResultUnknown { .. })),
            "{result:?}"
        );
        assert!(database.collection("orders").is_none());
        if !is_finished {
            disks[0].plan(Fault::Fail(1));
            let result = database.delete_collection("orders").await;
            assert!(matches!(result, Err(Error::NotSaved { .. })), "{result:?}");
            assert!(database.collection("orders").is_none());
        }
        assert!(database.delete_collection("orders").await.unwrap());
        assert!(!database.delete_collection("orders").await.unwrap());
        // The kind of keys is free too.
        let made = database.create_collection("orders", &GROUPED);
        assert_eq!(made.await.unwrap().entry().number.0, 2);
        database.close().await;
        for file in disks.iter().map(file_of) {
            assert_eq!((file.collections.len(), file.deleted()), (1, 1));
        }
    }
}

/// A commit gets to its disk before the disk is told that the collection is not needed any more, or not
/// at all. What comes later would stay in memory for long, because the disk does not look for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_commit_comes_too_late() {
    let database = Arc::new(open(&new_disks(1), Options::default()).await.unwrap());
    let mut seen = [0; 2];
    for round in 0..80 {
        let made = database.create_collection("one", &PLAIN).await;
        let made = made.unwrap();
        let mut changes = Changes::new();
        if round % 2 == 0 {
            // It never says that this has changed. By then, it is too late too.
            let first = set(&made, "key", *b"value");
            database.commit(first).await.unwrap();
            let (_, version) = made.get_with_version("key").await.unwrap().unwrap();
            changes.check(&made, "key", version).unwrap();
        }
        changes.set(&made, "key", *b"value").unwrap();
        let other = Arc::clone(&database);
        let commit = tokio::spawn(async move {
            // Deleting takes about as long as the longest of these.
            let start = Instant::now();
            while start.elapsed() < Duration::from_micros(round * 5) {
                std::hint::spin_loop();
            }
            other.commit(changes).await
        });
        assert!(database.delete_collection("one").await.unwrap());
        let result = commit.await.unwrap();
        seen[usize::from(result.is_ok())] += 1;
        if result.is_err() {
            assert_deleted(result);
        }
        let start = Instant::now();
        while !everything(&database.shared(1)).is_empty() {
            assert!(start.elapsed() < LIMIT, "it came too late in round {round}");
            sleep(Duration::from_millis(1)).await;
        }
    }
    println!("refused and saved: {seen:?}");
}

/// Many tasks commit to a few collections, and others delete these all the time. Every commit also
/// changes something in a collection that stays, so it is easy to see whether it was saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commits_and_deletes_at_the_same_time() {
    const NAMES: [&str; 3] = ["one", "two", "three"];
    const TASKS: u32 = 24;
    let disks = new_disks(3);
    let database = Arc::new(open(&disks, some_cache(1)).await.unwrap());
    let stays = database.create_collection("stays", &PLAIN);
    let stays = stays.await.unwrap();
    let running = Arc::new(AtomicU32::new(TASKS));
    let start = Instant::now();
    let mut tasks = Vec::new();
    for task in 0..TASKS {
        let (database, stays) = (Arc::clone(&database), stays.clone());
        let running = Arc::clone(&running);
        tasks.push(tokio::spawn(async move {
            // The number of the collection and the key of each commit.
            let mut saved = Vec::new();
            let mut last = BTreeMap::new();
            let mut refused = 0;
            for round in 0..500_u32 {
                // On a busy computer, creating a collection can take long.
                if start.elapsed() > Duration::from_secs(5) {
                    break;
                }
                let name = NAMES[(task + round) as usize % 3];
                let made = database.create_collection(name, &PLAIN).await.unwrap();
                let number = made.entry().number.0;
                // The same few keys again and again, in all collections with this name.
                let key = format!("key{task}-{}", round % 5);
                // Some are written before the commit gets its turn.
                let size = if round % 10 == 0 { 20_000 } else { 100 };
                let mut bytes = number.to_le_bytes().to_vec();
                bytes.resize(size, task as u8);
                let mut changes = Changes::new();
                let result = changes.set(&made, &key, bytes);
                if result.is_err() {
                    assert_deleted(result);
                    continue;
                }
                let before = set(&stays, &key, number.to_le_bytes());
                database.commit(before).await.unwrap();
                let result = changes.set(&stays, &key, round.to_le_bytes());
                result.unwrap();
                let result = database.commit(changes).await;
                let is_saved = result.is_ok();
                if !is_saved {
                    assert_deleted(result);
                }
                let expected = [number, round][usize::from(is_saved)].to_le_bytes();
                assert_eq!(value(&stays, &key).await.unwrap(), expected);
                // Nobody ever finds something of another collection.
                match made.get(&key).await {
                    Ok(found) => {
                        assert!(is_saved, "the collection is there after all");
                        let found = found.expect("it was saved, and nobody has deleted it");
                        assert_eq!(found[..4], number.to_le_bytes());
                    }
                    result => assert_deleted(result),
                }
                last.insert(key.clone(), expected);
                match is_saved {
                    true => saved.push((number, key)),
                    false => refused += 1,
                }
            }
            running.fetch_sub(1, Ordering::Relaxed);
            (saved, last, refused)
        }));
    }
    let deleters = [0, 1].map(|at| {
        let (database, running) = (Arc::clone(&database), Arc::clone(&running));
        tokio::spawn(async move {
            let mut count = 0;
            for name in NAMES.iter().cycle().skip(at) {
                if running.load(Ordering::Relaxed) == 0 {
                    break;
                }
                let old = database.collection(name);
                count += usize::from(database.delete_collection(name).await.unwrap());
                // From here on, it is gone.
                if let Some(old) = old {
                    assert_deleted(old.get("key0-0").await);
                    assert_deleted(Changes::new().delete(&old, "key0-0"));
                }
                sleep(Duration::from_millis(2)).await;
            }
            count
        })
    });
    let all = async {
        let (mut saved, mut last) = (Vec::new(), BTreeMap::new());
        let (mut refused, mut deleted) = (0, 0);
        for task in tasks {
            let (some, others, count) = task.await.unwrap();
            saved.extend(some);
            last.extend(others);
            refused += count;
        }
        for deleter in deleters {
            deleted += deleter.await.unwrap();
        }
        (saved, last, refused, deleted)
    };
    let all = timeout(Duration::from_secs(60), all).await;
    let (saved, last, refused, deleted) = all.expect("somebody waits for ever");
    let count = saved.len();
    println!("saved {count}, refused {refused}, deleted {deleted}");
    assert!(count > 100 && refused > 0 && deleted > 1);
    // The others have nothing of what was deleted.
    database.compact().await.unwrap();
    let there = database.collections();
    let numbers: Vec<_> = there.iter().map(|one| one.entry().number).collect();
    for store_no in 1..=3 {
        for (key, _) in everything(&database.shared(store_no)) {
            let (_, number, _) = split(&key).unwrap();
            assert!(numbers.contains(&number), "a deleted object");
        }
    }

    let disks = pull_the_plug(&disks, &mut Random(1));
    drop(database);
    let database = open(&disks, Options::default()).await.unwrap();
    let stays = database.collection("stays").unwrap();
    for (key, expected) in &last {
        assert_eq!(value(&stays, key).await.unwrap(), expected);
    }
    for collection in database.collections() {
        let number = collection.entry().number.0;
        for (_, key) in saved.iter().filter(|(saved, _)| *saved == number) {
            let found = value(&collection, key).await.unwrap();
            assert_eq!(found[..4], number.to_le_bytes());
        }
    }
    database.close().await;
}

/// Deletes a collection while a disk fails, and then goes on, up to opening the database again. If it is
/// `eager`, the program tries it again and wants other things too. Gives the first answer.
async fn fail_once(
    world: &mut World,
    bad: usize,
    fault: Fault,
    is_eager: bool,
    left_out: Option<usize>,
) -> Result<bool, Error> {
    let database = world.open().await;
    world.disks[bad].plan(fault);
    let result = world.delete(&database).await;
    if is_eager {
        for _ in 0..2 {
            world.commit(&database).await;
            let _ = world.delete(&database).await;
            world.create(&database).await;
        }
    }
    world.commit(&database).await;
    world.disks = pull_the_plug(&world.disks, &mut Random(world.disks[bad].steps()));
    drop(database);
    if let Some(left_out) = left_out {
        world.leave_out(left_out).await;
    }
    world.inspect();
    result
}

/// The power goes off or a disk fails, in every way and at every step of deleting a collection. No
/// commit is lost unless its collection is deleted for sure. What is deleted for sure is gone for ever,
/// whichever disk is left out.
#[test]
fn deleting_can_fail_anywhere() {
    // Each disk takes 10 steps for it. Some of what is hit goes on in the background.
    const STEPS: u64 = 14;
    let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
    let start = async |count: usize| {
        let mut world = World::new(2 * count as u64, count);
        let database = world.open().await;
        while database.collections().len() < 6 {
            world.create(&database).await;
        }
        for _ in 0..12 {
            world.commit(&database).await;
        }
        database.close().await;
        world.inspect();
        world
    };
    let worlds = [1, 2, 3].map(|count| block_on(start(count)));
    let run = |count: usize, bad: usize, kind: usize| {
        let mut seen = [0; 4];
        for step in 1..=STEPS {
            // Each disk is left out once, and once none of them.
            let left_out = (0..count).map(Some).filter(|_| count > 1);
            for (way, left_out) in left_out.chain([None]).enumerate() {
                let mut world = worlds[count - 1].copy();
                let is_eager = (way + kind + step as usize).is_multiple_of(2);
                let fault = faults[kind](step);
                let result = block_on(fail_once(&mut world, bad, fault, is_eager, left_out));
                seen[3] += world.seen.unclear;
                match result {
                    Ok(true) => seen[0] += 1,
                    Err(Error::NotSaved { .. }) => seen[1] += 1,
                    Err(Error::ResultUnknown { .. }) => seen[2] += 1,
                    // It was the log or a table.
                    Err(Error::Unavailable) => {}
                    result => panic!("{result:?}"),
                }
                // After that, everything works again.
                let database = block_on(world.open());
                block_on(world.create(&database));
                block_on(world.delete(&database)).unwrap();
                block_on(world.commit(&database));
                block_on(database.close());
                match way {
                    0 => block_on(world.clear_out()),
                    _ => world.inspect(),
                }
            }
        }
        seen
    };
    let seen = thread::scope(|scope| {
        let disks = (1..=3).flat_map(|count| (0..count).map(move |bad| (count, bad)));
        let cases = disks.flat_map(|(count, bad)| (0..4).map(move |kind| (count, bad, kind)));
        let run = &run;
        let threads: Vec<_> = cases
            .map(|(count, bad, kind)| scope.spawn(move || run(count, bad, kind)))
            .collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 4], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("deleted, not saved, unknown, unclear: {seen:?}");
    assert!(seen.iter().all(|&count| count > 100), "{seen:?}");
}
