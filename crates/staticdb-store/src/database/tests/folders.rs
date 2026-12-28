//! Which folders belong to a database, and what happens if some are missing, new or wrong.

use super::*;
use crate::collections::{CollectionNo, Keys};
use crate::members::{Members, StoreFile, write};
use staticdb_types::testing::Random;
use staticdb_types::{HashRange, KeyHash, Partition, Ranges};

const STORE: &str = "STORE";

fn without_missing() -> Options {
    Options {
        without_missing: true,
        ..Options::default()
    }
}

/// A database with two collections, and one key in each store. Gives the disks and the keys.
async fn filled(count: u32) -> (Vec<FakeDisk>, Vec<String>) {
    fill(new_disks(count.into())).await
}

async fn fill(disks: Vec<FakeDisk>) -> (Vec<FakeDisk>, Vec<String>) {
    let database = open(&disks, Options::default()).await.unwrap();
    let keys: Vec<_> = (1..)
        .take(disks.len())
        .map(|store_no| key_in(&database, store_no, 0))
        .collect();
    let plain = plain(&database).await;
    let orders = database.create_collection("orders", Keys::WithPartition);
    let orders = orders.await.unwrap();
    for key in &keys {
        let mut changes = set(&plain, key, key.as_bytes());
        let value = key.to_uppercase().into_bytes();
        let result = changes.set(&orders, (key, "order"), value, DataType::Block);
        result.unwrap();
        database.commit(changes).await.unwrap();
    }
    database.close().await;
    (disks, keys)
}

/// These keys are there, and both collections have the numbers that they have always had.
async fn check(database: &Database, keys: &[String]) {
    let numbers = database.collections().into_iter();
    let numbers: Vec<_> = numbers.map(|one| one.entry().number.0).collect();
    assert_eq!(numbers, [2, 1]);
    let [orders, plain] = ["orders", "plain"].map(|name| database.collection(name).unwrap());
    for key in keys {
        assert_eq!(value(&plain, key).await.unwrap(), key.as_bytes());
        let order = value(&orders, (key, "order")).await.unwrap();
        assert_eq!(order, key.to_uppercase().as_bytes());
        assert_eq!(value(&orders, (key, key)).await, None);
    }
}

fn error(result: Result<Database, Error>) -> Error {
    result.err().expect("it should have failed")
}

#[tokio::test]
async fn the_order_of_the_folders_does_not_matter() {
    let (mut disks, keys) = filled(3).await;
    for _ in 0..3 {
        disks.rotate_left(1);
        let database = open(&disks, Options::default()).await.unwrap();
        check(&database, &keys).await;
        assert!(database.missing().is_empty());
        database.close().await;
    }
}

#[tokio::test]
async fn a_missing_folder_is_never_overlooked() {
    let (disks, keys) = filled(3).await;
    let error = error(open(&disks[..2], Options::default()).await);
    assert!(matches!(error, Error::Missing(3)), "{error}");

    let database = open(&disks[..2], without_missing()).await.unwrap();
    assert_eq!(database.missing(), [3]);
    check(&database, &keys[..2]).await;
    let plain = database.collection("plain").unwrap();
    let orders = database.collection("orders").unwrap();
    let missing = &keys[2];
    let unavailable = [
        plain.get(missing).await.map(drop),
        // Never "not found", because nobody can know that.
        orders.get((missing, "no such order")).await.map(drop),
        plain.get_stream(missing).await.map(drop),
        plain.upload(missing, &b"new"[..], None).await.map(drop),
        database.commit(set(&plain, missing, *b"new")).await,
    ];
    for result in unavailable {
        assert!(matches!(result, Err(Error::Unavailable)));
    }
    // The others can still be used.
    let changes = set(&plain, &keys[0], *b"new");
    database.commit(changes).await.unwrap();
    database.close().await;

    let database = open(&disks, Options::default()).await.unwrap();
    let plain = database.collection("plain").unwrap();
    assert_eq!(value(&plain, &keys[0]).await.unwrap(), b"new");
    check(&database, &keys[1..]).await;
    database.close().await;
}

#[tokio::test]
async fn folders_that_do_not_belong_together_are_refused() {
    let (disks, _) = filled(2).await;
    let (others, _) = fill([20, 21].map(FakeDisk::new).into()).await;
    let mixed = [disks[0].clone(), others[1].clone()];
    let is_invalid = |error: Error| matches!(error, Error::Invalid(_));
    assert!(is_invalid(error(open(&mixed, Options::default()).await)));
    assert!(is_invalid(error(open(&[], Options::default()).await)));

    // Two copies of the same store.
    let copy = disks[0].after_kill();
    let all = [disks[0].clone(), disks[1].clone(), copy];
    assert!(is_invalid(error(open(&all, Options::default()).await)));

    // A copy that went its own way for a while. Both now have a list with the same version.
    let copies = [disks[0].after_kill(), disks[1].after_kill()];
    for (disks, seed) in [(&disks, 50), (&copies.to_vec(), 60)] {
        let mut disks = disks.clone();
        disks.push(FakeDisk::new(seed));
        open(&disks, Options::default())
            .await
            .unwrap()
            .close()
            .await;
    }
    let mixed = [disks[0].clone(), copies[1].clone()];
    assert!(is_invalid(error(open(&mixed, without_missing()).await)));
}

