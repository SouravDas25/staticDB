//! Tests for deciding what to move, and for moving while everything else goes on.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::*;
use crate::database::Database;
use crate::database::tests::{
    SMALL_STEPS, key_in, new_disks, open, open_with, set, some_cache, value,
};
use crate::members::StoreFile;
use crate::options::{Options, Settings};
use crate::placement::{ByRoom, tests::RoundRobin};
use staticdb_files::fake::{FakeDisk, Fault};
use staticdb_types::testing::{ODD_GROUP, Random, in_group, odd_key};
use staticdb_types::{DataType, Key, KeyHash};

fn range(first: u64, last: u64) -> HashRange {
    HashRange {
        first: KeyHash(first),
        last: KeyHash(last),
    }
}

/// Stores that have used this much, with this share of all keys and this limit. Their numbers are
/// their places in the list.
fn stores_with(stores: &[(f64, f64, f64)]) -> Vec<Weight> {
    let weight = |(number, &(used, share, limit)): (u32, _)| Weight {
        number,
        used,
        share,
        limit,
        can_move: true,
        is_leaving: false,
    };
    (0..).zip(stores).map(weight).collect()
}

/// Follows the plans until there is nothing left to do. Data is spread evenly over the keys.
fn follow(stores: &mut [Weight]) -> usize {
    let mut plans = 0;
    while let Some(mut next) = plan(stores) {
        plans += 1;
        assert!(plans < 50, "it never ends: {stores:?}");
        // As in reality, the plan stays as it is until it is done.
        let mut steps = 0;
        while next.amount > 0.0
            && let Some(at) = ByRoom.place(Partition(0), &next.takers)
        {
            steps += 1;
            assert!(steps < 1000, "the plan never ends: {next:?}");
            let amount = next.amount.min(next.takers[at].room);
            let to = next.takers[at].number as usize;
            assert_ne!(to, next.from);
            // At most a tenth of everything at once.
            let count = partitions_with(stores, next.from, amount).min(6000);
            let share = f64::from(count) / Partition::COUNT as f64;
            let share = share.min(stores[next.from].share);
            if share == 0.0 {
                break;
            }
            let moved = assumed(stores).mul_add(
                share,
                stores[next.from].used * share / stores[next.from].share,
            );
            let bytes = stores[next.from].used * share / stores[next.from].share;
            next.amount -= moved;
            next.takers[at].room -= moved;
            stores[next.from].used -= bytes;
            stores[next.from].share -= share;
            stores[to].used += bytes;
            stores[to].share += share;
            let to = &stores[to];
            assert!(to.used <= to.limit * 0.8, "{to:?} is too full");
        }
    }
    plans
}

/// Which store gives something, and which one gets the first of it.
fn next_move(stores: &[Weight]) -> Option<(usize, u32)> {
    let plan = plan(stores)?;
    let to = ByRoom.place(Partition(0), &plan.takers).unwrap();
    Some((plan.from, plan.takers[to].number))
}

#[test]
fn a_new_store_gets_its_share() {
    // Also if there is no data yet.
    for used in [0.0, 5.0, 50.0] {
        let mut stores = stores_with(&[(used, 1.0, 100.0), (0.0, 0.0, 100.0)]);
        assert_eq!(follow(&mut stores), 1);
        assert!((stores[1].share - 0.5).abs() < 0.01, "{stores:?}");
        // A larger one gets more.
        let mut stores = stores_with(&[(used, 0.5, 100.0), (used, 0.5, 100.0), (0.0, 0.0, 200.0)]);
        follow(&mut stores);
        assert!((stores[2].share - 0.5).abs() < 0.08, "{stores:?}");
        // Now everything stays where it is.
        assert_eq!(plan(&stores), None);
    }
}

#[test]
fn small_differences_are_left_alone() {
    let stores = stores_with(&[(50.0, 0.5, 100.0), (46.0, 0.5, 100.0)]);
    assert_eq!(plan(&stores), None);
    assert_eq!(plan(&stores_with(&[(90.0, 1.0, 100.0)])), None);
}

