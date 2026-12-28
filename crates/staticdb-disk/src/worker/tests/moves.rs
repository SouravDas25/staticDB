//! Partitions that move between running stores, while many tasks read and change them.

use std::collections::BTreeMap;
use std::sync::RwLock;

use super::versions::number_in;
use super::*;
use crate::store::{Opening, create};
use crate::transfer::Transfer;
use crate::unfinished::{Todo, unfinished_moves};
use staticdb_joint::settle;
use staticdb_types::{HashRange, KeyHasher, MoveNo, Partition};

pub(super) const STORES: usize = 3;
const SECRET: [u8; 16] = [9; 16];
/// Each group is in a partition of its own, and has two keys that always change together.
pub(super) const GROUPS: usize = 6;

fn keys(group: usize) -> [String; 2] {
    ["a", "b"].map(|half| format!("{{group{group}}}{half}"))
}

fn partition_of(group: usize) -> Partition {
    Partition::of(KeyHasher::new(SECRET).hash(keys(group)[0].as_bytes()))
}

/// Which store has each group.
pub(super) type Table = [usize; GROUPS];

/// Several stores, and a table that says who has what, as a database would have them.
pub(super) struct Stores {
    pub(super) stores: Vec<super::super::Store>,
    /// Whoever uses a store holds on to the table that it was found with.
    table: RwLock<Arc<Table>>,
}

pub(super) fn create_all(seed: u64) -> Vec<FakeDisk> {
    let disks = (0..STORES as u64).map(|at| FakeDisk::new(seed + at));
    let disks: Vec<_> = disks.collect();
    for (disk, number) in disks.iter().zip(1..) {
        let own = (number == 1).then_some(HashRange::ALL);
        create(disk, number, own.into_iter().collect()).unwrap();
        disk.flush_names("").unwrap();
    }
    disks
}

impl Stores {
    /// Opens all stores, and goes on with what was not finished.
    pub(super) async fn start(disks: &[FakeDisk], settings: Settings) -> Self {
        Self::start_with(disks, settings, |opening| opening).await
    }

    /// The same, but this changes something before each of them starts.
    pub(super) async fn start_with(
        disks: &[FakeDisk],
        settings: Settings,
        change: impl Fn(Opening) -> Opening,
    ) -> Self {
        let mut stores = Vec::new();
        for (disk, number) in disks.iter().zip(1..) {
            let disk = Arc::new(disk.clone());
            let lock = disk.lock("LOCK").unwrap().unwrap();
            disk.flush_names("").unwrap();
            let limit = Some(1 << 40);
            let opening = Opening::read(disk, lock, number, SECRET, settings, limit).unwrap();
            let opening = change(opening);
            let outcomes = settle(&[opening.standing()]).unwrap();
            let (store, recovery) = opening.finish(&outcomes).unwrap();
            store.start();
            stores.push(super::super::Store::start(store, recovery).unwrap());
        }
        loop {
            let territories = stores
                .iter()
                .map(|store| (store.number(), store.territory()));
            let todo = unfinished_moves(&territories.collect::<Vec<_>>());
            let Some(&(store_no, number, what)) = todo.first() else {
                break;
            };
            let store = &stores[store_no as usize - 1];
            let done = match what {
                Todo::Drop => store.drop_copy(number),
                Todo::Own => store.own_copy(number),
                Todo::Release => store.release_partitions(number),
            };
            done.await.unwrap().unwrap();
        }
        let owner = |group| {
            let range = partition_of(group).range();
            let mut stores = stores.iter();
            let found = stores.position(|store| store.territory().kept().covers(range));
            found.expect("somebody has it")
        };
        let table = std::array::from_fn(owner);
        Self {
            stores,
            table: RwLock::new(Arc::new(table)),
        }
    }

    pub(super) fn table(&self) -> Arc<Table> {
        Arc::clone(&self.table.read().unwrap())
    }

    /// Reads both keys of a group, with their versions.
    async fn read(&self, group: usize) -> Result<[Option<(u64, Version)>; 2], Error> {
        let table = self.table();
        let store = &self.stores[table[group]];
        let mut found = [None; 2];
        for (key, found) in keys(group).iter().zip(&mut found) {
            // Until nobody uses this table any more, the store has them.
            let object = here(store.get_with_version(key.as_bytes()).await?);
            *found = object.map(|(object, version)| (number_in(&object.bytes), version));
        }
        Ok(found)
    }

