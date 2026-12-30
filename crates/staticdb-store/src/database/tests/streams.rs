//! All stores of a database share the buffers for streams.

use tokio::io::AsyncReadExt;

use super::*;
use staticdb_types::testing::Random;

fn uploaded(collection: &Collection, key: &str, value: Upload) -> Changes {
    let mut changes = Changes::new();
    let result = changes.set_uploaded(collection, key, value);
    result.unwrap();
    changes
}

#[tokio::test]
async fn the_buffers_are_as_in_the_options() {
    const LEAST: usize = SMALL.most_small;
    for (memory, size, expected) in [
        (256 << 20, 261_120, (261_120, 1028)),
        (100_000, 20_000, (16_320, 6)),
        (0, 0, (LEAST, 2)),
    ] {
        let mut options = Options::default();
        if memory != options.stream_memory {
            (options.stream_memory, options.stream_buffer) = (memory, size);
        }
        let database = open(&new_disks(2), options).await.unwrap();
        assert_eq!(database.router.buffers().sizes(), expected);
        database.close().await;
    }
}

/// With a single pair, all of them have to wait for each other: uploads, downloads, and commits
/// that copy a value to another store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_and_copies_share_one_pair_of_buffers() {
    let options = Options {
        stream_memory: 0,
        ..Options::default()
    };
    let database = open(&new_disks(3), options).await.unwrap();
    let buffers = Arc::clone(database.router.buffers());
    let plain = plain(&database).await;
    let database = Arc::new(database);
    let tasks = (0..30).map(|task| {
        let (database, plain) = (Arc::clone(&database), plain.clone());
        tokio::spawn(async move {
            let mut random = Random(task);
            for round in 0..5 {
                let count = random.below(100_000);
                let bytes = random.bytes(count);
                let size = random.chance(50).then_some(count as u64);
                // Most of the time, the second key belongs to another store.
                let first = format!("first {task} {round}");
                let value = plain.upload(&first, &bytes[..], size).await.unwrap();
                let key = format!("key {task} {round}");
                let changes = uploaded(&plain, &key, value);
                database.commit(changes).await.unwrap();
                let mut stream = plain.get_stream(&key).await.unwrap().unwrap();
                let mut found = Vec::with_capacity(count);
                stream.read_to_end(&mut found).await.unwrap();
                assert!(found == bytes);
            }
        })
    });
    for task in tasks.collect::<Vec<_>>() {
        // If they waited for each other for ever, this would notice it.
        let result = tokio::time::timeout(Duration::from_secs(60), task).await;
        result.unwrap().unwrap();
    }
    assert_eq!(buffers.made(), 2);
    Arc::into_inner(database).unwrap().close().await;
}

/// Whoever reads a damaged value, the error says once which store it is in.
#[tokio::test]
async fn damage_names_the_store() {
    const PAGES: &str = "pages.dat";
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let plain = plain(&database).await;
    let [first, second] = [1, 2].map(|store_no| key_in(&database, store_no, 1));
    let bytes = vec![7; 100_000];
    let changes = set(&plain, &second, bytes.clone());
    database.commit(changes).await.unwrap();
    let upload = plain.upload(&second, &bytes[..], None).await.unwrap();
    let mut pages = disks[1].read(PAGES);
    // The first slot is the header.
    for block in pages.chunks_mut(4096).skip(16) {
        block[100] ^= 1;
    }
    disks[1].overwrite(PAGES, &pages);

    let mut stream = plain.get_stream(&second).await.unwrap().unwrap();
    let errors = [
        plain.get(&second).await.unwrap_err(),
        stream.read_u8().await.unwrap_err().into(),
        // It cannot go on after that.
        stream.read_u8().await.unwrap_err().into(),
        // This one is for the other store, so the value has to be copied.
        database
            .commit(uploaded(&plain, &first, upload))
            .await
            .unwrap_err(),
    ];
    let files = errors.map(|error| match error {
        Error::Damaged { file, .. } => file,
        error => panic!("{error}"),
    });
    assert_eq!(files, ["store 2/pages.dat"; 4]);
    database.close().await;
}