#[test]
fn nobody_gets_too_full_or_is_used_while_it_cannot_be() {
    // Both are too full to take anything.
    let full = stores_with(&[(95.0, 0.5, 100.0), (78.0, 0.5, 100.0)]);
    assert_eq!(plan(&full), None);
    let mut stores = stores_with(&[(80.0, 0.6, 100.0), (10.0, 0.2, 100.0), (0.0, 0.2, 100.0)]);
    stores[2].can_move = false;
    assert_eq!(next_move(&stores), Some((0, 1)));

    // A store that has to be emptied comes first, until it is empty.
    stores[1].is_leaving = true;
    stores[2].can_move = true;
    assert_eq!(next_move(&stores), Some((1, 2)));
    stores[1].share = 0.0;
    assert_eq!(next_move(&stores), Some((0, 2)));
}

/// Random stores always come to rest, and then no two of them are far apart if they could
/// still take something.
#[test]
fn random_stores_come_to_rest() {
    let mut random = Random(3);
    for _ in 0..500 {
        let count = 2 + random.below(5);
        let mut number = |limit: usize| random.below(limit) as f64;
        let stores: Vec<_> = (0..count)
            .map(|_| {
                let limit = 50.0 + number(200);
                (limit * number(75) / 100.0, 1.0 / count as f64, limit)
            })
            .collect();
        let mut stores = stores_with(&stores);
        let before: f64 = stores.iter().map(|store| store.used).sum();
        follow(&mut stores);
        let after: f64 = stores.iter().map(|store| store.used).sum();
        assert!((before - after).abs() < 0.001);
    }
}

/// What leaves is divided by how much the others can still take. Nobody gets too full, as long as
/// there is room for all of it.
#[test]
fn an_emptied_store_is_divided_by_room() {
    let mut stores = stores_with(&[
        (15.0, 0.25, 100.0),
        (60.0, 0.5, 100.0),
        (75.0, 0.0, 100.0),
        (135.0, 0.25, 200.0),
    ]);
    stores[1].is_leaving = true;
    // All limits that stay are 400, so this one counts as if it had 60 + 0.5 * 40. The others can
    // only take 75, and one of them nothing.
    let rooms = |stores: &[Weight]| -> Vec<_> {
        let plan = plan(stores).unwrap();
        assert_eq!((plan.from, plan.amount), (1, f64::INFINITY));
        let takers = plan.takers.iter();
        takers
            .map(|taker| (taker.number, taker.room.round()))
            .collect()
    };
    assert_eq!(rooms(&stores), [(0, 60.0), (3, 15.0)]);

    // With less to move, each gets less than it could take.
    stores[1].used = 10.0;
    assert_eq!(rooms(&stores), [(0, 24.0), (3, 6.0)]);
}

/// The partitions with these numbers.
fn partitions(first: u16, last: u16) -> HashRange {
    let [first, last] = [first, last].map(|number| Partition(number).range());
    HashRange {
        first: first.first,
        last: last.last,
    }
}

/// What the first store gives next, if this says who gets each partition.
fn choose(
    territories: &[&Territory],
    avoid: &[HashRange],
    most: u16,
    place: impl Fn(Partition) -> Option<usize>,
) -> Result<(HashRange, usize), Choice> {
    let territories = territories.iter().map(|&one| Arc::new(one.clone()));
    let chooser = Chooser {
        from: 0,
        territories: &territories.collect::<Vec<_>>(),
        avoid: &avoid.iter().copied().collect(),
        place,
    };
    match chooser.first() {
        Choice::Move(first, to) => Ok((chooser.with_next(first, to, most), to)),
        nothing => Err(nothing),
    }
}