    /// Raises the number of a group by one. It tries again if somebody else was faster, or if the
    /// group is moving.
    async fn raise(&self, group: usize, random: &mut Random) -> (u64, Result<Version, Error>) {
        loop {
            let found = match self.read(group).await {
                Ok(found) => found,
                Err(error) => return (0, Err(error)),
            };
            let new = found[0].map_or(0, |(number, _)| number) + 1;
            let (mut checks, mut changes) = (Checks::new(), Changes::new());
            for ((key, found), half) in keys(group).iter().zip(found).zip(0..) {
                checks.add(key, found.map(|(_, version)| version)).unwrap();
                // Some have a place of their own.
                let is_large = half == 1 && random.chance(5);
                let size = if is_large {
                    9000
                } else {
                    8 + random.below(300)
                };
                let mut bytes = vec![7; size];
                bytes[..8].copy_from_slice(&new.to_le_bytes());
                changes.set(key, bytes, DataType::Block).unwrap();
            }
            // It may have moved since.
            let table = self.table();
            let store = &self.stores[table[group]];
            let result = async {
                store
                    .prepare(&mut changes, &[], &BufferPool::new(1 << 20, 9000, 9000))
                    .await?;
                store.save_if(changes, checks).await
            };
            match result.await {
                Err(Error::Changed | Error::Invalid(_)) => tokio::task::yield_now().await,
                Ok(version) => {
                    let numbers = found.map(|found| found.map(|(number, _)| number));
                    assert_eq!(numbers[0], numbers[1]);
                    return (new, Ok(version));
                }
                result => return (new, result),
            }
        }
    }

    /// Moves these groups to another store. Gives `false` if that did not work, but everything is
    /// as before.
    async fn move_groups(
        self: &Arc<Self>,
        number: MoveNo,
        groups: &[usize],
        to: usize,
    ) -> Result<bool, Error> {
        let gone = |error| Error::ResultUnknown(Arc::new(io::Error::other(error)));
        let from = self.table()[groups[0]];
        let (old, new) = (&self.stores[from], &self.stores[to]);
        let partitions: Vec<_> = groups.iter().map(|group| partition_of(*group)).collect();
        let stores = Arc::clone(self);
        let prepare = {
            let partitions = partitions.clone();
            move || {
                let mut transfer = Transfer::between(&stores.stores[from], &stores.stores[to])?;
                transfer.prepare_partitions(partitions)?;
                Ok::<_, Error>(transfer)
            }
        };
        let Ok(transfer) = tokio::task::spawn_blocking(prepare).await.unwrap() else {
            return Ok(false);
        };
        let closed = old
            .close_partitions(number, partitions)
            .await
            .map_err(gone)?;
        let Ok(moving) = closed else { return Ok(false) };
        let copy = {
            let moving = moving.clone();
            tokio::task::spawn_blocking(move || transfer.copy_closed(&moving)).await
        };
        let is_complete = match copy.unwrap() {
            Ok(copy) => new.save_copy(copy).await.map_err(gone)?.is_ok(),
            Err(_) => false,
        };
        let result = match is_complete {
            true => old
                .give_partitions(&moving, new.number())
                .await
                .map_err(gone)?,
            false => Err(Error::Unavailable),
        };
        match result {
            Ok(()) => {}
            Err(error @ Error::ResultUnknown(_)) => return Err(error),
            Err(_) => {
                // Once a store has stopped, it does nothing any more.
                let opened = old.open_partitions(number).await.map_err(gone)?;
                assert!(opened.is_ok() || old.is_stopped());
                let dropped = new.drop_copy(number).await.map_err(gone)?;
                assert!(dropped.is_ok() == is_complete || new.is_stopped());
                return Ok(false);
            }
        }
        new.own_copy(number).await.map_err(gone)??;
        let mut table = *self.table();
        for group in groups {
            table[*group] = to;
        }
        let before = std::mem::replace(&mut *self.table.write().unwrap(), Arc::new(table));
        while Arc::strong_count(&before) > 1 {
            tokio::time::sleep(Duration::from_micros(100)).await;
        }
        old.release_partitions(number).await.map_err(gone)??;
        Ok(true)
    }

