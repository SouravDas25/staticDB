//! Tests on a real disk, using only what programs can use.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// Not a test of its own. `kill_while_writing` starts it as another program, which
/// commits without end and prints the number of each confirmed commit.
#[tokio::test]
#[ignore = "started by kill_while_writing"]
async fn endless_writer() {
    let Some(folder) = std::env::var_os("STATICDB_TEST_FOLDER") else {
        return;
    };
    let store = Store::open(folder).await.unwrap();
    let mut out = std::io::stdout().lock();
    writeln!(out, "\nready").unwrap();
    for round in 0..=u64::MAX {
        let mut changes = Changes::new();
        for key in ["{pair}a", "{pair}b"] {
            changes
                .set(key, round.to_le_bytes(), DataType::Block)
                .unwrap();
        }
        let filler = vec![7; usize::try_from(round % 50).unwrap() * 1000];
        changes.set("filler", filler, DataType::Block).unwrap();
        store.commit(changes).await.unwrap();
        writeln!(out, "saved {round}").unwrap();
    }
}

/// Kills a real program in the middle of its commits, again and again.
#[tokio::test]
async fn kill_while_writing() {
    let folder = folder("kill");
    for attempt in 0..15 {
        let mut program = Command::new(std::env::current_exe().unwrap())
            .args(["endless_writer", "--exact", "--ignored", "--nocapture"])
            .env("STATICDB_TEST_FOLDER", &folder)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(program.stdout.take().unwrap()).lines();
        let mut confirmed = None;
        let wanted = 5 + attempt * 7;
        for line in lines.by_ref().map(Result::unwrap) {
            confirmed = line
                .strip_prefix("saved ")
                .map(|round| round.parse::<u64>().unwrap());
            if confirmed >= Some(wanted) {
                break;
            }
        }
        program.kill().unwrap();
        program.wait().unwrap();
        // It may have confirmed more before it was gone.
        for line in lines.map(Result::unwrap) {
            if let Some(round) = line.strip_prefix("saved ").and_then(|n| n.parse().ok()) {
                confirmed = Some(round);
            }
        }
        let confirmed = confirmed.expect("the program confirmed something");

        let store = Store::open(&folder).await.unwrap();
        let mut rounds = Vec::new();
        for key in ["{pair}a", "{pair}b"] {
            let object = store.get(key).await.unwrap().unwrap();
            rounds.push(u64::from_le_bytes(object.bytes[..].try_into().unwrap()));
        }
        // Both keys are from the same commit. It is the last confirmed one or the next.
        assert_eq!(rounds[0], rounds[1]);
        assert!(
            (confirmed..=confirmed + 1).contains(&rounds[0]),
            "{rounds:?}"
        );
        store.close().await;
    }
}