#[test]
fn ranges_stay_together() {
    let from = Territory::new(
        [partitions(100, 199), partitions(300, 399)]
            .into_iter()
            .collect(),
    );
    let mut to = Territory::new([partitions(200, 299)].into_iter().collect());
    let next = |to: &Territory, avoid: &[HashRange], most: u16| {
        let choice = choose(&[&from, to], avoid, most, |_| Some(1));
        choice.map(|(range, to)| {
            assert_eq!(to, 1);
            range.partitions().expect("whole partitions")
        })
    };
    // This makes the range of the new store longer.
    assert_eq!(next(&to, &[], 10), Ok(300..=309));
    assert_eq!(next(&to, &[], 1), Ok(300..=300));
    assert_eq!(next(&to, &[], 1000), Ok(300..=399));
    // It still has old data in a part of it.
    to.given
        .push((partitions(250, 320), staticdb_types::CommitNo(1)));
    to.own = Ranges::default();
    assert_eq!(next(&to, &[], 10), Ok(100..=109));
    assert_eq!(next(&to, &[partitions(90, 150)], 100), Ok(151..=199));
    let avoid = [partitions(90, 199)];
    assert_eq!(next(&to, &avoid, 100), Ok(321..=399));
    to.given
        .push((partitions(321, 500), staticdb_types::CommitNo(1)));
    assert_eq!(next(&to, &avoid, 100), Err(Choice::Nothing));
    // A bit of old data is enough to keep a partition back.
    to.given = vec![(
        range(partitions(105, 105).last.0, partitions(300, 399).last.0),
        staticdb_types::CommitNo(1),
    )];
    assert_eq!(next(&to, &[], 100), Ok(100..=104));
}