    /// Moves random groups until this many moves are done or one goes wrong. Gives how many worked.
    pub(super) async fn move_around(
        self: &Arc<Self>,
        opening: u64,
        seed: u64,
        count: u64,
        patience: Duration,
    ) -> usize {
        let mut random = Random(seed);
        let mut moved = 0;
        for count in 1..=count {
            let table = self.table();
            let from = table[random.below(GROUPS)];
            let to = (from + 1 + random.below(STORES - 1)) % STORES;
            let mut groups: Vec<_> = (0..GROUPS).filter(|group| table[*group] == from).collect();
            drop(table);
            groups.truncate(1 + random.below(groups.len()));
            // What was there before has to be gone first. That never happens if the disk is broken.
            let new = &self.stores[to];
            new.save_memory();
            let start = Instant::now();
            while !new.territory().given.is_empty()
                && !new.is_stopped()
                && start.elapsed() < patience
            {
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
            let number = MoveNo { opening, count };
            match self.move_groups(number, &groups, to).await {
                Ok(is_moved) => moved += usize::from(is_moved),
                Err(_) => break,
            }
        }
        moved
    }

    pub(super) async fn close(self) {
        for store in self.stores {
            let closed = store.close();
            drop(store);
            let _ = closed.unwrap().await;
        }
    }

    /// The numbers of all groups. No store may have anything left over.
    async fn numbers(&self) -> [u64; GROUPS] {
        let mut numbers = [0; GROUPS];
        for (group, number) in numbers.iter_mut().enumerate() {
            let found = self.read(group).await.unwrap();
            let [a, b] = found.map(|found| found.map_or(0, |(number, _)| number));
            assert_eq!(a, b);
            *number = a;
        }
        numbers
    }
}

/// Memory tables are saved and merged all the time.
pub(super) fn busy(seed: u64) -> Settings {
    let settings = with_cache(crate::store::testing::SMALL, seed);
    Settings {
        memory_table: 5000,
        ..settings
    }
}

/// Many tasks raise the same few numbers while their partitions move from store to store. No change
/// is ever lost, nobody ever sees a lower number than before, and no version comes twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn no_change_is_lost_while_partitions_move() {
    const TASKS: u64 = 24;
    const MOVES: u64 = 40;
    let [mut moved, mut saved] = [0; 2];
    for seed in 0..3 {
        let disks = create_all(seed);
        let stores = Arc::new(Stores::start(&disks, busy(seed)).await);
        let is_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let raisers = (0..TASKS).map(|task| {
            let (stores, is_done) = (Arc::clone(&stores), Arc::clone(&is_done));
            tokio::spawn(async move {
                let mut random = Random(task);
                let mut raised = Vec::new();
                while !is_done.load(Ordering::Relaxed) {
                    let group = random.below(GROUPS);
                    let (number, result) = stores.raise(group, &mut random).await;
                    raised.push((group, number, result.unwrap()));
                    // Otherwise the stores would never find the time to clean up.
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                raised
            })
        });
        let raisers: Vec<_> = raisers.collect();
        let readers = (0..4).map(|task| {
            let (stores, is_done) = (Arc::clone(&stores), Arc::clone(&is_done));
            tokio::spawn(async move {
                let mut random = Random(task);
                let mut highest = [None; GROUPS];
                while !is_done.load(Ordering::Relaxed) {
                    let group = random.below(GROUPS);
                    let [found, _] = stores.read(group).await.unwrap();
                    let found = found.map(|(number, version)| (number, version.0));
                    assert!(found >= highest[group], "it went back in time");
                    highest[group] = found;
                    tokio::task::yield_now().await;
                }
            })
        });
        let readers: Vec<_> = readers.collect();
        moved += stores
            .move_around(1, seed, MOVES, Duration::from_secs(5))
            .await;
        is_done.store(true, Ordering::Relaxed);
        let mut raised = Vec::new();
        for task in raisers {
            raised.extend(task.await.unwrap());
        }
        for task in readers {
            task.await.unwrap();
        }
        let now = stores.numbers().await;
        assert_eq!(now.iter().sum::<u64>(), raised.len() as u64);
        saved += raised.len();
        // For each group, a higher number has a higher version, whichever store saved it.
        let mut by_group: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (group, number, version) in raised {
            by_group.entry(group).or_default().push((number, version.0));
        }
        for saves in by_group.values_mut() {
            saves.sort_unstable();
            let numbers = saves.iter().map(|(number, _)| *number);
            assert!(numbers.eq(1..=saves.len() as u64));
            assert!(saves.is_sorted_by(|a, b| a.1 < b.1));
        }
        for store in &stores.stores {
            wait_for("free slots", || store.shared().unknown_slots() == 0).await;
        }
        Arc::into_inner(stores).unwrap().close().await;
        let disks: Vec<_> = disks
            .iter()
            .map(|disk| disk.after_power_cut(seed))
            .collect();
        let stores = Stores::start(&disks, busy(seed)).await;
        assert_eq!(stores.numbers().await, now);
        stores.close().await;
    }
    println!("{moved} moves, {saved} saves");
    assert!(moved > 60 && saved > 1000);
}

/// The same while a disk fails or the power goes off. A save whose result is unknown may be there
/// or not, but all the others have to be right, whichever store has them in the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn no_change_is_lost_when_a_move_fails() {
    let [mut confirmed, mut unknown] = [0_u64; 2];
    let [mut moved, mut stopped] = [0_usize; 2];
    for seed in 0..30 {
        let mut random = Random(seed);
        let mut disks = create_all(seed);
        let mut before = [0; GROUPS];
        for opening in 1..=4 {
            let stores = Arc::new(Stores::start(&disks, busy(seed)).await);
            assert_eq!(stores.numbers().await, before);
            let failing = &disks[random.below(STORES)];
            let step = 1 + random.below(100) as u64;
            failing.plan(match random.below(5) {
                0 => Fault::Fail(step),
                1 => Fault::Forget(step),
                2 => Fault::Broken(step),
                _ => Fault::PowerCut(step),
            });
            let tasks = (0..8).map(|task| {
                let stores = Arc::clone(&stores);
                let mut random = Random(random.next() ^ task);
                tokio::spawn(async move {
                    let mut saves = Vec::new();
                    for _ in 0..15 {
                        let group = random.below(GROUPS);
                        // While a store is stopped, some partitions can stay closed.
                        let patience = Duration::from_millis(100);
                        let raising = stores.raise(group, &mut random);
                        let Ok((number, result)) = tokio::time::timeout(patience, raising).await
                        else {
                            // It can still be saved.
                            saves.push((group, None, false));
                            break;
                        };
                        match result {
                            Ok(_) => saves.push((group, Some(number), true)),
                            Err(Error::ResultUnknown(_)) => {
                                saves.push((group, Some(number), false));
                                break;
                            }
                            Err(Error::NotSaved(_)) => {}
                            Err(Error::Unavailable | Error::Io(_)) => break,
                            Err(error) => panic!("{error}"),
                        }
                    }
                    saves
                })
            });
            let tasks: Vec<_> = tasks.collect();
            moved += stores
                .move_around(opening, random.next(), 12, Duration::from_millis(20))
                .await;
            let mut saves = Vec::new();
            for task in tasks {
                saves.extend(task.await.unwrap());
            }
            stopped += usize::from(stores.stores.iter().any(super::super::Store::is_stopped));
            Arc::into_inner(stores).unwrap().close().await;
            let is_kill = !disks.iter().any(FakeDisk::power_is_off) && random.chance(50);
            let after = |disk: &FakeDisk| match is_kill {
                true => disk.after_kill(),
                false => disk.after_power_cut(random.next()),
            };
            disks = disks.iter().map(after).collect();

            let stores = Stores::start(&disks, busy(seed)).await;
            let now = stores.numbers().await;
            stores.close().await;
            for group in 0..GROUPS {
                let all = || saves.iter().filter(|save| save.0 == group);
                let sure = all().filter(|(_, _, is_sure)| *is_sure);
                let sure = sure.filter_map(|(_, number, _)| *number).max();
                let least = sure.unwrap_or(before[group]);
                let unsure = all().filter(|(_, _, is_sure)| !*is_sure).count() as u64;
                let most = least.max(before[group]) + unsure;
                let range = least..=most;
                assert!(
                    range.contains(&now[group]),
                    "seed {seed}: {} not in {range:?}",
                    now[group]
                );
                confirmed += least - before[group];
                unknown += unsure;
            }
            before = now;
        }
    }
    println!("confirmed, unknown, moves, stopped: {confirmed} {unknown} {moved} {stopped}");
    assert!(confirmed > 2000 && unknown > 10 && moved > 100 && stopped > 30);
}

