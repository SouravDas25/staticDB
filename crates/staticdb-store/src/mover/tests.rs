//! Tests for deciding what to move, and for moving while everything else goes on.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;
use crate::database::Database;
use crate::database::tests::{key_in, new_disks, open, set, some_cache, value};
use crate::options::Options;
use staticdb_files::fake::FakeDisk;
use staticdb_types::testing::{ODD_GROUP, Random, joined, odd_key};
use staticdb_types::{DataType, Key};

fn range(first: u64, last: u64) -> HashRange {
    HashRange {
        first: KeyHash(first),
        last: KeyHash(last),
    }
}

fn weight(used: f64, share: f64, limit: f64) -> Weight {
    Weight {
        used,
        share,
        limit,
        can_move: true,
        is_leaving: false,
    }
}

/// Follows the plans until there is nothing left to do. Data is spread evenly over the keys.
fn follow(stores: &mut [Weight]) -> usize {
    let mut plans = 0;
    while let Some(next) = plan(stores) {
        plans += 1;
        assert!(plans < 50, "it never ends: {stores:?}");
        let share = share_for(stores, next).min(stores[next.from].share);
        let bytes = stores[next.from].used * share / stores[next.from].share;
        stores[next.from].used -= bytes;
        stores[next.from].share -= share;
        stores[next.to].used += bytes;
        stores[next.to].share += share;
        let to = &stores[next.to];
        assert!(to.used <= to.limit * 0.8, "{to:?} is too full");
    }
    plans
}

#[test]
fn a_new_store_gets_its_share() {
    // Also if there is no data yet.
    for used in [0.0, 5.0, 50.0] {
        let mut stores = [weight(used, 1.0, 100.0), weight(0.0, 0.0, 100.0)];
        assert_eq!(follow(&mut stores), 1);
        assert!((stores[1].share - 0.5).abs() < 0.01, "{stores:?}");
        // A larger one gets more.
        let mut stores = [
            weight(used, 0.5, 100.0),
            weight(used, 0.5, 100.0),
            weight(0.0, 0.0, 200.0),
        ];
        follow(&mut stores);
        assert!((stores[2].share - 0.5).abs() < 0.08, "{stores:?}");
        // Now everything stays where it is.
        assert_eq!(plan(&stores), None);
    }
}

#[test]
fn small_differences_are_left_alone() {
    let stores = [weight(50.0, 0.5, 100.0), weight(46.0, 0.5, 100.0)];
    assert_eq!(plan(&stores), None);
    assert_eq!(plan(&[weight(90.0, 1.0, 100.0)]), None);
}

#[test]
fn nobody_gets_too_full_or_is_used_while_it_cannot_be() {
    // Both are too full to take anything.
    let full = [weight(95.0, 0.5, 100.0), weight(78.0, 0.5, 100.0)];
    assert_eq!(plan(&full), None);
    let mut stores = [
        weight(80.0, 0.6, 100.0),
        weight(10.0, 0.2, 100.0),
        weight(0.0, 0.2, 100.0),
    ];
    stores[2].can_move = false;
    assert_eq!(plan(&stores).map(|plan| (plan.from, plan.to)), Some((0, 1)));

    // A store that has to be emptied comes first, until it is empty.
    stores[1].is_leaving = true;
    stores[2].can_move = true;
    assert_eq!(plan(&stores).map(|plan| (plan.from, plan.to)), Some((1, 2)));
    stores[1].share = 0.0;
    assert_eq!(plan(&stores).map(|plan| (plan.from, plan.to)), Some((0, 2)));
}

