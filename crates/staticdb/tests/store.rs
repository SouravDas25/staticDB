//! Tests on a real disk, using only what programs can use.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use staticdb::{Changes, DataType, Error, Store};

/// An empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

fn set(key: &str, value: &[u8]) -> Changes {
    let mut changes = Changes::new();
    changes.set(key, value, DataType::Block).unwrap();
    changes
}

#[tokio::test]
async fn data_is_still_there_after_opening_again() {
    let folder = folder("again").join("made").join("by the store");
    let png = DataType::label("image/png").unwrap();

    let store = Store::open(&folder).await.unwrap();
    assert_eq!(store.get("photo").await.unwrap(), None);
    let mut changes = Changes::new();
    changes.set("photo", *b"\x89PNG", png.clone()).unwrap();
    changes.set("schlüssel", *b"", DataType::Block).unwrap();
    changes.set("old", *b"data", DataType::Block).unwrap();
    assert_eq!(store.commit(changes).await.unwrap().get(), 1);
    let mut changes = Changes::new();
    changes.delete("old").unwrap();
    assert_eq!(store.commit(changes).await.unwrap().get(), 2);
    // This is not a commit.
    assert_eq!(store.commit(Changes::new()).await.unwrap().get(), 2);
    store.close().await;

    let store = Store::open(&folder).await.unwrap();
    assert_eq!(store.recovery().commits, 2);
    assert_eq!(store.recovery().ignored_bytes, 0);
    let photo = store.get("photo").await.unwrap().unwrap();
    assert_eq!((&photo.bytes[..], photo.data_type), (&b"\x89PNG"[..], png));
    let empty = store.get("schlüssel").await.unwrap().unwrap();
    assert!(empty.bytes.is_empty());
    assert_eq!(store.get("old").await.unwrap(), None);
    assert!(matches!(store.get("").await, Err(Error::Invalid(_))));
    store.close().await;
}

#[tokio::test]
async fn a_store_can_only_be_open_once() {
    let folder = folder("once");
    let store = Store::open(&folder).await.unwrap();
    assert!(matches!(Store::open(&folder).await, Err(Error::Locked)));
    store.commit(set("a", b"1")).await.unwrap();
    store.close().await;

    let store = Store::open(&folder).await.unwrap();
    assert!(store.get("a").await.unwrap().is_some());
    store.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_tasks_can_commit_at_once() {
    let folder = folder("many");
    let store = Arc::new(Store::open(&folder).await.unwrap());
    let tasks: Vec<_> = (0..2000)
        .map(|i| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let key = format!("key{i}");
                let number = store.commit(set(&key, key.as_bytes())).await.unwrap();
                // It is visible as soon as it is confirmed.
                let object = store.get(&key).await.unwrap().unwrap();
                assert_eq!(object.bytes[..], *key.as_bytes());
                number
            })
        })
        .collect();
    let mut numbers = Vec::new();
    for task in tasks {
        numbers.push(task.await.unwrap().get());
    }
    numbers.sort_unstable();
    assert!(numbers.into_iter().eq(1..=2000));
    Arc::into_inner(store).unwrap().close().await;

    let store = Store::open(&folder).await.unwrap();
    assert_eq!(store.recovery().commits, 2000);
    for i in 0..2000 {
        assert!(store.get(&format!("key{i}")).await.unwrap().is_some());
    }
    store.close().await;
}

#[tokio::test]
async fn a_cut_off_commit_is_ignored_on_a_real_disk() {
    let folder = folder("cut");
    let store = Store::open(&folder).await.unwrap();
    store.commit(set("a", b"1")).await.unwrap();
    store.commit(set("b", b"2")).await.unwrap();
    store.close().await;

    let wal = folder.join("wal").join("000001.wal");
    let file = std::fs::OpenOptions::new().write(true).open(wal).unwrap();
    file.set_len(file.metadata().unwrap().len() - 1).unwrap();
    drop(file);

    for expected in ["1", "3", "4"] {
        let store = Store::open(&folder).await.unwrap();
        let recovery = store.recovery();
        assert_eq!(recovery.ignored_bytes > 0, expected == "1");
        assert!(store.get("b").await.unwrap().is_none());
        let next = (expected.parse::<u8>().unwrap() + 2).to_string();
        store.commit(set("a", next.as_bytes())).await.unwrap();
        store.close().await;
    }
}

/// Enough data for several sorted tables, with the sizes that programs get.
#[tokio::test]
async fn data_can_be_larger_than_a_memory_table() {
    const SIZE: usize = 16 << 20;
    let folder = folder("large");
    let value = |number: u8| -> Vec<u8> {
        let numbers = (0..SIZE).map(|at| (at / 1000).to_le_bytes()[0] ^ number);
        numbers.collect()
    };
    let store = Store::open(&folder).await.unwrap();
    for number in 0..25 {
        let mut changes = set(&format!("large{number}"), &value(number));
        for small in 0..1000 {
            let key = format!("small{number}-{small}");
            changes.set(&key, [number; 50], DataType::Block).unwrap();
        }
        store.commit(changes).await.unwrap();
    }
    store.close().await;

    let store = Store::open(&folder).await.unwrap();
    // Most of the commits are in sorted tables by now.
    assert!(store.recovery().commits < 20, "{:?}", store.recovery());
    for number in 0..25 {
        let large = store.get(&format!("large{number}")).await.unwrap().unwrap();
        assert!(large.bytes[..] == value(number), "large{number}");
        for small in (0..1000).step_by(100) {
            let key = format!("small{number}-{small}");
            let object = store.get(&key).await.unwrap().unwrap();
            assert_eq!(object.bytes[..], [number; 50]);
        }
        assert_eq!(store.get(&format!("missing{number}")).await.unwrap(), None);
    }
    store.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}