/// If the writer is gone or the store has stopped, everybody who wants to move something gets an
/// error.
#[tokio::test]
async fn a_store_that_has_stopped_moves_nothing() {
    let disks = create_all(1);
    let stores = Stores::start(&disks, SMALL).await;
    let number = |count| MoveNo { opening: 1, count };
    let store = &stores.stores[0];
    let closed = store.close_partitions(number(1), [Partition(5)]).await;
    let moving = closed.unwrap().unwrap();
    // The new store never got a copy.
    let owned = stores.stores[1].own_copy(number(1)).await.unwrap();
    assert!(matches!(owned, Err(Error::Invalid(_))));
    disks[0].plan(Fault::Fail(2));
    let given = store.give_partitions(&moving, 2).await.unwrap();
    assert!(matches!(given, Err(Error::ResultUnknown(_))));
    let given = store.give_partitions(&moving, 2).await.unwrap();
    assert!(matches!(given, Err(Error::Unavailable)));
    let opened = store.open_partitions(number(1)).await.unwrap();
    assert!(matches!(opened, Err(Error::Unavailable)));
    let closed = store
        .close_partitions(number(2), [Partition(6)])
        .await
        .unwrap();
    assert!(matches!(closed, Err(Error::Unavailable)));

    let store = &stores.stores[2];
    let _closed = store.close();
    while store.place().await.is_ok() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        store
            .close_partitions(number(3), [Partition(5)])
            .await
            .is_err()
    );
    assert!(store.drop_copy(number(3)).await.is_err());
}
