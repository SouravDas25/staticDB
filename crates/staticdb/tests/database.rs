//! Tests on a real disk, using only what programs can use.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use staticdb::{Changes, Collection, DataType, Database, Error, Fill, Folder, Keys, Options};
use tokio::io::AsyncReadExt;

/// An empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

/// The collection for tests that only need simple keys.
async fn files(database: &Database) -> Collection {
    let created = database.create_collection("files", Keys::Plain).await;
    created.unwrap()
}

fn set(collection: &Collection, key: &str, value: &[u8]) -> Changes {
    let mut changes = Changes::new();
    let result = changes.set(collection, key, value, DataType::Block);
    result.unwrap();
    changes
}

#[tokio::test]
async fn data_is_still_there_after_opening_again() {
    let folder = folder("again").join("made").join("by the database");
    let png = DataType::label("image/png").unwrap();

    let database = Database::open(&folder).await.unwrap();
    let orders = database.create_collection("orders", Keys::WithPartition);
    let orders = orders.await.unwrap();
    let photos = database.create_collection("photos", Keys::Plain);
    let photos = photos.await.unwrap();
    assert_eq!(photos.get("user1").await.unwrap(), None);
    let mut changes = Changes::new();
    let photo = changes.set(&photos, "user1", *b"\x89PNG", png.clone());
    let empty = changes.set(&orders, ("user1", "schlüssel"), *b"", DataType::Block);
    let old = changes.set(&orders, ("user1", "old"), *b"data", DataType::Block);
    photo.and(empty).and(old).unwrap();
    database.commit(changes).await.unwrap();
    let mut changes = Changes::new();
    changes.delete(&orders, ("user1", "old")).unwrap();
    database.commit(changes).await.unwrap();
    // This is not a commit.
    database.commit(Changes::new()).await.unwrap();
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    assert_eq!(database.recovery().commits, 2);
    assert_eq!(database.recovery().ignored_bytes, 0);
    let all = database.collections().into_iter();
    let all: Vec<_> = all.map(|one| (one.name().to_owned(), one.keys())).collect();
    let expected = [("orders", Keys::WithPartition), ("photos", Keys::Plain)];
    assert_eq!(all, expected.map(|(name, keys)| (name.to_owned(), keys)));
    let orders = database.collection("orders").unwrap();
    let photos = database.collection("photos").unwrap();
    assert!(database.collection("nothing").is_none());
    let photo = photos.get("user1").await.unwrap().unwrap();
    assert_eq!((&photo.bytes[..], photo.data_type), (&b"\x89PNG"[..], png));
    let empty = orders.get(("user1", "schlüssel")).await.unwrap().unwrap();
    assert!(empty.bytes.is_empty());
    assert_eq!(orders.get(("user1", "old")).await.unwrap(), None);
    assert!(matches!(photos.get("").await, Err(Error::Invalid(_))));
    database.close().await;
}