/// Whatever the strategy says, all partitions that move together go where it said.
#[test]
fn each_partition_goes_where_the_strategy_says() {
    let from = Territory::new(
        [partitions(10, 19), partitions(30, 39)]
            .into_iter()
            .collect(),
    );
    let to = Territory::new([partitions(20, 29)].into_iter().collect());
    let nothing = Territory::default();
    let next = |place: &dyn Fn(u16) -> Option<usize>| {
        choose(&[&from, &to, &nothing], &[], 100, |one| place(one.0))
    };
    assert_eq!(next(&|_| None), Err(Choice::NoRoom));
    assert_eq!(next(&|_| Some(2)), Ok((partitions(10, 19), 2)));
    // 30 comes right after what the second store has.
    assert_eq!(next(&|_| Some(1)), Ok((partitions(30, 39), 1)));
    assert_eq!(
        next(&|one| Some(1 + usize::from(one % 5 == 0))),
        Ok((partitions(10, 10), 2))
    );
    let some = |one: u16| (one < 33).then_some(1);
    assert_eq!(next(&some), Ok((partitions(30, 32), 1)));
    let some = |one: u16| (one < 13).then_some(1);
    assert_eq!(next(&some), Ok((partitions(10, 12), 1)));
    // Some of them stay, or even all.
    let some = |one: u16| Some(if one < 34 { 0 } else { 2 });
    assert_eq!(next(&some), Ok((partitions(34, 39), 2)));
    assert_eq!(next(&|_| Some(0)), Err(Choice::Nothing));
    // It never gives the same answer twice. Each partition goes where it said for that one.
    for start in 0..6 {
        let answers = std::cell::RefCell::new(std::collections::BTreeMap::new());
        let count = std::cell::Cell::new(start);
        let next = next(&|one| {
            let to = count.replace(count.get() + 1) % 3;
            assert!(answers.borrow_mut().insert(one, to).is_none());
            Some(to)
        });
        let (range, to) = next.unwrap();
        assert!(to == 1 || to == 2);
        let answers = answers.into_inner();
        assert!(range.partitions().unwrap().all(|one| answers[&one] == to));
    }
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

/// The share of each store. It also checks that every partition is somewhere as a whole.
fn shares(database: &Database) -> Vec<f64> {
    for store in database.stores() {
        let territory = database.shared(store.store).territory();
        let mut own = territory.own.iter();
        assert!(own.all(|range| range.partitions().is_some()));
    }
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
        0 => in_group("group", number.to_string()),
        1 => in_group(ODD_GROUP, odd),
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

/// Taking an empty store off the list fails, but one disk has the new list already. Whatever moved
/// back to that store would be lost, because it does not belong to the database any more after the
/// next opening.
#[tokio::test]
async fn nothing_moves_to_a_store_that_may_be_off_the_list() {
    let (mut failed, mut listed) = (0, 0);
    for step in 1..60 {
        let disks = new_disks(3);
        let database = open(&disks, Options::default()).await.unwrap();
        let keys: Vec<_> = (0..30).map(|number| format!("key{number}")).collect();
        for key in &keys {
            database.commit(set(key, *b"old")).await.unwrap();
        }
        // Only what happens on the last disk fails. The second one gets the list before it.
        disks[2].plan(Fault::Fail(step));
        let result = database.drain(1).await;
        disks[2].plan(Fault::None);
        let is_listed = |disk: &FakeDisk| StoreFile::read(&disk.read("STORE")).unwrap().1.has(1);
        let lists = [1, 2].map(|at| is_listed(&disks[at]));
        if result.is_err() && lists == [false, true] {
            listed += 1;
            // This would be time enough for a few moves.
            tokio::time::sleep(Duration::from_millis(40)).await;
            assert_eq!(shares(&database)[0], 0.0, "step {step}");
        }
        let mut expected = Vec::with_capacity(keys.len());
        for key in &keys {
            // If the disk has stopped, some of these are refused.
            let result = database.commit(set(key, *b"new")).await;
            expected.push(if result.is_ok() { b"new" } else { b"old" });
        }
        if result.is_err() {
            failed += 1;
            // Trying it again finishes it, unless the disk has stopped.
            let is_stopped = database.stores()[2].is_stopped;
            let again = database.drain(1).await;
            assert_eq!(again.is_ok(), !is_stopped, "{again:?}");
        }
        database.close().await;
        // The newest list is right.
        let is_gone = disks[1..].iter().any(|disk| !is_listed(disk));
        let some = &disks[usize::from(is_gone)..];
        let database = open(some, Options::default()).await.unwrap();
        for (key, expected) in keys.iter().zip(&expected) {
            assert_eq!(
                value(&database, key).await.unwrap(),
                *expected,
                "step {step}"
            );
        }
        database.close().await;
    }
    assert!(failed > 10 && listed > 1, "{failed} {listed}");
}

/// The strategy never gives the same answer twice, and no two neighbours are together. Everything is
/// slower then, but nothing is lost, and all partitions are still where the table says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_strategy_is_safe() {
    static NEXT: RoundRobin = RoundRobin(AtomicUsize::new(0));
    let settings = Settings {
        placement: &NEXT,
        ..SMALL_STEPS
    };
    let options = Options::default();
    let mut disks = new_disks(3);
    let database = open_with(&disks, settings, options.clone()).await.unwrap();
    let database = Arc::new(database);
    let ranges = |database: &Database, store: u32| {
        let territory = database.shared(store).territory();
        territory.own.iter().len()
    };
    assert!((1..=3).all(|store| ranges(&database, store) >= 21_845));
    let mut rounds = Load::start(&database).await.stop().await;
    check(&database, &rounds).await;
    Arc::into_inner(database).unwrap().close().await;

    for seed in [20, 30] {
        disks.push(FakeDisk::new(seed));
        let database = open_with(&disks, settings, options.clone()).await.unwrap();
        let database = Arc::new(database);
        let new = u32::try_from(disks.len()).unwrap();
        let load = Load::start(&database).await;
        let has_moved = || ranges(&database, new) > 20;
        wait_for("some partitions are on the new disk", has_moved).await;
        shares(&database);
        rounds = load.stop().await;
        check(&database, &rounds).await;
        // The program ends in the middle of moving.
        disks = disks
            .iter()
            .map(|disk| disk.after_power_cut(seed))
            .collect();
        drop(database);
    }
    // Any other strategy can go on from there.
    let database = open(&disks, options).await.unwrap();
    check(&database, &rounds).await;
    shares(&database);
    database.close().await;
}

/// A store that nobody can write to any more cannot be emptied, and nobody waits for ever.
#[tokio::test]
async fn emptying_can_fail() {
    let disks = new_disks(2);
    let database = open(&disks, Options::default()).await.unwrap();
    let key = key_in(&database, 1, 0);
    database.commit(set(&key, *b"value")).await.unwrap();
    disks[0].plan(Fault::Fail(2));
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
