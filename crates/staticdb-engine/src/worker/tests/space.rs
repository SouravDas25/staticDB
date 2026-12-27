//! What happens when a store or its disk gets full.

use super::*;

/// Kept free for the WAL and the manifest, and for merging.
const LOGS: u64 = 700 << 10;
const MERGING: u64 = 3 << 20;
const LIMIT: u64 = 16 << 20;

fn start_with_limit(disk: &FakeDisk, limit: u64) -> impl Future<Output = Result<Store, Error>> {
    let settings = Settings {
        reserve: Reserve {
            logs: LOGS,
            merging: MERGING,
            smallest_limit: 5 << 20,
        },
        merging: Limits {
            // A slot has 16 blocks, so in smaller tables more of it would be empty.
            table: 80,
            step: 240,
            ..SMALL.merging
        },
        ..SMALL
    };
    let options = Options {
        limit: Some(limit),
        ..Options::default()
    };
    let disk = disk.clone();
    Store::start(move || Ok(disk), settings, options)
}

fn delete(key: &str) -> Changes {
    let mut changes = Changes::new();
    changes.delete(key).unwrap();
    changes
}

/// Every fifth value is a large one.
fn value(number: u32) -> Vec<u8> {
    let size = if number.is_multiple_of(5) {
        90_000
    } else {
        9000
    };
    vec![number.to_le_bytes()[0]; size]
}

/// Commits until the store is full, and gives the number of the first value that was refused.
async fn fill(store: &Store, disk: &FakeDisk, limit: u64, mut number: u32) -> u32 {
    loop {
        let changes = set(&format!("key{number}"), value(number));
        if !fits(store, changes).await {
            return number;
        }
        assert!(disk.used() as u64 <= limit, "{} bytes", disk.used());
        number += 1;
        assert!(number < 5000);
    }
}

/// Commits this, or gives `false` if there is no room for it. It tries again as long as
/// merging still changes how much is used.
async fn fits(store: &Store, changes: Changes) -> bool {
    let mut used_before = None;
    loop {
        match store.commit(changes.clone()).await {
            Ok(_) => return true,
            Err(Error::StoreFull(_)) => {}
            Err(error) => panic!("{error}"),
        }
        wait_for("nothing to do", || store.shared.is_idle()).await;
        let used = Some(store.status().used);
        if used == used_before {
            return false;
        }
        used_before = used;
    }
}

#[tokio::test]
async fn a_full_store_can_be_emptied_and_used_again() {
    let mut disk = FakeDisk::new(1);
    let mut store = start_with_limit(&disk, LIMIT).await.unwrap();
    assert_eq!(store.status().fill, Fill::Normal);
    let mut first = 0;
    let mut counts = Vec::new();
    for round in 0..6 {
        let end = fill(&store, &disk, LIMIT, first).await;
        counts.push(end - first);
        let status = store.status();
        // Space can be free again by now, because merging goes on.
        assert!(
            status.used > LIMIT / 2 && status.limit == LIMIT,
            "{status:?}"
        );
        assert!(status.refused > 0);
        for number in first..end {
            let object = store.get(&format!("key{number}")).await.unwrap().unwrap();
            assert!(object.bytes[..] == value(number));
        }

        // A crash changes nothing about that.
        if round % 2 == 1 {
            store.close().await;
            disk = disk.after_power_cut(round);
            store = start_with_limit(&disk, LIMIT).await.unwrap();
            assert!(disk.used() as u64 <= LIMIT);
        }
        for number in first..end {
            store.commit(delete(&format!("key{number}"))).await.unwrap();
            assert!(disk.used() as u64 <= LIMIT);
        }
        wait_for("room for new values", || store.status().fill != Fill::Full).await;
        first = end;
    }
    // Each round has room for about as much.
    let (least, most) = (counts.iter().min().unwrap(), counts.iter().max().unwrap());
    assert!(*least > 200 && *most < least * 3 / 2, "{counts:?}");
    store.close().await;
}

