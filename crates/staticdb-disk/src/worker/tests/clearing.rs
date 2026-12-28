//! Collections that are deleted while many tasks use others.

use std::collections::BTreeMap;

use super::moves::{GROUPS, STORES, Stores, busy, create_all};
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
        assert_eq!(found.unwrap().bytes.len(), 1000);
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
    // One table alone would take more than two seconds.
    store.store.clear_out(ClearingNo(1), Arc::new(slow));
    wait_for("a few questions", || asked.load(Ordering::Relaxed) > 5).await;
    let start = Instant::now();
    store.close().await;
    assert!(start.elapsed() < Duration::from_secs(1));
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
    let closed = store.close();
    drop(store);
    let _ = closed.unwrap().await;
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
    store.store.clear_out(ClearingNo(1), Arc::new(slow));
    wait_for("the last question", || asked.load(Ordering::Relaxed) == 50).await;
    wait_for("the mark", || store.store.cleared() == ClearingNo(1)).await;
    let start = Instant::now();
    store
        .commit(set(&in_group("1", "1/x"), vec![2; 100]))
        .await
        .unwrap();
    store.compact().await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    store.close().await;
}

/// Which collection is in use. Whoever commits to it holds on to it until the commit has ended.
type Current = tokio::sync::RwLock<u64>;

/// Saves something in the current collection, and reads it back. Gives how often it did that.
async fn use_collections(
    stores: Arc<Stores>,
    current: Arc<Current>,
    is_done: Arc<std::sync::atomic::AtomicBool>,
    task: u64,
) -> usize {
    let mut random = Random(task);
    let buffers = BufferPool::new(1 << 20, 9000, 9000);
    let mut count = 0;
    while !is_done.load(Ordering::Relaxed) {
        {
            let collection = current.read().await;
            let group = random.below(GROUPS);
            let name = format!("{}/{task}-{}", *collection, count % 7);
            let key = in_group(format!("group{group}"), name);
            let size = [1, 100, 1000, 9000][random.below(4)];
            let bytes = random.bytes(size);
            loop {
                let mut changes = set(&key, bytes.clone());
                let table = stores.table();
                let store = &stores.stores[table[group]];
                store.prepare(&mut changes, &[], &buffers).await.unwrap();
                match store.save_if(changes, Checks::new()).await {
                    Ok(_) => break,
                    // It is moving.
                    Err(Error::Invalid(_)) => tokio::task::yield_now().await,
                    Err(error) => panic!("{error}"),
                }
            }
            let table = stores.table();
            let found = stores.stores[table[group]].get(&key).await;
            assert_eq!(here(found.unwrap()).unwrap().bytes[..], bytes[..]);
            if random.chance(30) {
                let mut changes = Changes::new();
                changes.delete(&key).unwrap();
                // If it is moving, the object stays.
                let store = &stores.stores[table[group]];
                match store.save_if(changes, Checks::new()).await {
                    Ok(_) | Err(Error::Invalid(_)) => {}
                    Err(error) => panic!("{error}"),
                }
            }
            count += 1;
        }
        tokio::time::sleep(Duration::from_micros(500)).await;
    }
    count
}

/// Tasks use one collection after another, while their partitions move between three stores. As soon as
/// all stores say that nothing is left of a collection, nothing of it may ever turn up again, not even
/// in a copy that was on its way.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn collections_go_while_partitions_move() {
    let [mut saved, mut moved] = [0_usize; 2];
    let mut forgotten = 0;
    for seed in 0..4 {
        let disks = create_all(seed);
        let stores = Arc::new(Stores::start(&disks, busy(seed)).await);
        let current = Arc::new(Current::new(0));
        let is_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tasks = (0..16).map(|task| {
            let (stores, current) = (Arc::clone(&stores), Arc::clone(&current));
            tokio::spawn(use_collections(stores, current, Arc::clone(&is_done), task))
        });
        let tasks: Vec<_> = tasks.collect();
        let clearer = {
            let (stores, current) = (Arc::clone(&stores), Arc::clone(&current));
            let is_done = Arc::clone(&is_done);
            tokio::spawn(async move {
                let mut forgotten = 0;
                while !is_done.load(Ordering::Relaxed) {
                    // This waits for all commits that have begun.
                    let first = {
                        let mut current = current.write().await;
                        *current += 1;
                        *current
                    };
                    for store in &stores.stores {
                        store.clear_out(ClearingNo(first), from(first));
                    }
                    let start = Instant::now();
                    while forgotten < first && start.elapsed() < Duration::from_millis(200) {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        let cleared = stores.stores.iter().map(super::super::Store::cleared);
                        forgotten = forgotten.max(cleared.min().unwrap().0);
                        let stores = Arc::clone(&stores);
                        let left = tokio::task::spawn_blocking(move || {
                            let shared = stores.stores.iter().map(super::super::Store::shared);
                            shared.map(|shared| unneeded(shared, forgotten)).sum()
                        });
                        let left: usize = left.await.unwrap();
                        assert_eq!(left, 0, "something of {forgotten} is back");
                    }
                }
                forgotten
            })
        };
        moved += stores
            .move_around(1, seed, 30, Duration::from_secs(5))
            .await;
        is_done.store(true, Ordering::Relaxed);
        for task in tasks {
            saved += task.await.unwrap();
        }
        forgotten += clearer.await.unwrap();

        // Without anything else to do, all of them finish. A little can be left in old tables.
        let last = *current.read().await;
        for store in &stores.stores {
            store.compact().await.unwrap().unwrap();
            let is_done = || store.cleared() == ClearingNo(last);
            wait_for("everything is cleared", is_done).await;
            assert_eq!(unneeded(store.shared(), last), 0);
            wait_for("free slots", || store.shared().unknown_slots() == 0).await;
        }
        let objects = |stores: &Stores| {
            let shared = stores.stores.iter().map(super::super::Store::shared);
            let all = shared.flat_map(|shared| everything(shared));
            let mut counts: BTreeMap<_, usize> = BTreeMap::new();
            all.for_each(|(key, _)| *counts.entry(key).or_default() += 1);
            counts
        };
        let before = objects(&stores);
        Arc::into_inner(stores).unwrap().close().await;
        let disks: Vec<_> = disks
            .iter()
            .map(|disk| disk.after_power_cut(seed))
            .collect();
        let stores = Stores::start_with(&disks, busy(seed), |opening| {
            opening.clearing(ClearingNo(last), from(last))
        })
        .await;
        for store in &stores.stores {
            assert_eq!(store.cleared(), ClearingNo(last));
        }
        assert_eq!(objects(&stores), before);
        assert_eq!(stores.stores.len(), STORES);
        stores.close().await;
    }
    println!("{saved} saves, {moved} moves, {forgotten} collections forgotten early");
    assert!(saved > 1000 && moved > 60 && forgotten > 20);
}
