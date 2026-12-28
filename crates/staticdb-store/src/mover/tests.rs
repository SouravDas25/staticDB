//! Tests for deciding what to move, and for moving while everything else goes on.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::*;
use crate::address::Address;
use crate::changes::Changes;
use crate::collection::Collection;
use crate::collections::Keys;
use crate::database::Database;
use crate::database::tests::{
    SMALL_STEPS, key_in, new_disks, open, open_with, plain, pull_the_plug, set, some_cache, value,
};
use crate::members::StoreFile;
use crate::options::{Options, Settings};
use crate::placement::{ByRoom, tests::RoundRobin};
use staticdb_files::fake::{FakeDisk, Fault};
use staticdb_types::testing::{ODD_GROUP, Random, odd_key};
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

/// The partition key and the key of an object.
fn place_of(number: u64) -> (Key, Key) {
    let odd = odd_key(number as usize);
    let text = number.to_string().into_bytes();
    match number % 10 {
        // Two large partitions. The first one has large values, so it is larger than a step.
        0 => (b"group".into(), text),
        1 => (ODD_GROUP.into(), odd),
        2 | 3 => (odd, b"one".into()),
        _ => (format!("user{}", number / 10).into_bytes(), text),
    }
}

const KEYS: u64 = 1500;

/// Every object is in both of these collections, under the same address. Only the last byte of the
/// value says in which one.
async fn both(database: &Database) -> [Collection; 2] {
    let mut all = Vec::new();
    for name in ["orders", "notes"] {
        let created = database.create_collection(name, Keys::WithPartition).await;
        all.push(created.unwrap());
    }
    all.try_into().unwrap()
}

/// Changes these objects, which have the same partition key, in both collections.
fn change(both: &[Collection; 2], numbers: &[(u64, u64)]) -> Changes {
    let mut changes = Changes::new();
    for &(number, round) in numbers {
        let (partition_key, key) = place_of(number);
        for (collection, mark) in both.iter().zip([1, 2]) {
            let mut value = value_of(number, round);
            *value.last_mut().unwrap() = mark;
            let address = (&partition_key, &key);
            let result = changes.set(collection, address, value, DataType::Block);
            result.unwrap();
        }
    }
    changes
}

/// Whether both collections have the value of this round.
async fn is_there(both: &[Collection; 2], number: u64, round: u64) -> bool {
    let (partition_key, key) = place_of(number);
    let mut is_right = true;
    for (collection, mark) in both.iter().zip([1, 2]) {
        let mut expected = value_of(number, round);
        *expected.last_mut().unwrap() = mark;
        is_right &= value(collection, (&partition_key, &key)).await == Some(expected);
    }
    is_right
}

/// Tasks that change random objects all the time and read them back, until they are stopped. An
/// object must always have the value that was confirmed last.
struct Load {
    is_over: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The last round that was confirmed, for each object.
    rounds: Arc<Vec<AtomicU64>>,
}