/// A few small deletes have to make room too, although they fit in the memory table and
/// would not be worth merging otherwise.
#[tokio::test]
async fn small_deletes_make_room() {
    let disk = FakeDisk::new(1);
    let store = start_with_limit(&disk, LIMIT).await.unwrap();
    let key = |number: u32| format!("small{number}");
    let mut count = 0;
    let mut first = 0;
    let mut most = 0;
    for round in 0..8 {
        while fits(&store, set(&key(count), vec![1; 9000])).await {
            count += 1;
        }
        let filled = count - first;
        // All of the deleted space can be used again. It just takes a few steps.
        most = most.max(filled);
        assert!(filled > 900 && filled > most / 10 * 9, "{round}: {filled}");
        assert_eq!(store.status().fill, Fill::Full);
        // One in ten.
        for _ in 0..filled / 10 {
            store.commit(delete(&key(first))).await.unwrap();
            first += 1;
        }
        wait_for("room", || store.status().fill != Fill::Full).await;
    }
    for number in 0..count {
        let object = store.get(&key(number)).await.unwrap();
        assert_eq!(object.is_some(), number >= first);
    }
    store.close().await;
}

#[tokio::test]
async fn large_values_free_their_space_at_once() {
    let disk = FakeDisk::new(1);
    let store = start_with_limit(&disk, LIMIT).await.unwrap();
    let bytes = vec![7; 1_000_000];
    let mut count = 0;
    let error = loop {
        match store.upload(&bytes[..], Some(1_000_000)).await {
            Ok(value) => {
                let mut changes = Changes::new();
                let key = format!("large{count}");
                changes.set_uploaded(&key, value, DataType::Block).unwrap();
                store.commit(changes).await.unwrap();
                count += 1;
            }
            Err(error) => break error,
        }
    };
    assert!(matches!(error, Error::StoreFull(_)), "{error}");
    assert!((8..=13).contains(&count), "{count}");
    // Without a known size, it is noticed while the value arrives.
    let result = store.upload(&bytes[..], None).await;
    assert!(matches!(result, Err(Error::StoreFull(_))));
    // It would fit on the disk, but it is refused before anything is read.
    let result = store.upload(tokio::io::empty(), Some(4_000_000)).await;
    assert!(matches!(result, Err(Error::StoreFull(_))));
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;

    let used = store.status().used;
    store.commit(delete("large3")).await.unwrap();
    assert!(store.status().used < used - 900_000);
    assert!(store.upload(&bytes[..], Some(1_000_000)).await.is_ok());

    // The page file gets shorter again once most of it is free.
    let size = disk.read("pages.dat").len();
    for number in 0..count {
        store
            .commit(delete(&format!("large{number}")))
            .await
            .unwrap();
    }
    wait_for("a shorter file", || disk.read("pages.dat").len() < size / 4).await;
    store.close().await;
}

#[tokio::test]
async fn the_limit_can_be_changed() {
    let disk = FakeDisk::new(1);
    let error = start_with_limit(&disk, 4 << 20).await.err().unwrap();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    let store = start_with_limit(&disk, LIMIT).await.unwrap();
    let end = fill(&store, &disk, LIMIT, 0).await;
    store.set_limit(2 * LIMIT).unwrap();
    let more = fill(&store, &disk, 2 * LIMIT, end).await;
    assert!(more > end * 3 / 2, "{end} {more}");

    // It is far over this limit now, so only deleting works.
    store.set_limit(LIMIT).unwrap();
    assert_eq!(store.status().fill, Fill::Full);
    assert_eq!(store.status().free, 0);
    let refused = store.commit(set("one more", vec![1])).await;
    assert!(matches!(refused, Err(Error::StoreFull(_))));
    for number in 0..more {
        store.commit(delete(&format!("key{number}"))).await.unwrap();
    }
    wait_for("room", || store.status().fill != Fill::Full).await;
    store.commit(set("one more", vec![1])).await.unwrap();
    assert!(store.set_limit(100).is_err());
    store.close().await;
}

