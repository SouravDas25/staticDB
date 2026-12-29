//! Collections that are deleted while many tasks use others.

use std::collections::BTreeSet;

use super::*;
use crate::store::testing::everything;
use staticdb_types::{ClearingNo, split_key};

/// The collection of a key whose group is followed by something like `7/x`.
fn collection_of(key: &[u8]) -> u64 {
    let rest = str::from_utf8(split_key(key).unwrap().1).unwrap();
    rest.split_once('/').unwrap().0.parse().unwrap()
}

/// Everything that is older than this is not needed.
fn from(collection: u64) -> IsNeeded {
    Arc::new(move |key| collection_of(key) >= collection)
}

fn unneeded(shared: &Shared, first: u64) -> usize {
    let all = everything(shared).into_iter();
    all.filter(|(key, _)| collection_of(key) < first).count()
}

async fn fill(store: &Store, collections: std::ops::Range<u64>, count: usize) {
    for number in 0..count {
        for collection in collections.clone() {
            let size = if number % 50 == 0 { 100_000 } else { 1000 };
            let key = in_group(number.to_string(), format!("{collection}/x"));
            store.commit(set(&key, vec![1; size])).await.unwrap();
        }
    }
}

/// Nobody commits or reads anything. The store still finishes, and does nothing after that.
#[tokio::test]
async fn an_idle_store_clears_everything_out() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    fill(&store, 0..4, 300).await;
    assert_eq!(store.status().large_values, 4 * 6);
    assert_eq!(store.store.cleared(), ClearingNo(0));
    for number in 1..=3 {
        store.store.clear_out(ClearingNo(number), from(number));
        let is_done = || store.store.cleared() == ClearingNo(number);
        wait_for("everything is cleared", is_done).await;
        assert_eq!(unneeded(&store.shared, number), 0);
        let left = 4 - usize::try_from(number).unwrap();
        assert_eq!(store.status().large_values, left * 6);
        wait_for("nothing to do", || store.shared.is_idle()).await;
        let steps = disk.steps();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(disk.steps(), steps);
    }
    // A lower number than before changes nothing.
    store.store.clear_out(ClearingNo(2), from(9));
    for number in [1, 299] {
        let found = store
            .get(&in_group(number.to_string(), "3/x"))
            .await
            .unwrap();
        assert_eq!(found.unwrap().len(), 1000);
    }
    assert_eq!(store.store.cleared(), ClearingNo(3));
    store.close().await;
}

/// Less than a tenth of each table is not needed. Large values are free all the same, and the rest
/// goes when somebody wants everything to be merged.
#[tokio::test]
async fn a_little_goes_with_the_next_merge() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    fill(&store, 1..4, 300).await;
    for number in 0..6 {
        let key = in_group(number.to_string(), "0/x");
        let size = if number < 3 { 100_000 } else { 10 };
        store.commit(set(&key, vec![1; size])).await.unwrap();
    }
    store.compact().await.unwrap();
    store.store.clear_out(ClearingNo(1), from(1));
    wait_for("free room", || store.status().large_values == 18).await;
    wait_for("nothing to do", || store.shared.is_idle()).await;
    assert_eq!(store.store.cleared(), ClearingNo(0));
    assert_eq!(unneeded(&store.shared, 1), 6);
    store.compact().await.unwrap();
    assert_eq!(store.store.cleared(), ClearingNo(1));
    assert_eq!(unneeded(&store.shared, 1), 0);
    store.close().await;
}

/// The store is closed while a table is read. That does not take long, and the next opening goes on.
#[tokio::test]
async fn closing_ends_a_pass_and_opening_goes_on() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    fill(&store, 0..2, 1000).await;
    store.compact().await.unwrap();
    let count = store.shared.saved_objects();
    let asked = Arc::new(AtomicU64::new(0));
    let slow = {
        let asked = Arc::clone(&asked);
        move |key: &[u8]| {
            thread::sleep(Duration::from_millis(20));
            asked.fetch_add(1, Ordering::Relaxed);
            collection_of(key) >= 1
        }
    };
    // One table alone would take this long at least, and more on a slow computer.
    let whole = Duration::from_millis(20) * count;
    assert!(whole > Duration::from_secs(2));
    store.store.clear_out(ClearingNo(1), Arc::new(slow));
    wait_for("a few questions", || asked.load(Ordering::Relaxed) > 5).await;
    let start = Instant::now();
    store.close().await;
    assert!(start.elapsed() < whole / 2);
    assert!(asked.load(Ordering::Relaxed) < u64::from(count) / 2);

    let opening = Arc::new(disk.after_kill());
    let (store, recovery) = store::Store::open_with(opening, SMALL, None, |opening| {
        opening.clearing(ClearingNo(1), from(1))
    })
    .unwrap();
    let store = super::super::Store::start(store, recovery).unwrap();
    wait_for("the end", || store.cleared() == ClearingNo(1)).await;
    assert_eq!(unneeded(store.shared(), 1), 0);
    assert_eq!(store.shared().unknown_slots(), 0);
    store.close();
    store.closed().await;
}