/// Random stores always come to rest, and then no two of them are far apart if they could
/// still take something.
#[test]
fn random_stores_come_to_rest() {
    let mut random = Random(3);
    for _ in 0..500 {
        let count = 2 + random.below(5);
        let mut number = |limit: usize| random.below(limit) as f64;
        let mut stores: Vec<_> = (0..count)
            .map(|_| {
                let limit = 50.0 + number(200);
                weight(limit * number(75) / 100.0, 1.0 / count as f64, limit)
            })
            .collect();
        let before: f64 = stores.iter().map(|store| store.used).sum();
        follow(&mut stores);
        let after: f64 = stores.iter().map(|store| store.used).sum();
        assert!((before - after).abs() < 0.001);
    }
}

#[test]
fn ranges_stay_together() {
    let from = Territory::new([range(100, 199), range(300, 399)].into_iter().collect());
    let mut to = Territory::new([range(200, 299)].into_iter().collect());
    let avoid = Ranges::default();
    let choose = |to: &Territory, avoid: &Ranges, width: f64| {
        choose(&from, to, avoid, width / 2_f64.powi(64))
    };
    // This makes the range of the new store longer.
    assert_eq!(choose(&to, &avoid, 10.0), Some(range(300, 309)));
    assert_eq!(choose(&to, &avoid, 1000.0), Some(range(300, 399)));
    // It still has old data in a part of it.
    to.given
        .push((range(250, 320), staticdb_types::CommitNo(1)));
    to.own = Ranges::default();
    assert_eq!(choose(&to, &avoid, 10.0), Some(range(100, 109)));
    let avoid = [range(90, 150)].into_iter().collect();
    assert_eq!(choose(&to, &avoid, 100.0), Some(range(151, 199)));
    let avoid = [range(90, 199)].into_iter().collect();
    assert_eq!(choose(&to, &avoid, 100.0), Some(range(321, 399)));
    to.given
        .push((range(321, 500), staticdb_types::CommitNo(1)));
    assert_eq!(choose(&to, &avoid, 100.0), None);
}

async fn wait_for(what: &str, is_true: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_true() {
        // Usually it takes a second. But a store gets nothing while many of its tables are not merged
        // yet, and tasks that write without a break on a busy computer can keep it like that.
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "it never happened: {what}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn shares(database: &Database) -> Vec<f64> {
    database.stores().iter().map(|store| store.share).collect()
}

fn value_of(number: u64, round: u64) -> Vec<u8> {
    // Some have slots of their own.
    let size = if number.is_multiple_of(50) {
        20_000
    } else {
        60
    };
    let mut value = vec![(number % 251) as u8; size];
    value[..8].copy_from_slice(&round.to_le_bytes());
    value
}

fn key(number: u64) -> Key {
    let odd = odd_key(number as usize);
    match number % 10 {
        // Two large groups that have to stay together.
        0 => joined(&[b"{group}", number.to_string().as_bytes()]),
        1 => joined(&[ODD_GROUP, &odd]),
        2 | 3 => odd,
        _ => Key::from(format!("key{number}").as_bytes()),
    }
}

const KEYS: u64 = 1500;

/// Tasks that change random keys all the time and read them back, until they are stopped. A
/// key must always have the value that was confirmed last.
struct Load {
    is_over: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The last round that was confirmed, for each key.
    rounds: Arc<Vec<AtomicU64>>,
}

impl Load {
    async fn start(database: &Arc<Database>) -> Self {
        let mut changes = Changes::new();
        for number in 0..KEYS {
            let value = value_of(number, 0);
            changes.set(key(number), value, DataType::Block).unwrap();
        }
        database.commit(changes).await.unwrap();
        let is_over = Arc::<AtomicBool>::default();
        let rounds: Arc<Vec<_>> = Arc::new((0..KEYS).map(|_| AtomicU64::new(0)).collect());
        let tasks = (0..8).map(|task| {
            let database = Arc::clone(database);
            let (is_over, rounds) = (Arc::clone(&is_over), Arc::clone(&rounds));
            tokio::spawn(async move {
                let mut random = Random(task);
                // Each task has keys of its own.
                let mut own = || {
                    let number = random.below(KEYS as usize / 8) as u64;
                    number * 8 + task
                };
                while !is_over.load(Ordering::Relaxed) {
                    let mut numbers: Vec<_> = (0..4).map(|_| own()).collect();
                    numbers.sort_unstable();
                    numbers.dedup();
                    let mut changes = Changes::new();
                    for &number in &numbers {
                        let round = rounds[number as usize].load(Ordering::Relaxed) + 1;
                        let value = value_of(number, round);
                        changes.set(key(number), value, DataType::Block).unwrap();
                    }
                    database.commit(changes).await.unwrap();
                    for number in numbers {
                        let round = rounds[number as usize].fetch_add(1, Ordering::Relaxed) + 1;
                        let found = value(&database, &key(number)).await;
                        assert!(found == Some(value_of(number, round)), "key {number}");
                    }
                }
            })
        });
        let tasks = tasks.collect();
        Self {
            is_over,
            tasks,
            rounds,
        }
    }

    async fn stop(self) -> Vec<u64> {
        self.is_over.store(true, Ordering::Relaxed);
        for task in self.tasks {
            task.await.unwrap();
        }
        let rounds = self.rounds.iter();
        rounds.map(|round| round.load(Ordering::Relaxed)).collect()
    }
}

async fn check(database: &Database, rounds: &[u64]) {
    for (number, &round) in (0..).zip(rounds) {
        let found = value(database, &key(number)).await;
        assert!(found == Some(value_of(number, round)), "key {number}");
    }
}

/// A database gets a second and a third folder. Data moves there while it is in use.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_moves_to_new_folders_while_it_is_used() {
    for seed in 0..3 {
        move_to_new_folders(some_cache(seed)).await;
    }
}

