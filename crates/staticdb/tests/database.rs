//! Tests on a real disk with files, using only what programs can use. See `structs.rs` for structs.

mod common;

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use std::{io, iter};

use common::folder;
use staticdb::{Database, Error, Files, Fill, Folder, KeyType, Options, OwnedPart, ValueStream};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};

/// The collection for tests that only need simple keys.
async fn files(database: &Database) -> Files {
    database.files("files", "name").await.unwrap()
}

async fn put(files: &Files, name: &str, bytes: &[u8]) {
    files.put(name, bytes, None).await.unwrap();
}

async fn read(mut stream: ValueStream) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(stream.size() as usize);
    stream.read_to_end(&mut bytes).await.unwrap();
    bytes
}

fn is_invalid<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}

#[tokio::test]
async fn a_config_file_opens_the_same_database_as_its_folders() {
    let folder = folder("config");
    std::fs::create_dir_all(&folder).unwrap();
    let config = folder.join("shop.toml");
    let text = "folders = [{ path = \"one\", limit = \"5 GB\" }, { path = \"two\" }]";
    std::fs::write(&config, text).unwrap();
    let database = Database::open(&config).await.unwrap();
    assert_eq!(database.stores()[0].limit, 5 << 30);
    put(&files(&database).await, "a", b"data").await;
    database.close().await;

    let folders = ["one", "two"].map(|name| Folder::new(folder.join(name)));
    let database = Database::open_with(folders, Options::default());
    let database = database.await.unwrap();
    let data = files(&database).await.get("a").await.unwrap();
    assert_eq!(data.as_deref(), Some(&b"data"[..]));
    database.close().await;

    let alone = Database::open_with([Folder::new(&config)], Options::default());
    assert!(is_invalid(&alone.await));
    std::fs::write(&config, "folders = [").unwrap();
    let wrong = Database::open(&config).await;
    assert!(matches!(wrong, Err(Error::Config(_))));
}

#[tokio::test]
async fn data_is_still_there_after_opening_again() {
    let folder = folder("again").join("made").join("by the database");

    let database = Database::open(&folder).await.unwrap();
    let notes = database.files("notes", ("user", "name")).await.unwrap();
    let photos = database.files("photos", "user").await.unwrap();
    assert_eq!(photos.get("user1").await.unwrap(), None);
    let mut transaction = database.transaction();
    for (name, bytes) in [("schlüssel", &b""[..]), ("old", b"data")] {
        let put = transaction.put_file(&notes, ("user1", name), bytes, None);
        put.await.unwrap();
    }
    let photo = transaction.put_file(&photos, "user1", &b"\x89PNG"[..], None);
    photo.await.unwrap();
    transaction.commit().await.unwrap();
    assert!(notes.delete(("user1", "old")).await.unwrap());
    // These are not commits.
    assert!(!notes.delete(("user1", "old")).await.unwrap());
    database.transaction().commit().await.unwrap();
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    assert_eq!(database.recovery().commits, 2);
    assert_eq!(database.recovery().ignored_bytes, 0);
    assert_eq!(database.names(), ["notes", "photos"]);
    let notes = database.files("notes", ("user", "name")).await.unwrap();
    let photos = database.files("photos", "user").await.unwrap();
    assert_eq!((notes.name(), photos.name()), ("notes", "photos"));
    let photo = photos.get("user1").await.unwrap().unwrap();
    assert_eq!(photo[..], *b"\x89PNG");
    let empty = notes.get(("user1", "schlüssel")).await.unwrap().unwrap();
    assert!(empty.is_empty());
    assert_eq!(notes.get(("user1", "old")).await.unwrap(), None);
    // The address has to have the parts of this collection.
    assert!(is_invalid(&photos.get("").await));
    assert!(is_invalid(&photos.get(("user1", "a")).await));
    assert!(is_invalid(&notes.get("user1").await));
    assert!(is_invalid(&notes.get(("user1", 17)).await));
    assert!(is_invalid(&photos.list("user1").map(drop)));
    database.close().await;
}