#[tokio::test]
async fn the_newest_list_of_stores_is_right() {
    let (mut disks, keys) = filled(2).await;
    let old = disks[1].read(STORE);
    disks.push(FakeDisk::new(9));
    open(&disks, Options::default())
        .await
        .unwrap()
        .close()
        .await;
    // This folder does not know the new one yet.
    disks[1].overwrite(STORE, &old);
    let error = error(open(&disks[..2], Options::default()).await);
    assert!(matches!(error, Error::Missing(3)), "{error}");
    let database = open(&disks, Options::default()).await.unwrap();
    check(&database, &keys).await;
    database.close().await;
    assert_ne!(disks[1].read(STORE), old);
}

/// The power goes off at every step while a database is made, or gets a new folder. It can
/// always be opened again with the same folders, and nothing is lost.
#[test]
fn making_and_adding_can_be_interrupted_anywhere() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build();
    let runtime = runtime.unwrap();
    runtime.block_on(async {
        let (old, keys) = filled(2).await;
        for has_data in [false, true] {
            let start = |seed: u64| {
                let mut disks = Vec::new();
                if has_data {
                    disks.extend(old.iter().map(FakeDisk::after_kill));
                } else {
                    disks.extend([seed, seed + 1].map(FakeDisk::new));
                }
                disks.extend([seed + 2, seed + 3].map(FakeDisk::new));
                disks
            };
            let disks = start(1);
            open(&disks, Options::default())
                .await
                .unwrap()
                .close()
                .await;
            let mut interrupted = 0;
            for (at, disk) in disks.iter().enumerate() {
                for step in 1..=disk.steps() + 40 {
                    let disks = start(step * 10);
                    disks[at].plan(Fault::PowerCut(step));
                    let result = open(&disks, Options::default()).await;
                    let was_interrupted = disks[at].power_is_off();
                    interrupted += u32::from(was_interrupted);
                    if let Ok(database) = result {
                        database.close().await;
                    }
                    let mut random = Random(step);
                    let cut = |disk: &FakeDisk| disk.after_power_cut(random.next());
                    let disks: Vec<_> = disks.iter().map(cut).collect();
                    let database = open(&disks, Options::default()).await.unwrap();
                    assert_eq!(database.stores().len(), 4);
                    if has_data {
                        check(&database, &keys).await;
                    }
                    database.close().await;
                    // Every disk has the whole list of collections, the new ones too.
                    let count = if has_data { 2 } else { 0 };
                    for (disk, store_no) in disks.iter().zip(1..) {
                        let (number, file) = StoreFile::read(&disk.read(STORE)).unwrap();
                        let list = file.members.collections;
                        assert_eq!((number, list.len()), (store_no, count), "step {step}");
                    }
                    if !was_interrupted {
                        break;
                    }
                }
            }
            assert!(interrupted > 50, "{interrupted}");
        }
    });
}

/// Making a database was interrupted before any store was complete, but there are commits. They
/// must not be thrown away.
#[tokio::test]
async fn commits_without_a_store_file_are_damage() {
    let (disks, _) = filled(2).await;
    disks[1].delete(STORE);
    // The first one still knows that there is a second one.
    let error = error(open(&disks, Options::default()).await);
    assert!(matches!(error, Error::Missing(2)), "{error}");
    disks[0].delete(STORE);
    let error = self::error(open(&disks, Options::default()).await);
    assert!(matches!(error, Error::Damaged { .. }), "{error}");
}

/// Adding a disk was interrupted, and only that disk knows about it. The database goes on without it
/// and gets new collections. The list on that disk is never taken for the right one after that.
#[tokio::test]
async fn a_disk_that_was_not_added_cannot_bring_back_an_old_list() {
    for count in 0..4 {
        let (disks, keys) = filled(2).await;
        let (_, mut file) = StoreFile::read(&disks[0].read(STORE)).unwrap();
        file.members.version += 1;
        file.members.stores.push((3, [7; 16]));
        file.members.next_no = 4;
        let new = FakeDisk::new(9);
        staticdb_disk::create(&new, 3, Ranges::default()).unwrap();
        write(&new, 3, &file).unwrap();

        let database = open(&disks, Options::default()).await.unwrap();
        for number in 0..count {
            let name = format!("new {number}");
            let created = database.create_collection(&name, Keys::Plain).await;
            created.unwrap();
        }
        database.close().await;
        let all = |new: &FakeDisk| [&disks[..], std::slice::from_ref(new)].concat();
        match open(&all(&new), Options::default()).await {
            Ok(database) => {
                assert_eq!(count, 0, "a collection is lost");
                database.close().await;
                continue;
            }
            Err(error) => assert!(count > 0 && matches!(error, Error::Invalid(_)), "{error}"),
        }
        // The database still opens without it, and once it is empty, it can be added again.
        for disks in [disks.clone(), all(&FakeDisk::new(9))] {
            let database = open(&disks, Options::default()).await.unwrap();
            assert_eq!(database.collections().len(), 2 + count);
            let plain = database.collection("plain").unwrap();
            for key in &keys {
                assert!(value(&plain, key).await.is_some());
            }
            database.close().await;
        }
    }
}