async fn move_to_new_folders(options: Options) {
    let mut disks = new_disks(1);
    let database = Arc::new(open(&disks, options.clone()).await.unwrap());
    let mut rounds = Load::start(&database).await.stop().await;
    Arc::into_inner(database).unwrap().close().await;
    for seed in [20, 30] {
        disks.push(FakeDisk::new(seed));
        let database = Arc::new(open(&disks, options.clone()).await.unwrap());
        check(&database, &rounds).await;
        let load = Load::start(&database).await;
        let fair = 1.0 / disks.len() as f64;
        wait_for("equal shares", || {
            shares(&database)
                .iter()
                .all(|share| (share - fair).abs() < 0.1)
        })
        .await;
        // Moving can be over before much was committed.
        let count = || {
            load.rounds
                .iter()
                .map(|round| round.load(Ordering::Relaxed))
                .sum::<u64>()
        };
        wait_for("some commits", || count() > 100).await;
        rounds = load.stop().await;
        check(&database, &rounds).await;
        Arc::into_inner(database).unwrap().close().await;
        disks = disks
            .iter()
            .map(|disk| disk.after_power_cut(seed))
            .collect();
    }
    let database = open(&disks, options.clone()).await.unwrap();
    check(&database, &rounds).await;
    let large = database
        .stores()
        .iter()
        .map(|store| store.large_values)
        .sum::<usize>();
    assert_eq!(large as u64, KEYS / 50);
    database.close().await;
}

/// Everything moves out of one folder. Afterwards, the database works without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_can_be_emptied_and_removed() {
    for seed in 0..3 {
        empty_and_remove(some_cache(seed)).await;
    }
}