impl Load {
    async fn start(database: &Arc<Database>) -> Self {
        let all = both(database).await;
        // Objects with the same partition key can change together.
        let mut groups = std::collections::BTreeMap::<Key, Vec<u64>>::new();
        for number in 0..KEYS {
            groups.entry(place_of(number).0).or_default().push(number);
        }
        for numbers in groups.values() {
            let numbers: Vec<_> = numbers.iter().map(|number| (*number, 0)).collect();
            database.commit(change(&all, &numbers)).await.unwrap();
        }
        let is_over = Arc::<AtomicBool>::default();
        let rounds: Arc<Vec<_>> = Arc::new((0..KEYS).map(|_| AtomicU64::new(0)).collect());
        let tasks = (0..8).map(|task| {
            let (database, all) = (Arc::clone(database), all.clone());
            let (is_over, rounds) = (Arc::clone(&is_over), Arc::clone(&rounds));
            // Each task has objects of its own, but the large partitions are shared by all.
            let own = groups.values().map(|numbers| -> Vec<_> {
                let own = numbers.iter().filter(|number| *number % 8 == task);
                own.copied().collect()
            });
            let own: Vec<_> = own.filter(|numbers| !numbers.is_empty()).collect();
            tokio::spawn(async move {
                let mut random = Random(task);
                while !is_over.load(Ordering::Relaxed) {
                    // A store gets nothing while many of its tables are not merged yet. Without any
                    // break, these tasks could keep it like that for a long time.
                    let is_busy = |store: Status| store.unmerged_tables > 4;
                    while database.stores().into_iter().any(is_busy) {
                        tokio::task::yield_now().await;
                    }
                    // The large partitions change more often than others.
                    let group = match random.chance(20) {
                        true => own.iter().max_by_key(|numbers| numbers.len()).unwrap(),
                        false => &own[random.below(own.len())],
                    };
                    let mut numbers: Vec<_> =
                        (0..2).map(|_| group[random.below(group.len())]).collect();
                    numbers.sort_unstable();
                    numbers.dedup();
                    let next = |&number: &u64| {
                        let round = rounds[number as usize].load(Ordering::Relaxed);
                        (number, round + 1)
                    };
                    let next: Vec<_> = numbers.iter().map(next).collect();
                    database.commit(change(&all, &next)).await.unwrap();
                    for (number, round) in next {
                        rounds[number as usize].store(round, Ordering::Relaxed);
                        assert!(is_there(&all, number, round).await, "object {number}");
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
    let all = both(database).await;
    for (number, &round) in (0..).zip(rounds) {
        assert!(is_there(&all, number, round).await, "object {number}");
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
    // Each of them is in two collections.
    assert_eq!(large as u64, 2 * KEYS / 50);
    database.close().await;
}

/// Tasks create collections and use them at once, while others change objects all the time and data
/// moves to two new disks. Then the power goes off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collections_are_created_while_partitions_move() {
    const MADE: u32 = 60;
    for seed in 0..3 {
        let options = some_cache(seed);
        let mut disks = new_disks(1);
        let database = Arc::new(open(&disks, options.clone()).await.unwrap());
        Load::start(&database).await.stop().await;
        Arc::into_inner(database).unwrap().close().await;
        disks.extend([20, 30].map(FakeDisk::new));
        let database = Arc::new(open(&disks, options.clone()).await.unwrap());
        let load = Load::start(&database).await;
        let kind = |number: u32| [Keys::Plain, Keys::WithPartition][number as usize % 2];
        let tasks = (0..12).map(|task| {
            let database = Arc::clone(&database);
            tokio::spawn(async move {
                let mut saved = Vec::new();
                for round in 0..40 {
                    let number = (task * 7 + round) % MADE;
                    let name = format!("made {number}");
                    let made = database.create_collection(&name, kind(number)).await;
                    let made = made.unwrap();
                    let user = format!("user{task}-{round}");
                    let text = format!("{name} {user}").into_bytes();
                    let changes = match kind(number) {
                        Keys::Plain => set(&made, &user, text.clone()),
                        Keys::WithPartition => set(&made, (&user, "one"), text.clone()),
                    };
                    database.commit(changes).await.unwrap();
                    saved.push((name, user, text));
                }
                saved
            })
        });
        let tasks: Vec<_> = tasks.collect();
        let mut saved = Vec::new();
        for task in tasks {
            saved.extend(task.await.unwrap());
        }
        let is_fair = |share: &f64| (share - 1.0 / 3.0).abs() < 0.1;
        wait_for("equal shares", || shares(&database).iter().all(is_fair)).await;
        let rounds = load.stop().await;
        disks = pull_the_plug(&disks, &mut Random(seed));
        drop(database);

        let database = open(&disks, options).await.unwrap();
        check(&database, &rounds).await;
        assert_eq!(database.collections().len(), MADE as usize + 2);
        for (name, user, text) in &saved {
            let made = database.collection(name).unwrap();
            let found = match made.keys() {
                Keys::Plain => value(&made, user).await,
                Keys::WithPartition => value(&made, (user, "one")).await,
            };
            assert_eq!(found.as_ref(), Some(text));
        }
        // Each object is in its own collection only.
        for made in database.collections() {
            let (_, user, text) = &saved[made.entry().number.0 as usize];
            let found = match made.keys() {
                Keys::Plain => value(&made, user).await,
                Keys::WithPartition => value(&made, (user, "one")).await,
            };
            let is_its_own =
                String::from_utf8_lossy(text).starts_with(&format!("{} ", made.name()));
            assert_eq!(found.is_some(), is_its_own);
        }
        database.close().await;
    }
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

/// A partition moves while a commit to it waits, at two different moments: because the partition is
/// closed, and because the queue of the old store is full. Either way, the commit goes to the new
/// store, together with the large value that is still on the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_follows_its_partition() {
    let disks = new_disks(2);
    // Nothing moves by itself.
    let settings = Settings {
        moving: Pace {
            check: Duration::from_secs(1000),
            ..SMALL_STEPS.moving
        },
        ..SMALL_STEPS
    };
    let database = open_with(&disks, settings, Options::default()).await;
    let database = Arc::new(database.unwrap());
    let plain = plain(&database).await;
    let router = Arc::clone(database.router());
    let bytes = Random(1).bytes(50_000);
    for is_closed in [true, false] {
        let key = key_in(&database, 1, u32::from(is_closed));
        database.commit(set(&plain, &key, *b"old")).await.unwrap();
        let upload = plain.upload(&key, &bytes[..], None).await.unwrap();
        let mut changes = Changes::new();
        let result = changes.set_uploaded(&plain, &key, upload, DataType::Block);
        result.unwrap();
        let partition = router.route(key.as_bytes()).partition();
        let mut places = Vec::new();
        if !is_closed {
            while let Ok(place) =
                tokio::time::timeout(Duration::from_millis(100), router.stores()[0].place()).await
            {
                places.push(place.unwrap());
            }
        }
        let closed = is_closed.then(|| router.close(partition.0..=partition.0));
        let commit = {
            let database = Arc::clone(&database);
            tokio::spawn(async move { database.commit(changes).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!commit.is_finished());
        // Moving it closes and opens it too.
        let mover = Arc::clone(&router);
        let step = move || move_range(&mover, 0, 1, partition.range(), settings.moving);
        let (range, _) = tokio::task::spawn_blocking(step).await.unwrap().unwrap();
        assert_eq!(range, partition.range());
        drop((closed, places));
        commit.await.unwrap().unwrap();
        assert_eq!(value(&plain, &key).await.unwrap(), bytes);
        let large = database
            .stores()
            .into_iter()
            .map(|store| store.large_values);
        let count = if is_closed { 1 } else { 2 };
        assert_eq!(large.collect::<Vec<_>>(), [0, count]);
    }
    drop(router);
    Arc::into_inner(database).unwrap().close().await;
}

/// Taking an empty store off the list fails, but one disk has the new list already. Whatever moved
/// back to that store would be lost, because it does not belong to the database any more after the
/// next opening.
#[tokio::test]
async fn nothing_moves_to_a_store_that_may_be_off_the_list() {
    let (mut failed, mut listed) = (0, 0);
    // The other threads need steps too, so it depends on luck which one fails. It goes on until this
    // was seen often enough.
    for round in 0.. {
        if round >= 60 && failed > 10 && listed > 1 {
            break;
        }
        assert!(round < 600, "{failed} {listed}");
        let step = 1 + round % 60;
        let disks = new_disks(3);
        let database = open(&disks, Options::default()).await.unwrap();
        let plain = plain(&database).await;
        let keys: Vec<_> = (0..30).map(|number| format!("key{number}")).collect();
        for key in &keys {
            database.commit(set(&plain, key, *b"old")).await.unwrap();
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
            let result = database.commit(set(&plain, key, *b"new")).await;
            expected.push(if result.is_ok() { b"new" } else { b"old" });
        }
        if result.is_err() {
            failed += 1;
            // Trying it again finishes it, unless the disk has stopped.
            let is_stopped = database.stores()[2].is_stopped;
            let again = database.drain(1).await;
            assert_eq!(again.is_ok(), !is_stopped, "{again:?}");
            // Only then can the folder be taken away.
            let is_nowhere = !disks[1..].iter().any(is_listed);
            assert!(again.is_err() || is_nowhere, "step {step}");
        }
        // Nothing that has failed may keep a store open.
        let all = [1, 2, 3].map(|store_no| Arc::downgrade(&database.shared(store_no)));
        match step % 2 {
            0 => database.close().await,
            _ => drop(database),
        }
        wait_for("all threads have ended", || {
            all.iter().all(|store| store.upgrade().is_none())
        })
        .await;
        // The newest list is right.
        let is_gone = disks[1..].iter().any(|disk| !is_listed(disk));
        let some = &disks[usize::from(is_gone)..];
        let database = open(some, Options::default()).await.unwrap();
        let plain = database.collection("plain").unwrap();
        for (key, expected) in keys.iter().zip(&expected) {
            assert_eq!(value(&plain, key).await.unwrap(), *expected, "step {step}");
        }
        database.close().await;
    }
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
        disks = pull_the_plug(&disks, &mut Random(seed));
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
    let plain = plain(&database).await;
    let key = key_in(&database, 1, 0);
    database.commit(set(&plain, &key, *b"value")).await.unwrap();
    disks[0].plan(Fault::Fail(2));
    let error = database.commit(set(&plain, &key, *b"new")).await;
    let error = error.unwrap_err();
    assert!(matches!(error, Error::ResultUnknown(_)), "{error}");
    let error = database.drain(1).await.unwrap_err();
    assert!(matches!(error, Error::Unavailable), "{error}");
    // The other one has nowhere to go to.
    let error = database.drain(2).await.unwrap_err();
    assert!(matches!(error, Error::StoreFull(_)), "{error}");
    assert_eq!(value(&plain, &key).await.unwrap(), b"value");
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
    let all = both(&database).await;
    for _ in 0..500 {
        // All changes of a commit have the same partition key.
        let (partition_key, _) = place_of(random.below(300) as u64);
        let mut changes = Changes::new();
        for _ in 0..1 + random.below(5) {
            let collection = &all[random.below(2)];
            let key = odd_key(random.below(10));
            let address = Address::from((&partition_key, &key));
            let name = address.key_in(collection.entry()).unwrap();
            let place = (hasher.hash(&name), name);
            if random.chance(30) {
                changes.delete(collection, address).unwrap();
                model.remove(&place);
            } else {
                let count = random.below(400);
                let bytes = random.bytes(count);
                let result = changes.set(collection, address, bytes.clone(), DataType::Block);
                result.unwrap();
                model.insert(place, bytes);
            }
        }
        database.commit(changes).await.unwrap();
        if model.is_empty() {
            continue;
        }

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
