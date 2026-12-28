//! Reading objects together with their versions.

use tokio::time::timeout;

use super::streams::{PART, put, read_all};
use super::*;
use staticdb_types::Version;

/// The object of this key and its version. A stream has to say the same.
async fn read(store: &Store, key: &str) -> Option<(Vec<u8>, Version)> {
    let found = store.store.get_with_version(key.as_bytes()).await;
    let found = here(found.unwrap()).map(|(object, version)| (object.bytes.to_vec(), version));
    let stream = store
        .store
        .get_stream_with_version(key.as_bytes(), &store.buffers);
    let stream = match here(stream.await.unwrap()) {
        Some((stream, version)) => Some((read_all(stream).await.unwrap(), version)),
        None => None,
    };
    assert!(found == stream);
    found
}

/// Small and large values, deleted ones, and those that never were there, from memory, from the
/// disk and after a restart.
#[tokio::test]
async fn every_read_can_give_the_version() {
    for seed in 0..3 {
        let settings = with_cache(SMALL, seed);
        let mut disk = FakeDisk::new(seed);
        let mut store = start(&disk, settings).await.unwrap();
        let (small, large) = (vec![1; 100], vec![2; 3 * PART]);
        store.commit(set("small", small.clone())).await.unwrap();
        put(&store, "large", &large).await;
        store.commit(set("gone", small.clone())).await.unwrap();
        let mut delete = Changes::new();
        delete.delete("gone").unwrap();
        store.commit(delete).await.unwrap();
        store.commit(set("both", small.clone())).await.unwrap();
        store.commit(set("both", large.clone())).await.unwrap();
        for step in 0..3 {
            for _ in 0..2 {
                let found =
                    |bytes: &[u8], commit| Some((bytes.to_vec(), Version(CommitNo(commit))));
                assert_eq!(read(&store, "small").await, found(&small, 1));
                assert!(read(&store, "large").await == found(&large, 2));
                assert_eq!(read(&store, "gone").await, None);
                assert_eq!(read(&store, "never").await, None);
                assert!(read(&store, "both").await == found(&large, 6));
            }
            if step == 0 {
                store.compact().await.unwrap();
            } else {
                store.close().await;
                disk = disk.after_power_cut(seed);
                store = start(&disk, settings).await.unwrap();
            }
        }
        store.close().await;
    }
}

/// A stream may have to wait for buffers. If its value is replaced meanwhile, it gives the new one,
/// with the version of that one.
#[tokio::test]
async fn a_stream_that_waited_gives_the_new_version() {
    let disk = FakeDisk::new(1);
    let options = Options {
        stream_memory: 2 * PART,
        ..Options::default()
    };
    let store = Store::start(move || Ok(disk), SMALL, options)
        .await
        .unwrap();
    let (old, new) = (vec![1; 2 * PART], vec![2; 2 * PART]);
    store.commit(set("key", old)).await.unwrap();
    let taken = store.buffers.take_pair().await;
    let mut stream = Box::pin(store.store.get_stream_with_version(b"key", &store.buffers));
    let waits = timeout(Duration::from_millis(50), &mut stream).await;
    assert!(waits.is_err(), "it has no buffers");
    store.commit(set("key", new.clone())).await.unwrap();
    drop(taken);
    let (stream, version) = here(stream.await.unwrap()).unwrap();
    assert!(read_all(stream).await.unwrap() == new);
    assert_eq!(version, Version(CommitNo(2)));
    store.close().await;
}