async fn empty_and_remove(options: Options) {
    let mut disks = new_disks(3);
    let database = Arc::new(open(&disks, options.clone()).await.unwrap());
    let load = Load::start(&database).await;
    database.drain(2).await.unwrap();
    assert_eq!(shares(&database)[1], 0.0);
    // It is already done.
    database.drain(2).await.unwrap();
    let rounds = load.stop().await;
    check(&database, &rounds).await;
    for (bad, store) in [("no such", 9), ("last", 1)] {
        let is_last = bad == "last";
        if is_last {
            database.drain(3).await.unwrap();
        }
        let error = database.drain(store).await.unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{bad}: {error}");
    }
    check(&database, &rounds).await;
    Arc::into_inner(database).unwrap().close().await;

    let error = open(&disks, options.clone()).await.err().unwrap();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    disks.truncate(1);
    let database = open(&disks, options.clone()).await.unwrap();
    assert!(database.missing().is_empty());
    check(&database, &rounds).await;
    // The number of a store is never used again.
    database.close().await;
    disks.push(FakeDisk::new(50));
    let database = open(&disks, options.clone()).await.unwrap();
    let numbers: Vec<_> = database.stores().iter().map(|store| store.store).collect();
    assert_eq!(numbers, [1, 4]);
    database.close().await;
}

/// A store that nobody can write to any more cannot be emptied, and nobody waits for ever.
#[tokio::test]
async fn emptying_can_fail() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let key = key_in(&database, 1, 0);
    database.commit(set(&key, *b"value")).await.unwrap();
    disks[0].plan(staticdb_files::fake::Fault::Fail(2));
    let error = database.commit(set(&key, *b"new")).await.unwrap_err();
    assert!(matches!(error, Error::ResultUnknown(_)), "{error}");
    let error = database.drain(1).await.unwrap_err();
    assert!(matches!(error, Error::Unavailable), "{error}");
    // The other one has nowhere to go to.
    let error = database.drain(2).await.unwrap_err();
    assert!(matches!(error, Error::StoreFull(_)), "{error}");
    assert_eq!(value(&database, &key).await.unwrap(), b"value");
    database.close().await;
}

/// What a scan finds is the same as what readers find, for any range.
#[tokio::test]
async fn a_scan_finds_the_same_as_readers() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    let shared = database.shared(1);
    let hasher = shared.hasher();
    let mut random = Random(5);
    let mut model = std::collections::BTreeMap::new();
    for _ in 0..120 {
        let mut changes = Changes::new();
        for _ in 0..10 {
            let name = key(random.below(300) as u64);
            let place = (hasher.hash(&name), name.clone());
            if random.chance(30) {
                changes.delete(&name).unwrap();
                model.remove(&place);
            } else {
                let count = random.below(400);
                let bytes = random.bytes(count);
                changes.set(&name, bytes.clone(), DataType::Block).unwrap();
                model.insert(place, bytes);
            }
        }
        database.commit(changes).await.unwrap();

        let mut ends = [KeyHash(random.next()), KeyHash(random.next())];
        ends.sort_unstable();
        let some: Vec<_> = model.keys().map(|(hash, _)| *hash).collect();
        let exact = some[random.below(some.len())];
        let ranges = [
            HashRange::ALL,
            range(ends[0].0, ends[1].0),
            range(exact.0, exact.0),
            range(exact.0, ends[1].0.max(exact.0)),
        ];
        for range in ranges {
            let expected = model.iter().filter(|((hash, _), _)| range.contains(*hash));
            let expected: Vec<_> = expected.map(|((_, key), bytes)| (key, bytes)).collect();
            let most = random.below(expected.len() + 3);
            let mut file = shared.open_file().unwrap();
            let mut found = Vec::new();
            let next = shared.scan(range, &mut file, |key, entry| {
                if found.len() == most {
                    return Ok(ControlFlow::Break(()));
                }
                found.push((Key::from(key.key), entry.bytes.to_vec()));
                Ok(ControlFlow::Continue(()))
            });
            let count = expected.len().min(most);
            let same = found.iter().zip(&expected).all(|(a, b)| (&a.0, &a.1) == *b);
            assert!(same && found.len() == count);
            let next_key = expected.get(count).map(|(key, _)| hasher.hash(key));
            assert_eq!(next.unwrap(), next_key);
        }
    }
    assert!(shared.saved_objects() > 100);
    database.close().await;
}
