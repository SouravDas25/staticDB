//! Commits that are only saved if the objects that they are based on have not changed since.

use tokio::time::timeout;

use super::deleting::{LIMIT, assert_deleted, go_on_until_held};
use super::*;
use crate::Check;
use staticdb_files::fake::Work;
use staticdb_types::Version;
use staticdb_types::testing::Random;

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

/// What a program has to say to be sure that this object has not changed.
async fn version(collection: &Collection, address: impl Into<Address<'_>>) -> Version {
    let found = collection.get_with_version(address).await.unwrap();
    found.expect("it is there").1
}

fn assert_changed(result: Result<(), Error>) {
    assert!(matches!(result, Err(Error::Changed)), "{result:?}");
}

fn number_in(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

/// Two objects of this user have the same number. This makes both one higher, and tries again if
/// somebody else was faster. Gives how often that was.
async fn raise([orders, profiles]: &[Collection; 2], user: &str, random: &mut Random) -> usize {
    for failed in 0.. {
        let (one, version_one) = orders.get_with_version((user, "n")).await.unwrap().unwrap();
        let (two, version_two) = profiles.get_with_version(user).await.unwrap().unwrap();
        let mut changes = Changes::new();
        changes.check(orders, (user, "n"), version_one).unwrap();
        changes.check(profiles, user, version_two).unwrap();
        for at in 0..2 {
            // Some have slots of their own.
            let mut bytes = vec![7; if random.chance(5) { BIG } else { 200 }];
            bytes[..8].copy_from_slice(&(number_in(&one) + 1).to_le_bytes());
            let result = match at {
                0 => changes.set(orders, (user, "n"), bytes),
                _ => changes.set(profiles, user, bytes),
            };
            result.unwrap();
        }
        match orders.commit(changes).await {
            Ok(()) => {
                assert_eq!(number_in(&one), number_in(&two));
                return failed;
            }
            result => assert_changed(result),
        }
    }
    unreachable!("it tries for ever")
}

/// Many tasks raise the same few numbers. No change is ever lost, so at the end, the numbers are
/// exactly right.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_change_is_lost() {
    const USERS: usize = 4;
    const TASKS: u64 = 40;
    const ROUNDS: usize = 40;
    let disks = new_disks(2);
    let mut database = open(&disks, some_cache(1)).await.unwrap();
    let [orders, _, profiles] = collections(&database).await;
    let mut both = [orders, profiles];
    let users: Vec<_> = (0..USERS)
        .map(|user| key_in(&database, user as u32 % 2 + 1, user as u32))
        .collect();
    for user in &users {
        let mut changes = set(&both[0], (user, "n"), 0_u64.to_le_bytes());
        changes.set(&both[1], user, 0_u64.to_le_bytes()).unwrap();
        database.commit(changes).await.unwrap();
    }
    let tasks = (0..TASKS).map(|task| {
        let (both, users) = (both.clone(), users.clone());
        tokio::spawn(async move {
            let mut random = Random(task);
            let mut failed = 0;
            for _ in 0..ROUNDS {
                failed += raise(&both, &users[random.below(USERS)], &mut random).await;
            }
            failed
        })
    });
    let mut failed = 0;
    for task in tasks.collect::<Vec<_>>() {
        failed += task.await.unwrap();
    }
    assert!(failed > 100, "{failed}");
    let mut expected = TASKS * ROUNDS as u64;
    for round in 0..3 {
        let mut sum = 0;
        for user in &users {
            let found = value(&both[0], (user, "n")).await.unwrap();
            let same = value(&both[1], user).await.unwrap();
            assert_eq!(number_in(&found), number_in(&same));
            sum += number_in(&found);
        }
        assert_eq!(sum, expected);
        // It goes on in the same way, from tables and after opening it again.
        match round {
            0 => database.compact().await.unwrap(),
            _ => {
                database.close().await;
                database = open(&disks, some_cache(0)).await.unwrap();
                let [orders, _, profiles] = collections(&database).await;
                both = [orders, profiles];
            }
        }
        for user in &users {
            assert_eq!(raise(&both, user, &mut Random(round)).await, 0);
            expected += 1;
        }
    }
    database.close().await;
}