/// The files on a real disk can be replaced while the database has them open.
#[tokio::test]
async fn a_dropped_collection_stays_away() {
    let folders = ["dropped 1", "dropped 2"].map(folder);
    let open = || Database::open_with(folders.iter().map(Folder::new), Options::default());
    let database = open().await.unwrap();
    let files = files(&database).await;
    let notes = database.files("notes", "name").await.unwrap();
    for number in 0..20 {
        let name = format!("name{number}");
        put(&files, &name, &vec![1; 300_000]).await;
        put(&notes, &name, b"note").await;
    }
    assert!(database.drop_collection("files").await.unwrap());
    assert!(!database.drop_collection("files").await.unwrap());
    assert!(is_invalid(&files.get("name1").await));
    database.close().await;

    let database = open().await.unwrap();
    assert_eq!(database.names(), ["notes"]);
    let start = Instant::now();
    while database.stores().iter().any(|store| store.large_values > 0) {
        assert!(start.elapsed().as_secs() < 20);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let files = self::files(&database).await;
    let notes = database.files("notes", "name").await.unwrap();
    for number in 0..20 {
        let name = format!("name{number}");
        assert_eq!(files.get(&name).await.unwrap(), None);
        assert_eq!(notes.get(&name).await.unwrap().unwrap()[..], *b"note");
    }
    database.close().await;
}

/// A key can be any bytes. If it should be text, it has to say so.
#[tokio::test]
async fn any_bytes_can_be_a_key() {
    let folder = folder("bytes");
    let every_byte: Vec<u8> = (0..=255).collect();
    let mut keys: Vec<_> = every_byte.iter().map(|&byte| vec![byte]).collect();
    keys.extend([every_byte, vec![0; 65_529], vec![0xFF; 65_529]]);
    // Each of these is the start of the next one.
    keys.extend((0..100).map(|zeros| [&b"\x02\0\xFF\0"[..], &vec![0; zeros]].concat()));
    let video = vec![5; 1 << 20];

    let open = async |database: &Database| {
        let one = database.files("one", ("id", KeyType::Bytes)).await;
        let names = (("first", KeyType::Bytes), ("second", KeyType::Bytes));
        (one.unwrap(), database.files("both", names).await.unwrap())
    };
    let mut database = Database::open(&folder).await.unwrap();
    let (one, both) = open(&database).await;
    // The same bytes are an ID here, and there both a partition key and an ID.
    let half = |key: &[u8]| key[..key.len().min(32_764)].to_vec();
    for (number, key) in keys.iter().enumerate() {
        let value = &number.to_le_bytes()[..];
        one.insert(key, value, None).await.unwrap();
        let (part, value) = (half(key), &(number + 1000).to_le_bytes()[..]);
        both.put((&part, &part), value, None).await.unwrap();
    }
    let text = "schlüssel".as_bytes();
    one.insert(text, &b"text"[..], None).await.unwrap();
    one.insert(&[0xFF, 0], &video[..], None).await.unwrap();

    // They are read from memory, after opening the database again, and from sorted tables.
    for round in 0..3 {
        let (one, both) = open(&database).await;
        for (number, key) in keys.iter().enumerate() {
            let object = one.get(key).await.unwrap();
            let object = object.unwrap_or_else(|| panic!("key {number} is missing, {round}"));
            assert_eq!(object[..], number.to_le_bytes());
            let part = half(key);
            let object = both.get((&part, &part)).await.unwrap().unwrap();
            assert_eq!(object[..], (number + 1000).to_le_bytes());
        }
        assert_eq!(one.get(text).await.unwrap().unwrap()[..], *b"text");
        assert!(is_invalid(&one.get("schlüssel").await));
        assert_eq!(one.get(b"schl\xFCssel").await.unwrap(), None);
        assert_eq!(one.get(&[0xFF, 0, 0]).await.unwrap(), None);
        let stream = one.get_stream(&[0xFF, 0]).await.unwrap().unwrap();
        assert!(read(stream).await == video);
        match round {
            0 => {
                database.close().await;
                // Otherwise they would never leave memory.
                let mut options = Options::default();
                options.cache_memory = 0;
                let folders = [Folder::new(&folder)];
                database = Database::open_with(folders, options).await.unwrap();
            }
            1 => database.compact().await.unwrap(),
            _ => {}
        }
    }

    let (one, both) = open(&database).await;
    let saves = database.stores()[0].saves;
    for (key, is_empty) in [(vec![], true), (vec![0xFF; 65_530], false)] {
        let value = &b"value"[..];
        let mut transaction = database.transaction();
        for result in [
            one.get(&key).await.map(drop),
            one.get_stream(&key).await.map(drop),
            one.insert(&key, value, None).await,
            one.put(&key, value, None).await,
            one.delete(&key).await.map(drop),
            both.list(&key).map(drop),
            transaction.insert_file(&one, &key, value, None).await,
            transaction.put_file(&one, &key, value, None).await,
            transaction.delete_file(&one, &key),
        ] {
            match result {
                Err(Error::Invalid(_)) => assert!(is_empty),
                Err(Error::TooLarge(_)) => assert!(!is_empty),
                result => panic!("{result:?}"),
            }
        }
        // None of them is in the transaction, so there is nothing to save.
        transaction.commit().await.unwrap();
    }
    assert_eq!(database.stores()[0].saves, saves);
    for key in &keys {
        assert!(one.delete(key).await.unwrap());
        assert_eq!(one.get(key).await.unwrap(), None);
        let part = half(key);
        assert!(both.get((&part, &part)).await.unwrap().is_some());
    }
    database.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

/// The same with several folders. Each commit has several objects, all of them in one folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_can_have_several_folders() {
    let folder = folder("several");
    let folders = || (0..3).map(|number| Folder::new(folder.join(number.to_string())));
    let options = Options::default;
    let names = ("user", ("number", KeyType::Number));
    let database = Database::open_with(folders(), options()).await.unwrap();
    let database = Arc::new(database);
    let orders = database.files("orders", names).await.unwrap();
    let user = |commit: u32| format!("user{commit}");
    let tasks: Vec<_> = (0..300_u32)
        .map(|commit| {
            let (database, orders) = (Arc::clone(&database), orders.clone());
            tokio::spawn(async move {
                let mut transaction = database.transaction();
                for number in 0..5 {
                    let (value, user) = (&commit.to_le_bytes()[..], user(commit));
                    let put = transaction.put_file(&orders, (&user, number), value, None);
                    put.await.unwrap();
                }
                transaction.commit().await.unwrap();
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    // The same folder twice is noticed, and so is a missing one.
    let twice = folders().chain([Folder::new(folder.join("1"))]);
    let error = Database::open_with(twice, options()).await.err().unwrap();
    assert!(matches!(error, Error::Locked), "{error}");
    Arc::into_inner(database).unwrap().close().await;
    let error = Database::open_with(folders().take(2), options()).await;
    assert!(matches!(error, Err(Error::Missing(3))));

    let database = Database::open_with(folders(), options()).await.unwrap();
    let orders = database.files("orders", names).await.unwrap();
    for commit in 0..300_u32 {
        for number in 0..5 {
            let object = orders.get((&user(commit), number)).await.unwrap().unwrap();
            assert_eq!(object[..], commit.to_le_bytes());
        }
    }
    let stores = database.stores();
    assert_eq!(
        stores.iter().map(|store| store.store).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    database.close().await;

    // What is there can be found without the third one, but nothing new can be made.
    let mut options = options();
    options.without_missing = true;
    let database = Database::open_with(folders().take(2), options);
    let database = database.await.unwrap();
    assert_eq!(database.missing(), [3]);
    let orders = database.files("orders", names).await.unwrap();
    let new = database.files("new", "name").await;
    assert!(matches!(new, Err(Error::Missing(3))));
    assert!(matches!(orders.list_all(), Err(Error::Unavailable)));
    database.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn a_database_can_only_be_open_once() {
    let folder = folder("once");
    let database = Database::open(&folder).await.unwrap();
    assert!(matches!(Database::open(&folder).await, Err(Error::Locked)));
    let files = files(&database).await;
    put(&files, "a", b"1").await;
    database.close().await;

    // The old collection does not keep the folder locked.
    let database = Database::open(&folder).await.unwrap();
    assert!(matches!(files.get("a").await, Err(Error::Unavailable)));
    let files = self::files(&database).await;
    assert!(files.get("a").await.unwrap().is_some());
    database.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_tasks_can_commit_at_once() {
    let folder = folder("many");
    let database = Database::open(&folder).await.unwrap();
    let files = files(&database).await;
    let tasks: Vec<_> = (0..2000)
        .map(|i| {
            let files = files.clone();
            tokio::spawn(async move {
                let name = format!("name{i}");
                put(&files, &name, name.as_bytes()).await;
                // It is visible as soon as it is confirmed.
                let file = files.get(&name).await.unwrap().unwrap();
                assert_eq!(file[..], *name.as_bytes());
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    assert_eq!(database.recovery().commits, 2000);
    let files = self::files(&database).await;
    for i in 0..2000 {
        assert!(files.get(&format!("name{i}")).await.unwrap().is_some());
    }
    database.close().await;
}

#[tokio::test]
async fn a_cut_off_commit_is_ignored_on_a_real_disk() {
    let folder = folder("cut");
    let database = Database::open(&folder).await.unwrap();
    let files = files(&database).await;
    put(&files, "a", b"1").await;
    put(&files, "b", b"2").await;
    database.close().await;

    let wal = folder.join("wal").join("000001.wal");
    let file = std::fs::OpenOptions::new().write(true).open(wal).unwrap();
    file.set_len(file.metadata().unwrap().len() - 1).unwrap();
    drop(file);

    for expected in ["1", "3", "4"] {
        let database = Database::open(&folder).await.unwrap();
        let recovery = database.recovery();
        assert_eq!(recovery.ignored_bytes > 0, expected == "1");
        let files = self::files(&database).await;
        assert!(files.get("b").await.unwrap().is_none());
        let next = (expected.parse::<u8>().unwrap() + 2).to_string();
        put(&files, "a", next.as_bytes()).await;
        database.close().await;
    }
}

/// Enough data for several sorted tables, with the sizes that programs get.
#[tokio::test]
async fn data_can_be_larger_than_a_memory_table() {
    const SIZE: usize = 200 << 10;
    let folder = folder("large");
    // Different in each commit and at each place.
    let value = |number: u8, medium: usize| -> Vec<u8> {
        let numbers = (0..SIZE).map(|at| ((at + medium) / 1000).to_le_bytes()[0] ^ number);
        numbers.collect()
    };
    let names = ("user", "name");
    let database = Database::open(&folder).await.unwrap();
    let files = database.files("files", names).await.unwrap();
    for number in 0..25 {
        let (user, mut transaction) = (format!("user{number}"), database.transaction());
        let medium = (0..60).map(|medium| (format!("medium{medium}"), value(number, medium)));
        let small = (0..1000).map(|small| (format!("small{small}"), vec![number; 50]));
        for (name, bytes) in medium.chain(small) {
            let size = Some(bytes.len() as u64);
            let put = transaction.put_file(&files, (&user, &name), &bytes[..], size);
            put.await.unwrap();
        }
        transaction.commit().await.unwrap();
    }
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    // Most of the commits are in sorted tables by now.
    assert!(
        database.recovery().commits < 20,
        "{:?}",
        database.recovery()
    );
    let files = database.files("files", names).await.unwrap();
    for number in 0..25 {
        let user = format!("user{number}");
        for medium in 0..60 {
            let name = format!("medium{medium}");
            let file = files.get((&user, &name)).await.unwrap().unwrap();
            assert!(file[..] == value(number, medium), "{user} {name}");
        }
        for small in (0..1000).step_by(100) {
            let name = format!("small{small}");
            let file = files.get((&user, &name)).await.unwrap().unwrap();
            assert_eq!(file[..], [number; 50]);
        }
        assert_eq!(files.get((&user, "missing")).await.unwrap(), None);
    }
    database.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

/// Different at every place, so that swapped parts are noticed.
fn byte_at(at: u64) -> u8 {
    (at / 4080 + at % 251).to_le_bytes()[0]
}

/// A file goes into the database and comes out again without ever being in memory completely.
#[tokio::test]
async fn files_can_be_streamed() {
    const SIZE: u64 = 100 << 20;
    let folder = folder("streams");
    let open = || {
        let folder = Folder::with_limit(&folder, 4 << 30);
        Database::open_with([folder], Options::default())
    };
    let database = open().await.unwrap();
    let files = files(&database).await;

    // Only the size of this reader is known, as with a file that is being sent.
    let mut next = 0;
    let input = iter::from_fn(move || {
        let part: Vec<u8> = (next..SIZE.min(next + 100_000)).map(byte_at).collect();
        next += part.len() as u64;
        (!part.is_empty()).then_some(part)
    });
    let (mut sender, receiver) = tokio::io::duplex(1 << 20);
    let send = tokio::spawn(async move {
        for part in input {
            sender.write_all(&part).await.unwrap();
        }
    });
    files.insert("video", receiver, Some(SIZE)).await.unwrap();
    send.await.unwrap();
    database.close().await;

    let database = open().await.unwrap();
    let files = self::files(&database).await;
    let mut stream = files.get_stream("video").await.unwrap().unwrap();
    assert_eq!(stream.size(), SIZE);
    let mut buffer = vec![0; 64 << 10];
    let mut at = 0;
    loop {
        let count = stream.read(&mut buffer).await.unwrap();
        if count == 0 {
            break;
        }
        assert!(
            (at..)
                .zip(&buffer[..count])
                .all(|(at, &byte)| byte == byte_at(at))
        );
        at += count as u64;
    }
    assert_eq!(at, SIZE);
    drop(stream);

    let status = database.stores().remove(0);
    assert_eq!(
        (status.limit, status.fill, status.large_values),
        (4 << 30, Fill::Normal, 1)
    );
    assert!(
        (SIZE..SIZE + (3 << 20)).contains(&status.used),
        "{status:?}"
    );
    assert!(files.delete("video").await.unwrap());
    assert!(database.stores()[0].used < 2 << 20);
    database.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

/// Nobody may read from this.
struct Untouched;

impl AsyncRead for Untouched {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        panic!("it was read")
    }
}

/// Gives this many bytes and then an error.
fn broken(count: u64) -> impl AsyncRead {
    struct Broken;
    impl AsyncRead for Broken {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("the client is gone")))
        }
    }
    tokio::io::repeat(1).take(count).chain(Broken)
}

/// Small ones and large ones, which have a place of their own on the disk.
#[tokio::test]
async fn a_file_is_only_added_once() {
    let database = Database::open(folder("added once")).await.unwrap();
    let files = files(&database).await;
    for (name, bytes) in [("small", vec![1; 100]), ("large", vec![2; 1_000_000])] {
        // One that comes slowly, and one that is faster.
        let (mut sender, receiver) = tokio::io::duplex(1000);
        let slow = {
            let files = files.clone();
            tokio::spawn(async move { files.insert(name, receiver, None).await })
        };
        sender.write_all(b"slow").await.unwrap();
        // It has begun once somebody takes this.
        sender.write_all(&[0; 1000]).await.unwrap();
        files.insert(name, &bytes[..], None).await.unwrap();
        drop(sender);
        assert!(matches!(slow.await.unwrap(), Err(Error::Exists)));

        let result = files.insert(name, Untouched, None).await;
        assert!(matches!(result, Err(Error::Exists)), "{result:?}");
        let mut transaction = database.transaction();
        let result = transaction.insert_file(&files, name, Untouched, None).await;
        assert!(matches!(result, Err(Error::Exists)), "{result:?}");
        assert!(files.get(name).await.unwrap().unwrap()[..] == bytes);

        assert!(files.delete(name).await.unwrap());
        assert!(!files.delete(name).await.unwrap());
        files.insert(name, &b"new"[..], Some(3)).await.unwrap();
        assert_eq!(files.get(name).await.unwrap().unwrap()[..], *b"new");
    }
    database.close().await;
}

/// If a file cannot be in a transaction, nothing is read from it. All the others can still be saved.
#[tokio::test]
async fn a_file_that_does_not_fit_in_a_transaction_is_not_read() {
    let database = Database::open(folder("not read")).await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    photos
        .put(("user1", "old"), &b"old"[..], None)
        .await
        .unwrap();
    let mut transaction = database.transaction();
    transaction.delete_file(&photos, ("user1", "old")).unwrap();
    let new = transaction.insert_file(&photos, ("user1", "new"), &b"new"[..], None);
    new.await.unwrap();
    // Another partition key, and two that are changed already.
    for address in [("user2", "new"), ("user1", "new"), ("user1", "old")] {
        let insert = transaction.insert_file(&photos, address, Untouched, None);
        assert!(is_invalid(&insert.await));
        let put = transaction.put_file(&photos, address, Untouched, None);
        assert!(is_invalid(&put.await));
    }
    let last = transaction.put_file(&photos, ("user1", "last"), &b"last"[..], None);
    last.await.unwrap();
    transaction.commit().await.unwrap();
    for (name, is_there) in [("old", false), ("new", true), ("last", true)] {
        let found = photos.get(("user1", name)).await.unwrap();
        assert_eq!(found.as_deref(), is_there.then_some(name.as_bytes()));
    }
    database.close().await;
}

/// Whatever is wrong with a file, the old one stays, and the new one takes no room.
#[tokio::test]
async fn a_file_is_saved_completely_or_not_at_all() {
    let database = Database::open(folder("complete")).await.unwrap();
    let files = files(&database).await;
    let used = || database.stores()[0].used;
    for old in [&b"old"[..], &vec![3; 600_000]] {
        put(&files, "file", old).await;
        let before = used();
        for size in [100, 4_000_000] {
            let zeros = || tokio::io::repeat(0).take(size);
            for said in [size - 1, size + 1, 0] {
                assert!(is_invalid(&files.put("file", zeros(), Some(said)).await));
                assert!(is_invalid(&files.insert("new", zeros(), Some(said)).await));
            }
            let result = files.put("file", broken(size), None).await;
            assert!(
                matches!(&result, Err(Error::Input(error)) if error.to_string().contains("gone")),
                "{result:?}"
            );
            let result = files.insert("new", broken(size), None).await;
            assert!(matches!(result, Err(Error::Input(_))), "{result:?}");
            let too_large = files.put("file", zeros(), Some(1 << 40)).await;
            assert!(matches!(too_large, Err(Error::TooLarge(_))));
        }
        assert!(files.get("file").await.unwrap().unwrap()[..] == *old);
        assert_eq!(files.get("new").await.unwrap(), None);
        // If the input fails while something is written, the room is free once that has ended.
        let start = Instant::now();
        while used() >= before + (2 << 20) {
            assert!(start.elapsed().as_secs() < 20, "{} {before}", used());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    database.close().await;
}

/// Whoever reads a file gets all of it, even if it is replaced or deleted meanwhile.
#[tokio::test]
async fn an_old_stream_goes_on() {
    const SIZE: u64 = 3_000_000;
    let database = Database::open(folder("old stream")).await.unwrap();
    let files = files(&database).await;
    let old: Vec<_> = (0..SIZE).map(byte_at).collect();
    put(&files, "video", &old).await;
    let mut first = files.get_stream("video").await.unwrap().unwrap();
    let mut start = vec![0; 1000];
    first.read_exact(&mut start).await.unwrap();
    put(&files, "video", b"new").await;
    let second = files.get_stream("video").await.unwrap().unwrap();
    assert!(files.delete("video").await.unwrap());
    assert!(files.get_stream("video").await.unwrap().is_none());
    // Something else could take the place of the old one.
    put(&files, "other", &vec![9; SIZE as usize]).await;
    assert!([start, read(first).await].concat() == old);
    assert_eq!(read(second).await, b"new");
    database.close().await;
}

/// Files are listed with their keys and sizes, sorted by ID.
#[tokio::test]
async fn files_are_listed_with_their_sizes() {
    let database = Database::open(folder("listed files")).await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    let names = (("day", KeyType::Number), ("hash", KeyType::Bytes));
    let hashes = database.files("hashes", names).await.unwrap();
    let mut expected = Vec::with_capacity(5);
    for (name, size) in [("a", 0), ("b", 5), ("c", 300_000), ("ä", 1), ("😀", 70_000)] {
        put_sized(&photos, ("user1", name), size).await;
        expected.push((OwnedPart::Text(name.to_owned()), size));
    }
    put_sized(&photos, ("user2", "a"), 7).await;
    put_sized(&hashes, (-5, b"\xFF\0"), 2_000_000).await;
    put_sized(&hashes, (-5, b"\0"), 3).await;
    put_sized(&hashes, (5, b"\0"), 4).await;

    let mut found = Vec::with_capacity(5);
    let mut all = photos.list("user1").unwrap();
    while let Some(photo) = all.next().await.unwrap() {
        let user = OwnedPart::Text("user1".to_owned());
        assert_eq!(photo.partition_key, Some(user));
        found.push((photo.id, photo.size));
    }
    assert_eq!(found, expected);
    // The end stays the end.
    assert_eq!(all.next().await.unwrap(), None);
    assert_eq!(count(photos.list("nobody")).await, 0);
    assert_eq!(count(photos.list_all()).await, 6);
    assert_eq!(count(hashes.list_all()).await, 3);

    let mut all = hashes.list(-5).unwrap();
    for (hash, size) in [(&b"\0"[..], 3), (b"\xFF\0", 2_000_000)] {
        let file = all.next().await.unwrap().unwrap();
        assert_eq!(file.partition_key, Some(OwnedPart::Number(-5)));
        assert_eq!((file.id, file.size), (OwnedPart::Bytes(hash.into()), size));
    }
    assert_eq!(all.next().await.unwrap(), None);
    assert!(is_invalid(&hashes.list("text").map(drop)));
    database.close().await;
}

async fn put_sized<'a>(files: &Files, address: impl Into<staticdb::Address<'a>>, size: u64) {
    let bytes = tokio::io::repeat(1).take(size);
    files.put(address, bytes, Some(size)).await.unwrap();
}

async fn count(list: Result<staticdb::FileList, Error>) -> usize {
    let (mut list, mut count) = (list.unwrap(), 0);
    while list.next().await.unwrap().is_some() {
        count += 1;
    }
    count
}