/// The disks of a database whose stores have these keys, whatever they are.
fn disks_with(stores: &[Ranges]) -> Vec<FakeDisk> {
    let disks = new_disks(stores.len() as u64);
    let file = StoreFile {
        database_id: [1; 16],
        hash_secret: [2; 16],
        members: Members {
            version: 1,
            next_no: 9,
            stores: (1..).take(disks.len()).map(|no| (no, [3; 16])).collect(),
            next_collection: CollectionNo(1),
            collections: Vec::new(),
        },
        partitioner: "hash".to_owned(),
    };
    for ((disk, own), store_no) in disks.iter().zip(stores).zip(1..) {
        staticdb_disk::create(disk, store_no, own.clone()).unwrap();
        write(disk, store_no, &file).unwrap();
    }
    disks
}

/// Otherwise two disks could answer for the same key, or none.
#[tokio::test]
async fn every_partition_has_to_be_on_one_disk_as_a_whole() {
    let range = |first: u64, last: u64| -> Ranges {
        let (first, last) = (KeyHash(first), KeyHash(last));
        [HashRange { first, last }].into_iter().collect()
    };
    let end = Partition(7000).range().last.0;
    let good = disks_with(&[range(0, end), range(end + 1, u64::MAX)]);
    let database = open(&good, Options::default()).await.unwrap();
    let plain = plain(&database).await;
    database
        .commit(set(&plain, "key", *b"value"))
        .await
        .unwrap();
    database.close().await;

    let next = Partition(7001).range().last.0;
    for bad in [
        // The middle one is nowhere, on both, or in two parts.
        [range(0, end), range(next + 1, u64::MAX)],
        [range(0, next), range(end + 1, u64::MAX)],
        [range(0, end + 5), range(end + 6, u64::MAX)],
        // Something is missing at the start or at the end.
        [range(1, end), range(end + 1, u64::MAX)],
        [range(next + 1, u64::MAX), range(end + 1, next)],
        [range(0, end), Ranges::default()],
        [HashRange::ALL, HashRange::ALL].map(|all| [all].into_iter().collect()),
    ] {
        let disks = disks_with(&bad);
        let error = error(open(&disks, Options::default()).await);
        assert!(matches!(error, Error::Damaged { .. }), "{error}");
    }
    // While a disk is missing, two others can still have the same.
    let same = [range(0, end), range(0, end), range(end + 1, u64::MAX)];
    let disks = disks_with(&same);
    let error = error(open(&disks[..2], without_missing()).await);
    assert!(matches!(error, Error::Damaged { .. }), "{error}");
}

/// A newer version can find keys in another way. Nobody else may guess where they are.
#[tokio::test]
async fn an_unknown_partitioner_is_refused() {
    let (disks, _) = filled(2).await;
    let rename = |disk: &FakeDisk, name: &str| {
        let (store_no, mut file) = StoreFile::read(&disk.read(STORE)).unwrap();
        assert_eq!(file.partitioner, "hash");
        file.partitioner = name.to_owned();
        disk.overwrite(STORE, &file.encode(store_no));
    };
    let all: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
    all.iter().for_each(|disk| rename(disk, "ranges of text"));
    // Not even a new folder is added.
    for disks in [all.clone(), [&all[..], &new_disks(1)].concat()] {
        let steps = disks.iter().map(FakeDisk::steps).sum::<u64>();
        let error = error(open(&disks, Options::default()).await);
        let expected = "the database divides its keys in a way";
        assert!(error.to_string().starts_with(expected), "{error}");
        assert!(matches!(error, Error::Invalid(_)));
        // Only the names were made safe.
        let now = disks.iter().map(FakeDisk::steps).sum::<u64>();
        assert_eq!(now - steps, disks.len() as u64);
    }
    // They have to agree, whichever of them is asked first.
    for other in 0..2 {
        let disks: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
        rename(&disks[other], "ranges of text");
        let error = error(open(&disks, Options::default()).await);
        assert!(matches!(error, Error::Invalid(_)), "{error}");
    }
}

#[tokio::test]
async fn a_damaged_store_file_is_noticed() {
    let (disks, _) = filled(2).await;
    let bytes = disks[1].read(STORE);
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 1;
        disks[1].overwrite(STORE, &bad);
        let error = error(open(&disks, Options::default()).await);
        assert!(matches!(error, Error::Damaged { .. }), "byte {at}: {error}");
    }
}