/// A commit with several checks is only saved if all of them hold, wherever the objects are and
/// whatever happened to them before. Nothing but another commit changes a version.
#[tokio::test]
async fn every_object_needs_its_version() {
    let disks = new_disks(2);
    let mut database = open(&disks, some_cache(0)).await.unwrap();
    let user = &key_in(&database, 2, 0);
    let addresses: [Address<'_>; 3] = [(user, "one").into(), (user, "one").into(), user.into()];
    let mut all = collections(&database).await;
    let mut old = Vec::new();
    for value in [vec![1; 100], vec![2; BIG], vec![2; BIG]] {
        for (collection, address) in all.iter().zip(addresses) {
            let changes = set(collection, address, value.clone());
            database.commit(changes).await.unwrap();
            old.push(version(collection, address).await);
            if value[0] == 1 {
                // It is there again after this, but as another version.
                let mut delete = Changes::new();
                delete.delete(collection, address).unwrap();
                database.commit(delete).await.unwrap();
                assert!(
                    collection
                        .get_with_version(address)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
    let right: [Version; 3] = old[6..].try_into().unwrap();
    for round in 0..4 {
        for (at, wrong) in (0..3).flat_map(|at| old.iter().map(move |wrong| (at, wrong))) {
            let mut changes = set(&all[0], (user, "target"), *b"new");
            for (number, collection) in all.iter().enumerate() {
                let version = [right[number], *wrong][usize::from(number == at)];
                let result = changes.check(collection, addresses[number], version);
                result.unwrap();
            }
            let result = database.commit(changes).await;
            let is_saved = value(&all[0], (user, "target")).await.is_some();
            match *wrong == right[at] {
                true => result.unwrap(),
                false => assert_changed(result),
            }
            assert_eq!(is_saved, *wrong == right[at]);
            let mut delete = Changes::new();
            delete.delete(&all[0], (user, "target")).unwrap();
            database.commit(delete).await.unwrap();
        }
        for (number, collection) in all.iter().enumerate() {
            assert_eq!(version(collection, addresses[number]).await, right[number]);
        }
        match round {
            0 => database.compact().await.unwrap(),
            _ => {
                database.close().await;
                database = open(&disks, some_cache(round)).await.unwrap();
                all = collections(&database).await;
            }
        }
    }
    database.close().await;
}

/// A commit can only add an object if there is none, wherever it is and whatever was there before.
#[tokio::test]
async fn an_object_is_added_only_once() {
    let disks = new_disks(2);
    let mut database = open(&disks, some_cache(0)).await.unwrap();
    let user = &key_in(&database, 2, 0);
    let mut orders = collections(&database).await[0].clone();
    for (round, value) in [vec![1; 100], vec![2; BIG], vec![3; 100]]
        .into_iter()
        .enumerate()
    {
        let add = |orders: &Collection, value: &[u8]| {
            let mut changes = set(orders, (user, "two"), value);
            changes.check_new(orders, (user, "one")).unwrap();
            changes.set(orders, (user, "one"), value).unwrap();
            // After the change, a check is too late. It is refused and leaves nothing behind.
            let late = changes.check_new(orders, (user, "two"));
            assert!(matches!(late, Err(Error::Invalid(_))));
            changes
        };
        assert!(!orders.exists((user, "one")).await.unwrap());
        assert!(!orders.delete((user, "one")).await.unwrap());
        orders.commit(add(&orders, &value)).await.unwrap();
        match round {
            0 => {}
            1 => database.compact().await.unwrap(),
            _ => {
                database.close().await;
                database = open(&disks, some_cache(1)).await.unwrap();
                orders = collections(&database).await[0].clone();
            }
        }
        let result = orders.commit(add(&orders, b"wrong")).await;
        assert!(matches!(result, Err(Error::Exists)), "{result:?}");
        for id in ["one", "two"] {
            assert_eq!(super::value(&orders, (user, id)).await.unwrap(), value);
        }
        assert!(orders.exists((user, "one")).await.unwrap());
        assert!(orders.delete((user, "one")).await.unwrap());
    }
    // Without a check that holds, it is a version that has changed.
    let old = version(&orders, (user, "two")).await;
    assert!(orders.delete((user, "two")).await.unwrap());
    let mut changes = Changes::new();
    changes.check(&orders, (user, "two"), old).unwrap();
    changes.check_new(&orders, (user, "one")).unwrap();
    changes.set(&orders, (user, "one"), *b"value").unwrap();
    assert_changed(orders.commit(changes).await);
    assert!(!orders.exists((user, "one")).await.unwrap());
    database.close().await;
    for result in [
        orders.exists((user, "one")).await,
        orders.delete((user, "one")).await,
    ] {
        assert!(matches!(result, Err(Error::Unavailable)));
    }
}

/// Many tasks add and delete the same few objects, or replace them. Each object is deleted exactly as
/// often as it was added, or once less if it is still there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_delete_is_told_the_truth() {
    const KEYS: usize = 3;
    let disks = new_disks(2);
    let database = Arc::new(open(&disks, some_cache(1)).await.unwrap());
    let plain = plain(&database).await;
    let tasks = (0..30).map(|task| {
        let (database, plain) = (Arc::clone(&database), plain.clone());
        tokio::spawn(async move {
            let mut random = Random(task);
            let mut balance = [0_i32; KEYS];
            let mut both = [0; 2];
            for _ in 0..150 {
                let at = random.below(KEYS);
                let key = &format!("key{at}");
                match random.below(20) {
                    0 => database.compact().await.unwrap(),
                    // This does not add one, but the version changes.
                    1..5 => {
                        if let Some((_, version)) = plain.get_with_version(key).await.unwrap() {
                            let mut changes = Changes::new();
                            changes.check(&plain, key, version).unwrap();
                            changes.set(&plain, key, vec![9; 300]).unwrap();
                            let _ = plain.commit(changes).await;
                        }
                    }
                    5..12 => {
                        let mut changes = Changes::new();
                        changes.check_new(&plain, key).unwrap();
                        changes.set(&plain, key, vec![task as u8; 300]).unwrap();
                        match plain.commit(changes).await {
                            Ok(()) => balance[at] += 1,
                            result => assert!(matches!(result, Err(Error::Exists))),
                        }
                        both[0] += 1;
                    }
                    _ => {
                        let was_there = plain.delete(key).await.unwrap();
                        balance[at] -= i32::from(was_there);
                        both[1] += usize::from(was_there);
                    }
                }
            }
            (balance, both)
        })
    });
    let mut balance = [0; KEYS];
    let mut deleted = 0;
    for task in tasks.collect::<Vec<_>>() {
        let (own, both) = task.await.unwrap();
        balance = std::array::from_fn(|at| balance[at] + own[at]);
        deleted += both[1];
    }
    assert!(deleted > 100, "{deleted}");
    for (at, balance) in balance.into_iter().enumerate() {
        let is_there = plain.exists(&format!("key{at}")).await.unwrap();
        assert_eq!(balance, i32::from(is_there));
    }
    database.close().await;
}

/// A check counts like a change, only that nothing is changed.
#[tokio::test]
async fn a_check_is_like_a_change() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    let [orders, notes, profiles] = collections(&database).await;
    let changes = set(&orders, ("user1", "one"), *b"old");
    database.commit(changes).await.unwrap();
    let old = version(&orders, ("user1", "one")).await;
    let mut only = Changes::new();
    only.check(&orders, ("user1", "one"), old).unwrap();
    assert_eq!((only.len(), only.is_empty()), (0, false));

    // It says which partition key the others need, and is refused if it has another one.
    let is_invalid = |result| matches!(result, Err(Error::Invalid(_)));
    assert!(is_invalid(only.check(&profiles, "user2", old)));
    assert!(is_invalid(only.set(&profiles, "user2", *b"new")));
    assert!(is_invalid(only.check(&orders, "user1", old)));
    let other = open(&new_disks(1), Options::default()).await.unwrap();
    assert!(is_invalid(other.commit(only.clone()).await));
    other.close().await;

    // Without changes, it only says whether it holds.
    database.commit(only.clone()).await.unwrap();
    assert_eq!(version(&orders, ("user1", "one")).await, old);
    let mut replace = only.clone();
    replace.set(&orders, ("user1", "one"), *b"new").unwrap();
    let again = replace.clone();
    orders.commit(replace).await.unwrap();
    assert_changed(database.commit(only).await);
    assert_changed(orders.commit(again).await);

    // There are not more than a commit can have. The others are kept.
    let current = version(&orders, ("user1", "one")).await;
    let mut many = set(&notes, ("user1", "one"), *b"note");
    let too_many = loop {
        let result = many.check(&orders, ("user1", "one"), current);
        if result.is_err() {
            break result;
        }
    };
    assert!(matches!(too_many, Err(Error::TooLarge(_))));
    // Then there is no change without its check either.
    let two = many.set_if(&notes, ("user1", "two"), *b"note", Check::IsNew);
    assert!(matches!(two, Err(Error::TooLarge(_))));
    assert_eq!(many.len(), 1);
    database.commit(many).await.unwrap();
    assert_eq!(value(&notes, ("user1", "one")).await.unwrap(), b"note");
    database.close().await;
}

/// A change and its check are added together or not at all. What was there before stays as it was, also
/// a check of the same object.
#[tokio::test]
async fn a_refused_change_takes_its_check_with_it() {
    let database = open(&new_disks(1), Options::default()).await.unwrap();
    let [orders, notes, profiles] = collections(&database).await;
    let one = ("user", "one");
    database.commit(set(&orders, one, *b"old")).await.unwrap();
    let old = version(&orders, one).await;
    let mut changes = Changes::new();
    changes.check(&orders, one, old).unwrap();
    let bytes = vec![1; 200_000];
    let (mut size, mut count) = (bytes.len(), 0);
    while size > 0 {
        let address = ("user", &*count.to_string());
        match changes.set(&notes, address, &bytes[..size]) {
            Ok(()) => count += 1,
            Err(Error::TooLarge(_)) => size /= 2,
            Err(error) => panic!("{error}"),
        }
    }
    let upload = orders.upload(one, &b"new"[..], None).await.unwrap();
    let new = Check::IsNew;
    for result in [
        changes.set_if(&orders, one, *b"new", new),
        changes.set_uploaded_if(&orders, one, upload, new),
        // Nothing else is in this collection, so it can be deleted.
        changes.set_if(&profiles, "user", *b"new", new),
    ] {
        assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    }
    // One that is changed already, and another partition key.
    for address in [("user", "0"), ("other", "one")] {
        let result = changes.set_if(&notes, address, *b"new", Check::Is(old));
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    }
    assert_eq!(changes.len(), count);
    assert!(database.delete_collection("profiles").await.unwrap());
    let again = changes.clone();
    database.commit(changes).await.unwrap();
    assert_eq!(value(&orders, one).await.unwrap(), b"old");
    // The check from before still counts.
    database.commit(set(&orders, one, *b"new")).await.unwrap();
    assert_changed(database.commit(again).await);
    database.close().await;
}

/// The disk is slow while a commit looks up its object. Meanwhile, others are saved in tables, so
/// nobody can tell whether the object is still the same. It is looked up again.
#[tokio::test]
async fn a_slow_lookup_is_done_again() {
    // Writing the manifest again would need the disk for reading.
    let disk = staticdb_disk::Settings {
        manifest: 1 << 20,
        ..SMALL
    };
    let settings = Settings {
        disk,
        ..SMALL_SIZES
    };
    for is_changed in [false, true] {
        let disks = new_disks(1);
        let database = open_with(&disks, &[NO_LIMIT], settings, some_cache(0)).await;
        let database = database.unwrap();
        let plain = plain(&database).await;
        database.commit(set(&plain, "key", *b"old")).await.unwrap();
        database.compact().await.unwrap();
        let mut changes = Changes::new();
        let old = version(&plain, "key").await;
        changes.check(&plain, "key", old).unwrap();
        changes.set(&plain, "key", *b"new").unwrap();

        let gate = disks[0].hold_only(&[Work::Read]);
        let mut commit = pin!(plain.commit(changes));
        go_on_until_held(commit.as_mut(), &disks[0]).await;
        let other = if is_changed { "key" } else { "other" };
        let changes = set(&plain, other, *b"other");
        timeout(LIMIT, database.commit(changes))
            .await
            .unwrap()
            .unwrap();
        // This saves what is in memory. Nobody waits until it is merged.
        let compact = timeout(Duration::from_millis(1), database.compact()).await;
        assert!(compact.is_err());
        let shared = database.shared(1);
        let is_saved = async {
            while shared.saved_objects() < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(LIMIT, is_saved).await.unwrap();
        drop(gate);
        let result = timeout(LIMIT, commit).await.unwrap();
        let found = value(&plain, "key").await.unwrap();
        match is_changed {
            true => {
                assert_changed(result);
                assert_eq!(found, b"other");
            }
            false => {
                result.unwrap();
                assert_eq!(found, b"new");
            }
        }
        database.close().await;
    }
}

/// A commit looks up its object while the collection is deleted. The object may be gone by then, but
/// nobody has changed it.
#[tokio::test]
async fn a_slow_lookup_notices_that_the_collection_was_deleted() {
    let disks = new_disks(1);
    let database = open(&disks, some_cache(0)).await.unwrap();
    let [orders, notes, _] = collections(&database).await;
    for key in ["one", "two"] {
        let changes = set(&orders, ("user", key), *b"value");
        database.commit(changes).await.unwrap();
    }
    database.compact().await.unwrap();
    let mut commits = Vec::new();
    for key in ["one", "two"] {
        let mut changes = set(&notes, ("user", key), *b"new");
        let old = version(&orders, ("user", key)).await;
        changes.check(&orders, ("user", key), old).unwrap();
        commits.push(changes);
    }
    let [first, second] = commits.try_into().unwrap();
    let gate = disks[0].hold_only(&[Work::Read]);
    let mut first = pin!(orders.commit(first));
    go_on_until_held(first.as_mut(), &disks[0]).await;
    let delete = timeout(LIMIT, database.delete_collection("orders"));
    assert!(delete.await.unwrap().unwrap());
    drop(gate);
    // Now it is even gone from the disk.
    database.compact().await.unwrap();
    assert_deleted(first.await);
    assert_deleted(database.commit(second).await);
    assert_eq!(value(&notes, ("user", "one")).await, None);
    database.close().await;
}
