//! What a program can do with collections, addresses and changes, and what is refused.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use staticdb_types::testing::{Random, odd_key};

fn is_invalid<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}

/// The dangerous addresses are those that look alike. Each of them has its own object in each
/// collection, wherever it is read from.
#[tokio::test]
async fn addresses_that_look_alike_are_different_objects() {
    let disks = new_disks(2);
    let mut database = open(&disks, Options::default()).await.unwrap();
    let addresses: [(&[u8], &[u8]); 10] = [
        (b"a", b"bc"),
        (b"ab", b"c"),
        (b"abc", b"abc"),
        (b"a", b"b"),
        (b"b", b"a"),
        (b"abc", b"\x01\0\0\0"),
        (b"abc\x01\0\0\0", b"\x02\0\0\0"),
        (b"\0", b"\0"),
        (b"\0", b"\0\0"),
        (b"\0\0", b"\0"),
    ];
    let mut expected = Vec::new();
    let all = collections_of(&database, KeyType::Bytes).await;
    for (at, collection) in all.iter().enumerate() {
        for (number, (first, second)) in addresses.into_iter().enumerate() {
            let value = format!("{at} {number}").into_bytes();
            // Some of these are the same in the collection without partition keys.
            let is_plain = collection.kind().partition_key.is_none();
            let changes = match is_plain {
                false => set(collection, (first, second), value.clone()),
                true => set(collection, first, value.clone()),
            };
            database.commit(changes).await.unwrap();
            if is_plain {
                expected.retain(|(old, place, _, _)| (*old, *place) != (at, first));
            }
            expected.push((at, first, second, value));
        }
    }
    assert_eq!(expected.len(), 2 * 10 + 7);
    for round in 0..3 {
        let all = collections_of(&database, KeyType::Bytes).await;
        for (at, first, second, expected) in &expected {
            let found = match all[*at].kind().partition_key {
                Some(_) => value(&all[*at], (*first, *second)).await,
                None => value(&all[*at], *first).await,
            };
            assert_eq!(found.as_ref(), Some(expected));
        }
        // These are only close to one that is there.
        for (first, second) in [("abc", "c"), ("a", "bcd"), ("abca", "bc"), ("c", "ab")] {
            let address = (first.as_bytes(), second.as_bytes());
            assert_eq!(value(&all[0], address).await, None);
        }
        match round {
            0 => {
                database.close().await;
                database = open(&disks, some_cache(0)).await.unwrap();
            }
            _ => database.compact().await.unwrap(),
        }
    }
    // Deleting one leaves all others alone.
    let all = collections_of(&database, KeyType::Bytes).await;
    let mut changes = Changes::new();
    changes.delete(&all[0], (b"a", b"bc")).unwrap();
    database.commit(changes).await.unwrap();
    assert_eq!(value(&all[0], (b"a", b"bc")).await, None);
    assert_eq!(value(&all[0], (b"ab", b"c")).await.unwrap(), b"0 1");
    assert_eq!(value(&all[1], (b"a", b"bc")).await.unwrap(), b"1 0");
    database.close().await;
}