/// Other programs take the space that the store was going to use.
#[tokio::test]
async fn a_disk_filled_by_others_loses_nothing() {
    let disk = FakeDisk::new(1);
    let mut store = start_with_limit(&disk, 10 * LIMIT).await.unwrap();
    let mut saved = 0;
    for round in 0..4 {
        let more = 200;
        for _ in 0..more {
            store
                .commit(set(&format!("key{saved}"), value(saved)))
                .await
                .unwrap();
            saved += 1;
        }
        // This much is left.
        disk.set_capacity(disk.used() + round * 100_000);
        let mut refused = 0;
        while refused < 3 {
            match store
                .commit(set(&format!("key{saved}"), value(saved)))
                .await
            {
                Ok(_) => saved += 1,
                Err(Error::StoreFull(_) | Error::NotSaved(_)) => refused += 1,
                Err(error) => panic!("{error}"),
            }
        }
        if round == 2 {
            store.close().await;
            store = start_with_limit(&disk.after_kill(), 10 * LIMIT)
                .await
                .unwrap();
            for number in 0..saved {
                assert!(store.get(&format!("key{number}")).await.unwrap().is_some());
            }
            store.close().await;
            store = start_with_limit(&disk, 10 * LIMIT).await.unwrap();
        }
        // The other program is done. The store notices when it looks the next time.
        disk.set_capacity(usize::MAX / 2);
        store.compact().await.unwrap();
        for number in 0..saved {
            let object = store.get(&format!("key{number}")).await.unwrap().unwrap();
            assert!(object.bytes[..] == value(number));
        }
    }
    assert!(!store.status().is_stopped);
    store.close().await;
}

/// New commits must not keep `compact` from ending. What it promises is only about the
/// commits before it.
#[tokio::test(flavor = "multi_thread")]
async fn compacting_ends_while_commits_go_on() {
    let disk = FakeDisk::new(1);
    let store = Arc::new(start(&disk, SMALL).await.unwrap());
    let key = |number: usize| format!("key{number}");
    for number in 0..6000 {
        store
            .commit(set(&key(number), vec![1; 5000]))
            .await
            .unwrap();
    }
    for number in 0..1000 {
        store.commit(delete(&key(number))).await.unwrap();
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = tokio::spawn({
        let (store, stop) = (Arc::clone(&store), Arc::clone(&stop));
        async move {
            let mut random = Random(1);
            let mut count = 0;
            while !stop.load(Ordering::Relaxed) {
                let number = 1000 + random.below(5000);
                store
                    .commit(set(&key(number), vec![2; 5000]))
                    .await
                    .unwrap();
                count += 1;
            }
            count
        }
    });
    for _ in 0..3 {
        let compact = tokio::time::timeout(Duration::from_secs(20), store.compact());
        compact.await.expect("it ends").unwrap();
    }
    // The same if others keep asking for it as well.
    let others = tokio::spawn({
        let (store, stop) = (Arc::clone(&store), Arc::clone(&stop));
        async move {
            let mut calls = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let store = Arc::clone(&store);
                calls.push(tokio::spawn(async move { store.compact().await }));
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            calls
        }
    });
    for _ in 0..3 {
        let compact = tokio::time::timeout(Duration::from_secs(20), store.compact());
        compact.await.expect("it ends").unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    assert!(writer.await.unwrap() > 10);
    for call in others.await.unwrap() {
        call.await.unwrap().unwrap();
    }
    // The deletes were before it, so nothing is left of those keys.
    store.compact().await.unwrap();
    assert_eq!(store.shared.saved_objects(), 5000);
    Arc::into_inner(store).unwrap().close().await;
}

#[tokio::test]
async fn compacting_leaves_only_what_is_needed() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    // Nothing to do yet.
    store.compact().await.unwrap();
    for round in 0..3 {
        for number in 0..200 {
            let bytes = vec![round; 5000];
            store
                .commit(set(&format!("key{number}"), bytes))
                .await
                .unwrap();
        }
    }
    for number in 0..150 {
        store.commit(delete(&format!("key{number}"))).await.unwrap();
    }
    store.compact().await.unwrap();
    assert_eq!(store.shared.saved_objects(), 50);
    // Each of the last tables takes at least one slot.
    let status = store.status();
    assert!((250_000..1_500_000).contains(&status.used), "{status:?}");
    assert_eq!(status.unmerged_tables, 0);
    assert!(status.saves > 700 && status.save_time > Duration::ZERO);
    for number in 0..200 {
        let object = store.get(&format!("key{number}")).await.unwrap();
        assert_eq!(object.is_some(), number >= 150);
    }

    // If it cannot be done, whoever waits is told.
    store.commit(set("key", vec![1; 100])).await.unwrap();
    disk.plan(Fault::Broken(1));
    assert!(store.compact().await.is_err());
    store.close().await;
}