/// After reading a table, the thread rests as long as that took. If somebody needs it, it goes on at
/// once.
#[tokio::test]
async fn a_rest_ends_when_there_is_something_to_do() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    for number in 0..50 {
        let key = in_group(number.to_string(), "1/x");
        store.commit(set(&key, vec![1; 100])).await.unwrap();
    }
    store.compact().await.unwrap();
    assert_eq!(store.shared.saved_objects(), 50);
    let asked = Arc::new(AtomicU64::new(0));
    let slow = {
        let asked = Arc::clone(&asked);
        move |_: &[u8]| {
            thread::sleep(Duration::from_millis(40));
            asked.fetch_add(1, Ordering::Relaxed);
            true
        }
    };
    let start = Instant::now();
    store.store.clear_out(ClearingNo(1), Arc::new(slow));
    wait_for("the last question", || asked.load(Ordering::Relaxed) == 50).await;
    wait_for("the mark", || store.store.cleared() == ClearingNo(1)).await;
    let rest = start.elapsed();
    let start = Instant::now();
    store
        .commit(set(&in_group("1", "1/x"), vec![2; 100]))
        .await
        .unwrap();
    store.compact().await.unwrap();
    assert!(start.elapsed() < rest / 2);
    store.close().await;
}

/// Which collection is in use. Whoever commits to it holds on to it until the commit has ended.
type Current = tokio::sync::RwLock<u64>;

/// Saves something in the current collection, and reads it back. Gives how often it did that.
async fn use_collections(
    store: Arc<Store>,
    current: Arc<Current>,
    is_done: Arc<std::sync::atomic::AtomicBool>,
    task: u64,
) -> usize {
    let mut random = Random(task);
    let mut count = 0;
    while !is_done.load(Ordering::Relaxed) {
        {
            let collection = current.read().await;
            let name = format!("{}/{task}-{}", *collection, count % 7);
            let key = in_group(format!("group{}", random.below(6)), name);
            let size = [1, 100, 1000, 9000][random.below(4)];
            let bytes = random.bytes(size);
            store.commit(set(&key, bytes.clone())).await.unwrap();
            let found = store.get(&key).await.unwrap();
            assert_eq!(found.unwrap()[..], bytes[..]);
            if random.chance(30) {
                let mut changes = Changes::new();
                changes.delete(&key).unwrap();
                store.commit(changes).await.unwrap();
            }
            count += 1;
        }
        tokio::time::sleep(Duration::from_micros(500)).await;
    }
    count
}

/// Tasks use one collection after another, while tables are saved and merged all the time. As soon as
/// the store says that nothing is left of a collection, nothing of it may ever turn up again.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn collections_go_while_others_are_used() {
    let mut saved = 0;
    let mut forgotten = 0;
    for seed in 0..4 {
        let disk = FakeDisk::new(seed);
        let settings = Settings {
            memory_table: 5000,
            ..with_cache(crate::store::testing::SMALL, seed)
        };
        let store = Arc::new(start(&disk, settings).await.unwrap());
        let current = Arc::new(Current::new(0));
        let is_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tasks = (0..16).map(|task| {
            let (store, current) = (Arc::clone(&store), Arc::clone(&current));
            tokio::spawn(use_collections(store, current, Arc::clone(&is_done), task))
        });
        let tasks: Vec<_> = tasks.collect();
        let mut cleared = 0;
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_millis(700) {
            // This waits for all commits that have begun.
            let first = {
                let mut current = current.write().await;
                *current += 1;
                *current
            };
            store.store.clear_out(ClearingNo(first), from(first));
            let begin = Instant::now();
            while cleared < first && begin.elapsed() < Duration::from_millis(200) {
                tokio::time::sleep(Duration::from_millis(1)).await;
                cleared = cleared.max(store.store.cleared().0);
                let shared = Arc::clone(&store.shared);
                let left = tokio::task::spawn_blocking(move || unneeded(&shared, cleared));
                assert_eq!(left.await.unwrap(), 0, "something of {cleared} is back");
            }
        }
        forgotten += cleared;
        is_done.store(true, Ordering::Relaxed);
        for task in tasks {
            saved += task.await.unwrap();
        }

        // Without anything else to do, it finishes. A little can be left in old tables.
        let last = *current.read().await;
        store.compact().await.unwrap();
        let is_cleared = || store.store.cleared() == ClearingNo(last);
        wait_for("everything is cleared", is_cleared).await;
        assert_eq!(unneeded(&store.shared, last), 0);
        wait_for("free slots", || store.shared.unknown_slots() == 0).await;
        let objects = |shared: &Shared| {
            let all = everything(shared).into_iter();
            all.map(|(key, _)| key).collect::<BTreeSet<_>>()
        };
        let before = objects(&store.shared);
        Arc::into_inner(store).unwrap().close().await;
        let disk = Arc::new(disk.after_power_cut(seed));
        let (store, _) = store::Store::open_with(disk, settings, None, |opening| {
            opening.clearing(ClearingNo(last), from(last))
        })
        .unwrap();
        assert_eq!(store.shared().cleared(), ClearingNo(last));
        assert_eq!(objects(store.shared()), before);
    }
    println!("{saved} saves, {forgotten} collections forgotten early");
    assert!(saved > 1000 && forgotten > 20);
}