/// The longest parts, empty ones, and the wrong number of them, in everything that takes an address.
#[tokio::test]
async fn every_address_is_checked() {
    let database = open(&new_disks(1), Options::default()).await.unwrap();
    let [orders, _, profiles] = collections_of(&database, KeyType::Bytes).await;
    let bytes = vec![0xFF; 70_000];
    let long = |count: usize| &bytes[..count];
    let good: [(&Collection, Address<'_>); 4] = [
        (&orders, (long(30_000), long(35_529)).into()),
        (&orders, (b"\0", long(65_528)).into()),
        (&orders, (long(65_528), b"\0").into()),
        (&profiles, long(65_529).into()),
    ];
    for (number, (collection, address)) in good.into_iter().enumerate() {
        let bytes = [number as u8; 10];
        let upload = collection.upload(address, &bytes[..], None).await.unwrap();
        let mut changes = Changes::new();
        let result = changes.set_uploaded(collection, address, upload);
        result.unwrap();
        database.commit(changes).await.unwrap();
        assert_eq!(value(collection, address).await.unwrap(), bytes);
    }
    let bad: [(&Collection, Address<'_>, bool); 12] = [
        (&orders, b"user1".into(), true),
        (&orders, (b"", b"order").into(), true),
        (&orders, (b"user1", b"").into(), true),
        // These have another type.
        (&orders, (b"user1", "order").into(), true),
        (&orders, (17, b"order").into(), true),
        (&profiles, "user1".into(), true),
        (&orders, (long(30_000), long(35_530)).into(), false),
        (&orders, (long(70_000), b"order").into(), false),
        (&profiles, (b"user1", b"order").into(), true),
        (&profiles, (b"user1", b"").into(), true),
        (&profiles, b"".into(), true),
        (&profiles, long(65_530).into(), false),
    ];
    for (collection, address, is_invalid) in bad {
        let mut changes = Changes::new();
        let upload = profiles.upload(b"x", &b"value"[..], None).await.unwrap();
        for result in [
            collection.get(address).await.map(drop),
            collection.get_stream(address).await.map(drop),
            collection
                .upload(address, &b"value"[..], None)
                .await
                .map(drop),
            changes.set(collection, address, *b"value"),
            changes.set_uploaded(collection, address, upload),
            changes.delete(collection, address),
        ] {
            match result {
                Err(Error::Invalid(_)) => assert!(is_invalid),
                Err(Error::TooLarge(_)) => assert!(!is_invalid),
                result => panic!("{result:?}"),
            }
        }
        // A change that was refused does not say which partition key the others need.
        assert!(changes.is_empty());
        let result = changes.set(&profiles, b"another", *b"value");
        result.unwrap();
        assert_eq!(changes.len(), 1);
    }
    database.close().await;
}

/// All changes of a commit have the same partition key. Another one is refused at once, and what is
/// there already can still be saved.
#[tokio::test]
async fn a_commit_has_one_partition_key() {
    let database = open(&new_disks(2), Options::default()).await.unwrap();
    let [orders, notes, profiles] = collections(&database).await;
    let mut changes = Changes::new();
    let mut add =
        |collection: &Collection, address: Address<'_>| changes.set(collection, address, *b"value");
    add(&orders, ("user1", "one").into()).unwrap();
    // The key of a collection without partition keys counts as one.
    add(&profiles, "user1".into()).unwrap();
    add(&notes, ("user1", "user2").into()).unwrap();
    for other in ["user2", "user", "user11", "User1", "one"] {
        assert!(is_invalid(&add(&orders, (other, "one").into())));
        assert!(is_invalid(&add(&profiles, other.into())));
    }
    assert!(is_invalid(&changes.delete(&notes, ("user2", "user1"))));
    let upload = profiles.upload("user2", &b"value"[..], None).await.unwrap();
    let result = changes.set_uploaded(&profiles, "user2", upload);
    assert!(is_invalid(&result));
    changes.delete(&orders, ("user1", "never there")).unwrap();
    assert_eq!(changes.len(), 4);
    database.commit(changes).await.unwrap();
    assert_eq!(value(&orders, ("user1", "one")).await.unwrap(), b"value");
    assert_eq!(value(&notes, ("user1", "user2")).await.unwrap(), b"value");
    assert_eq!(value(&profiles, "user1").await.unwrap(), b"value");
    assert_eq!(value(&profiles, "user2").await, None);

    // Not even two partition keys in the same partition can be together. Then it would only be up to
    // chance which commits work.
    let partition = |key: &str| database.router.partition(key.as_bytes());
    let first = partition("user1");
    let mut others = (0..).map(|number| format!("other{number}"));
    let same = others.find(|key| partition(key) == first).unwrap();
    let mut changes = set(&orders, ("user1", "one"), *b"new");
    assert!(is_invalid(&changes.delete(&orders, (&same, "one"))));
    database.commit(changes).await.unwrap();

    // Nothing to save is not a commit.
    let saves = |database: &Database| -> u64 {
        let stores = database.stores();
        stores.iter().map(|store| store.saves).sum()
    };
    let before = saves(&database);
    database.commit(Changes::new()).await.unwrap();
    assert_eq!(saves(&database), before);
    database.close().await;
}

/// The same collection of two databases can have different numbers, so nothing may be mixed up.
#[tokio::test]
async fn changes_belong_to_one_database() {
    let [one, other] = [1, 2].map(|seed| vec![FakeDisk::new(seed)]);
    let first = open(&one, Options::default()).await.unwrap();
    let second = open(&other, Options::default()).await.unwrap();
    // It gets another number there. With the same one, it would look like the same object.
    collections(&second).await;
    let (here, there) = (plain(&first).await, plain(&second).await);
    let foreign = set(&there, "key", *b"value");
    let mut mixed = set(&here, "key", *b"value");
    mixed.set(&there, "key", *b"value").unwrap();
    let mut turned = set(&there, "key", *b"value");
    turned.set(&here, "key", *b"value").unwrap();
    for changes in [foreign.clone(), mixed, turned] {
        assert!(is_invalid(&first.commit(changes.clone()).await));
        if changes.len() > 1 {
            assert!(is_invalid(&second.commit(changes).await));
        }
    }
    assert_eq!(value(&here, "key").await, None);
    second.commit(foreign.clone()).await.unwrap();
    second.close().await;

    // After opening it again, this is another database for the old collection.
    let second = open(&other, Options::default()).await.unwrap();
    assert!(is_invalid(&second.commit(foreign).await));
    let there = plain(&second).await;
    assert_eq!(value(&there, "key").await.unwrap(), b"value");
    second.close().await;
    first.close().await;
}

/// A program can keep collections for as long as it likes. They do not keep the folders locked or
/// memory in use, and give an error once the database is closed.
#[tokio::test]
async fn a_collection_can_be_kept_after_closing() {
    for is_dropped in [false, true] {
        let disks = new_disks(2);
        let database = open(&disks, Options::default()).await.unwrap();
        let plain = plain(&database).await;
        database
            .commit(set(&plain, "key", *b"value"))
            .await
            .unwrap();
        let kept = [plain.clone(), database.collection("plain").unwrap()];
        let changes = set(&plain, "key", *b"new");
        let shared = Arc::downgrade(&database.shared(1));
        if !is_dropped {
            database.close().await;
        }
        drop(database);
        let start = std::time::Instant::now();
        while shared.upgrade().is_some() {
            assert!(is_dropped && start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        for collection in &kept {
            assert_eq!((collection.name(), collection.kind()), ("plain", &*PLAIN));
            for result in [
                collection.get("key").await.map(drop),
                collection.get_stream("key").await.map(drop),
                collection.upload("key", &b"new"[..], None).await.map(drop),
            ] {
                assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
            }
        }
        let database = open(&disks, Options::default()).await.unwrap();
        assert!(is_invalid(&database.commit(changes).await));
        database.close().await;
    }
}

/// A database is dropped without closing it, while an upload still needs its store. Nothing else can
/// be used any more, and the folder is free once the upload has ended.
#[tokio::test]
async fn a_dropped_database_ends_although_an_upload_goes_on() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    let plain = plain(&database).await;
    let changes = set(&plain, "key", *b"value");
    database.commit(changes).await.unwrap();
    let (mut client, input) = tokio::io::duplex(10);
    let uploading = plain.clone();
    let upload = tokio::spawn(async move { uploading.upload("new", input, None).await.map(drop) });
    // Most of this only fits once the upload has begun to read.
    client.write_all(&[7; 100]).await.unwrap();
    let shared = Arc::downgrade(&database.shared(1));
    drop(database);
    assert!(shared.upgrade().is_some());
    let result = plain.get("key").await;
    assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
    drop(client);
    let _ = upload.await.unwrap();
    let start = std::time::Instant::now();
    while shared.upgrade().is_some() {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let database = open(&disks, Options::default()).await.unwrap();
    let plain = database.collection("plain").unwrap();
    assert!(plain.get("key").await.unwrap().is_some());
    database.close().await;
}

/// Uploads, downloads and reads are going on while the database is closed. Nobody has to wait for a
/// client, and after closing, nothing comes from memory any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_does_not_wait_for_slow_clients() {
    let disks = new_disks(2);
    let options = Options {
        stream_memory: 1 << 20,
        // It is as small as it can be.
        stream_buffer: 0,
        ..Options::default()
    };
    let database = open(&disks, options).await.unwrap();
    let plain = plain(&database).await;
    let bytes = Random(1).bytes(200_000);
    let keys = [1, 2].map(|store_no| key_in(&database, store_no, 0));
    for key in &keys {
        database.commit(set(&plain, key, &bytes[..])).await.unwrap();
        database
            .commit(set(&plain, &format!("small {key}"), *b"small"))
            .await
            .unwrap();
    }
    let mut uploads = Vec::new();
    for key in keys.clone() {
        let plain = plain.clone();
        let (client, input) = tokio::io::duplex(1000);
        let upload = tokio::spawn(async move { plain.upload(&key, input, None).await.map(drop) });
        uploads.push((client, upload));
    }
    let mut stream = plain.get_stream(&keys[0]).await.unwrap().unwrap();
    // Some commit until it is closed, and read what they have saved after that.
    let database = Arc::new(database);
    let is_over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..8)
        .map(|task| {
            let (database, plain) = (Arc::clone(&database), plain.clone());
            let is_over = Arc::clone(&is_over);
            tokio::spawn(async move {
                let mut saved = 0_u32;
                while !is_over.load(std::sync::atomic::Ordering::Relaxed) {
                    let changes = set(&plain, &format!("task {task}"), saved.to_le_bytes());
                    database.commit(changes).await.unwrap();
                    saved += 1;
                }
                drop(database);
                loop {
                    match plain.get(&format!("task {task}")).await {
                        Ok(_) => tokio::task::yield_now().await,
                        Err(Error::Unavailable) => return saved,
                        Err(error) => panic!("{error}"),
                    }
                }
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    is_over.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut shared = database;
    let database = loop {
        match Arc::try_unwrap(shared) {
            Ok(database) => break database,
            Err(back) => shared = back,
        }
        tokio::task::yield_now().await;
    };
    let limit = Duration::from_secs(20);
    tokio::time::timeout(limit, database.close()).await.unwrap();
    let result = plain.get(&format!("small {}", keys[0])).await;
    assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
    let mut saved = Vec::new();
    for writer in writers {
        saved.push(tokio::time::timeout(limit, writer).await.unwrap().unwrap());
    }
    // What was read ahead is still right, but the rest cannot be read any more.
    let mut found = Vec::new();
    assert!(stream.read_to_end(&mut found).await.is_err());
    assert_eq!(found[..], bytes[..found.len()]);
    for (client, upload) in uploads {
        drop(client);
        // An empty value is small, so it needs no disk.
        let result = tokio::time::timeout(limit, upload).await.unwrap().unwrap();
        assert!(
            matches!(result, Ok(()) | Err(Error::Unavailable)),
            "{result:?}"
        );
    }

    let disks: Vec<_> = disks.iter().map(|disk| disk.after_power_cut(1)).collect();
    let database = open(&disks, Options::default()).await.unwrap();
    let plain = super::plain(&database).await;
    for (task, saved) in saved.into_iter().enumerate() {
        assert!(saved > 0);
        let found = value(&plain, &format!("task {task}")).await.unwrap();
        assert_eq!(u32::from_le_bytes(found.try_into().unwrap()), saved - 1);
    }
    database.close().await;
}

/// Values that would not fit are refused for every kind of key, and nothing is left behind.
#[tokio::test]
async fn the_largest_value_is_the_same_everywhere() {
    let options = Options {
        largest_value: 50_000,
        ..Options::default()
    };
    let database = open(&new_disks(2), options).await.unwrap();
    let [orders, _, profiles] = collections_of(&database, KeyType::Bytes).await;
    for number in 0..10 {
        let user = odd_key(number);
        for size in [50_000, 50_001] {
            let bytes = vec![1; size];
            let results = [
                database
                    .commit(set(&orders, (&user, b"x"), &bytes[..]))
                    .await,
                database.commit(set(&profiles, &user, &bytes[..])).await,
                orders
                    .upload((&user, b"x"), &bytes[..], None)
                    .await
                    .map(drop),
                profiles
                    .upload(&user, &bytes[..], Some(size as u64))
                    .await
                    .map(drop),
            ];
            for result in results {
                match size {
                    50_000 => result.unwrap(),
                    _ => assert!(matches!(result, Err(Error::TooLarge(_)))),
                }
            }
        }
        assert_eq!(value(&profiles, &user).await.unwrap().len(), 50_000);
    }
    database.close().await;
}