/// The files on a real disk can be replaced while the database has them open.
#[tokio::test]
async fn a_deleted_collection_stays_away() {
    let folders = ["deleted 1", "deleted 2"].map(folder);
    let open = || Database::open_with(folders.iter().map(Folder::new), Options::default());
    let database = open().await.unwrap();
    let files = files(&database).await;
    let notes = database.create_collection("notes", Keys::Plain);
    let notes = notes.await.unwrap();
    for number in 0..20 {
        let key = format!("key{number}");
        for (collection, value) in [(&files, &vec![1; 300_000][..]), (&notes, b"note")] {
            let changes = set(collection, &key, value);
            database.commit(changes).await.unwrap();
        }
    }
    assert!(database.delete_collection("files").await.unwrap());
    assert!(!database.delete_collection("files").await.unwrap());
    assert!(matches!(files.get("key1").await, Err(Error::Invalid(_))));
    database.close().await;

    let database = open().await.unwrap();
    assert!(database.collection("files").is_none());
    let start = std::time::Instant::now();
    while database.stores().iter().any(|store| store.large_values > 0) {
        assert!(start.elapsed().as_secs() < 20);
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let files = self::files(&database).await;
    let notes = database.collection("notes").unwrap();
    for number in 0..20 {
        let key = format!("key{number}");
        assert_eq!(files.get(&key).await.unwrap(), None);
        assert_eq!(notes.get(&key).await.unwrap().unwrap().bytes[..], *b"note");
    }
    database.close().await;
}

/// A key can be any bytes. Text is only one way to write them.
#[tokio::test]
async fn any_bytes_can_be_a_key() {
    let folder = folder("bytes");
    let every_byte: Vec<u8> = (0..=255).collect();
    let mut keys: Vec<_> = every_byte.iter().map(|&byte| vec![byte]).collect();
    keys.extend([every_byte, vec![0; 65_529], vec![0xFF; 65_529]]);
    // Each of these is the start of the next one.
    keys.extend((0..100).map(|zeros| [&b"\x02\0\xFF\0"[..], &vec![0; zeros]].concat()));
    let video = vec![5; 1 << 20];

    let mut database = Database::open(&folder).await.unwrap();
    let files = files(&database).await;
    let orders = database.create_collection("orders", Keys::WithPartition);
    let orders = orders.await.unwrap();
    // The same bytes are a key here, and there both a partition key and a key.
    let half = |key: &[u8]| key[..key.len().min(32_764)].to_vec();
    for (number, key) in keys.iter().enumerate() {
        let value = number.to_le_bytes();
        let mut changes = Changes::new();
        changes.set(&files, key, value, DataType::Block).unwrap();
        database.commit(changes).await.unwrap();
        let (part, value) = (half(key), (number + 1000).to_le_bytes());
        let mut changes = Changes::new();
        let result = changes.set(&orders, (&part, &part), value, DataType::Block);
        result.unwrap();
        database.commit(changes).await.unwrap();
    }
    database
        .commit(set(&files, "schlüssel", b"text"))
        .await
        .unwrap();
    let upload = files.upload(&[0xFF, 0], &video[..], None).await.unwrap();
    let data_type = DataType::label("video/mp4").unwrap();
    let mut changes = Changes::new();
    let result = changes.set_uploaded(&files, &[0xFF, 0], upload, data_type.clone());
    result.unwrap();
    database.commit(changes).await.unwrap();

    // They are read from memory, after opening the database again, and from sorted tables.
    for round in 0..3 {
        let files = database.collection("files").unwrap();
        let orders = database.collection("orders").unwrap();
        for (number, key) in keys.iter().enumerate() {
            let object = files.get(key).await.unwrap();
            let object = object.unwrap_or_else(|| panic!("key {number} is missing, {round}"));
            assert_eq!(object.bytes[..], number.to_le_bytes());
            let part = half(key);
            let object = orders.get((&part, &part)).await.unwrap().unwrap();
            assert_eq!(object.bytes[..], (number + 1000).to_le_bytes());
        }
        let text = files.get("schlüssel").await.unwrap().unwrap();
        assert_eq!(text.bytes[..], *b"text");
        let same = files.get("schlüssel".as_bytes()).await.unwrap();
        assert_eq!(same, Some(text));
        assert_eq!(files.get(b"schl\xFCssel").await.unwrap(), None);
        assert_eq!(files.get(&[0xFF, 0, 0]).await.unwrap(), None);
        let mut stream = files.get_stream(&[0xFF, 0]).await.unwrap().unwrap();
        assert_eq!(stream.data_type(), &data_type);
        let mut bytes = Vec::with_capacity(video.len());
        stream.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes == video);
        drop(stream);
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

    let files = database.collection("files").unwrap();
    for (key, is_empty) in [(vec![], true), (vec![0xFF; 65_530], false)] {
        let mut changes = Changes::new();
        for result in [
            files.get(&key).await.map(drop),
            files.get_stream(&key).await.map(drop),
            files.upload(&key, &b"value"[..], None).await.map(drop),
            changes.set(&files, &key, *b"value", DataType::Block),
            changes.delete(&files, &key),
        ] {
            match result {
                Err(Error::Invalid(_)) => assert!(is_empty),
                Err(Error::TooLarge(_)) => assert!(!is_empty),
                result => panic!("{result:?}"),
            }
        }
        assert!(changes.is_empty());
    }
    for key in &keys {
        let mut changes = Changes::new();
        changes.delete(&files, key).unwrap();
        database.commit(changes).await.unwrap();
    }
    let orders = database.collection("orders").unwrap();
    for key in &keys {
        assert_eq!(files.get(key).await.unwrap(), None);
        let part = half(key);
        assert!(orders.get((&part, &part)).await.unwrap().is_some());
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
    let database = Database::open_with(folders(), options()).await.unwrap();
    let database = Arc::new(database);
    let orders = database.create_collection("orders", Keys::WithPartition);
    let orders = orders.await.unwrap();
    let user = |commit: u32| format!("user{commit}");
    let tasks: Vec<_> = (0..300_u32)
        .map(|commit| {
            let (database, orders) = (Arc::clone(&database), orders.clone());
            tokio::spawn(async move {
                let mut changes = Changes::new();
                for number in 0..5_u8 {
                    let (value, user) = (commit.to_le_bytes(), user(commit));
                    let result = changes.set(&orders, (&user, &[number]), value, DataType::Block);
                    result.unwrap();
                }
                database.commit(changes).await.unwrap();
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
    let orders = database.collection("orders").unwrap();
    for commit in 0..300_u32 {
        for number in 0..5_u8 {
            let object = orders
                .get((&user(commit), &[number]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(object.bytes[..], commit.to_le_bytes());
        }
    }
    let stores = database.stores();
    assert_eq!(
        stores.iter().map(|store| store.store).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    database.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn a_database_can_only_be_open_once() {
    let folder = folder("once");
    let database = Database::open(&folder).await.unwrap();
    assert!(matches!(Database::open(&folder).await, Err(Error::Locked)));
    let files = files(&database).await;
    database.commit(set(&files, "a", b"1")).await.unwrap();
    database.close().await;

    // The old collection does not keep the folder locked.
    let database = Database::open(&folder).await.unwrap();
    assert!(matches!(files.get("a").await, Err(Error::Unavailable)));
    let files = database.collection("files").unwrap();
    assert!(files.get("a").await.unwrap().is_some());
    database.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_tasks_can_commit_at_once() {
    let folder = folder("many");
    let database = Arc::new(Database::open(&folder).await.unwrap());
    let files = files(&database).await;
    let tasks: Vec<_> = (0..2000)
        .map(|i| {
            let (database, files) = (Arc::clone(&database), files.clone());
            tokio::spawn(async move {
                let key = format!("key{i}");
                let changes = set(&files, &key, key.as_bytes());
                database.commit(changes).await.unwrap();
                // It is visible as soon as it is confirmed.
                let object = files.get(&key).await.unwrap().unwrap();
                assert_eq!(object.bytes[..], *key.as_bytes());
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    Arc::into_inner(database).unwrap().close().await;

    let database = Database::open(&folder).await.unwrap();
    assert_eq!(database.recovery().commits, 2000);
    let files = database.collection("files").unwrap();
    for i in 0..2000 {
        assert!(files.get(&format!("key{i}")).await.unwrap().is_some());
    }
    database.close().await;
}

#[tokio::test]
async fn a_cut_off_commit_is_ignored_on_a_real_disk() {
    let folder = folder("cut");
    let database = Database::open(&folder).await.unwrap();
    let files = files(&database).await;
    database.commit(set(&files, "a", b"1")).await.unwrap();
    database.commit(set(&files, "b", b"2")).await.unwrap();
    database.close().await;

    let wal = folder.join("wal").join("000001.wal");
    let file = std::fs::OpenOptions::new().write(true).open(wal).unwrap();
    file.set_len(file.metadata().unwrap().len() - 1).unwrap();
    drop(file);

    for expected in ["1", "3", "4"] {
        let database = Database::open(&folder).await.unwrap();
        let recovery = database.recovery();
        assert_eq!(recovery.ignored_bytes > 0, expected == "1");
        let files = database.collection("files").unwrap();
        assert!(files.get("b").await.unwrap().is_none());
        let next = (expected.parse::<u8>().unwrap() + 2).to_string();
        let changes = set(&files, "a", next.as_bytes());
        database.commit(changes).await.unwrap();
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
    let database = Database::open(&folder).await.unwrap();
    let orders = database.create_collection("orders", Keys::WithPartition);
    let orders = orders.await.unwrap();
    for number in 0..25 {
        let (user, mut changes) = (format!("user{number}"), Changes::new());
        for medium in 0..60 {
            let address = (&user, &format!("medium{medium}"));
            let bytes = value(number, medium);
            let result = changes.set(&orders, address, bytes, DataType::Block);
            result.unwrap();
        }
        for small in 0..1000 {
            let address = (&user, &format!("small{small}"));
            let result = changes.set(&orders, address, [number; 50], DataType::Block);
            result.unwrap();
        }
        database.commit(changes).await.unwrap();
    }
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    // Most of the commits are in sorted tables by now.
    assert!(
        database.recovery().commits < 20,
        "{:?}",
        database.recovery()
    );
    let orders = database.collection("orders").unwrap();
    for number in 0..25 {
        let user = format!("user{number}");
        for medium in 0..60 {
            let key = format!("medium{medium}");
            let object = orders.get((&user, &key)).await.unwrap().unwrap();
            assert!(object.bytes[..] == value(number, medium), "{user} {key}");
        }
        for small in (0..1000).step_by(100) {
            let key = format!("small{small}");
            let object = orders.get((&user, &key)).await.unwrap().unwrap();
            assert_eq!(object.bytes[..], [number; 50]);
        }
        assert_eq!(orders.get((&user, "missing")).await.unwrap(), None);
    }
    database.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

/// A file goes into the database and comes out again without ever being in memory completely.
#[tokio::test]
async fn files_can_be_streamed() {
    const SIZE: u64 = 100 << 20;
    /// Different at every place, so that swapped parts are noticed.
    fn byte_at(at: u64) -> u8 {
        (at / 4080 + at % 251).to_le_bytes()[0]
    }
    let folder = folder("streams");
    let open = || {
        let folder = Folder::with_limit(&folder, 4 << 30);
        Database::open_with([folder], Options::default())
    };
    let database = open().await.unwrap();
    let files = files(&database).await;

    // Only the size of this reader is known, as with a file that is being sent.
    let mut next = 0;
    let input = std::iter::from_fn(move || {
        let part: Vec<u8> = (next..SIZE.min(next + 100_000)).map(byte_at).collect();
        next += part.len() as u64;
        (!part.is_empty()).then_some(part)
    });
    let (sender, receiver) = tokio::io::duplex(1 << 20);
    let send = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let mut sender = sender;
        for part in input {
            sender.write_all(&part).await.unwrap();
        }
    });
    let value = files.upload("video", receiver, Some(SIZE)).await.unwrap();
    send.await.unwrap();
    assert_eq!(value.size(), SIZE);
    let mut changes = Changes::new();
    let video = DataType::label("video/mp4").unwrap();
    let result = changes.set_uploaded(&files, "video", value, video.clone());
    result.unwrap();
    database.commit(changes).await.unwrap();
    database.close().await;

    let database = open().await.unwrap();
    let files = database.collection("files").unwrap();
    let mut stream = files.get_stream("video").await.unwrap().unwrap();
    assert_eq!((stream.size(), stream.data_type()), (SIZE, &video));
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
    let mut changes = Changes::new();
    changes.delete(&files, "video").unwrap();
    database.commit(changes).await.unwrap();
    assert!(database.stores()[0].used < 2 << 20);
    database.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}
