//! Several stores with commits, reads, saved and merged tables and moves in any order, while disks
//! fail and the power goes off. Now and then, a collection is deleted, and the stores are told about it
//! one after the other. Everything is compared with a simple model.

use super::*;

/// What is counted.
#[derive(Debug, Clone, Copy)]
enum Count {
    Saved,
    /// Because partitions were closed or somewhere else.
    Refused,
    Changed,
    LookedAgain,
    UnknownCommits,
    Moved,
    GivenUp,
    Unclear,
    DecidedToDrop,
    DecidedToOwn,
    DecidedToRelease,
    SlowReads,
    Restarts,
    PowerCuts,
    /// Of one or two stores, while others went on.
    Stopped,
    /// Restarts at which a store was missing.
    Missing,
    /// Collections.
    Deleted,
    /// Before the end.
    Forgotten,
    /// Copies that were made before a collection was deleted.
    TooOld,
}

const COUNTS: usize = Count::TooOld as usize + 1;

/// A read that takes long, with everything that its key had since it began.
struct Slow {
    at: usize,
    partition: Partition,
    search: Search,
    seen: Vec<Seen>,
}

struct Life {
    random: Random,
    stores: Stores,
    story: Story,
    trips: Vec<Trip>,
    slow: Vec<Slow>,
    /// What was looked up for commits that come later.
    early: Vec<(usize, Partition, Early)>,
    /// None is ever used twice.
    next_number: MoveNo,
    /// The collections that are in use, and the next one. Their numbers are never used twice either.
    collections: [u64; 2],
    next_collection: u64,
    counts: [usize; COUNTS],
}

impl Life {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let count = 2 + random.below(3);
        Self {
            stores: Stores::new(count, seed, with_cache(SMALL, seed)),
            random,
            story: Story::default(),
            trips: Vec::new(),
            slow: Vec::new(),
            early: Vec::new(),
            next_number: number(1),
            collections: [0, 1],
            next_collection: 2,
            counts: [0; COUNTS],
        }
    }

    const fn count(&mut self, count: Count) {
        self.counts[count as usize] += 1;
    }

    fn store(&mut self) -> usize {
        self.random.below(self.stores.disks.len())
    }

    fn partition(&mut self) -> Partition {
        PARTITIONS[self.random.below(PARTITIONS.len())]
    }

    /// The keys in this partition that can be used now. Some are in no collection that is ever deleted.
    fn keys(&self, partition: Partition) -> Vec<Key> {
        let mut keys = keys_in(&[partition]);
        let group = keys[2].strip_suffix(b"a").unwrap().to_vec();
        for collection in self.collections {
            let names = ["x", "y"].map(|name| format!("{collection}/{name}"));
            keys.extend(names.map(|name| [&group, name.as_bytes()].concat()));
        }
        keys
    }

    /// One to three changes in this partition, as a commit with one partition key has them.
    fn changes(&mut self, partition: Partition) -> Changes {
        let keys = self.keys(partition);
        let mut changes = Changes::new();
        for _ in 0..=self.random.below(3) {
            let key = &keys[self.random.below(keys.len())];
            if self.random.chance(25) {
                changes.delete(key).unwrap();
                continue;
            }
            let most = [1, 20, 700, 3000, 2 * BIG][self.random.below(5)];
            let size = self.random.below(most);
            let value = self.random.bytes(size);
            changes.set(key, value, DataType::Block).unwrap();
        }
        changes
    }

    /// Mostly the right version of an object in this partition. If not, it is one that somebody
    /// has seen before, or none.
    fn wanted(&mut self, partition: Partition) -> Wanted {
        let keys = self.keys(partition);
        let key = keys[self.random.below(keys.len())].clone();
        let version = match self.random.below(10) {
            0 => None,
            1 => Some(Version(CommitNo(self.random.below(300) as u64))),
            _ => version_in(&self.story.sure, &key),
        };
        vec![(key, version)]
    }

    fn look_up(&mut self) {
        let partition = self.partition();
        let Some(at) = owner(&self.stores, partition) else {
            return;
        };
        let wanted = self.wanted(partition);
        let store = self.stores.at(at);
        let looked = look_up(store, &wanted);
        let since = store.last_saved();
        self.early.push((at, partition, (looked, wanted, since)));
    }

    /// A few commits to a few partitions of one store.
    fn commit(&mut self) {
        let at = self.store();
        let mut group = Vec::new();
        for _ in 0..=self.random.below(3) {
            let partition = self.partition();
            if owner(&self.stores, partition) != Some(at)
                || !can_be_changed(&self.stores, partition)
            {
                continue;
            }
            let changes = self.changes(partition);
            let is_early = |early: &(usize, Partition, _)| (early.0, early.1) == (at, partition);
            let checks = match self.early.iter().position(is_early) {
                Some(early) if self.random.chance(40) => Some(self.early.swap_remove(early).2),
                _ if self.random.chance(30) => {
                    let wanted = self.wanted(partition);
                    let store = self.stores.at(at);
                    Some((look_up(store, &wanted), wanted, store.last_saved()))
                }
                _ => None,
            };
            group.push((changes, checks));
        }
        if group.is_empty() {
            return;
        }
        let store = self.stores.open[at].as_mut().unwrap();
        for told in self.story.save(store, group).unwrap_or_default() {
            match told {
                Told::Saved(_) => self.count(Count::Saved),
                Told::Changed => self.count(Count::Changed),
                Told::LookAgain => self.count(Count::LookedAgain),
                Told::Unknown => self.count(Count::UnknownCommits),
                _ => {}
            }
        }
        for slow in &mut self.slow {
            slow.seen
                .push(self.story.sure.get(&slow.search.key).cloned());
        }
    }

    /// No other store takes a commit to a partition, and neither does its owner once it is closed.
    fn try_wrong_commit(&mut self) {
        let (at, partition) = (self.store(), self.partition());
        let is_right = owner(&self.stores, partition) == Some(at);
        if is_right && can_be_changed(&self.stores, partition) {
            return;
        }
        let changes = delete(&keys_in(&[partition])[0]);
        let (waiting, mut caller) = send(changes, None);
        self.stores.at_mut(at).save(vec![waiting]);
        assert_eq!(caller.told(), Some(Told::Invalid));
        self.count(Count::Refused);
    }

    /// Background work of one store. If it fails, nothing has changed.
    fn work(&mut self) {
        let at = self.store();
        let everything = self.random.chance(20);
        let store = self.stores.at_mut(at);
        match self.random.below(4) {
            0 if store.shared().has_full_table() => {}
            _ if store.shared().should_save_early() => drop(store.save_early()),
            0 => drop(store.save_early()),
            1 => drop(store.shared().save_full_table()),
            _ => drop(merge(store, everything)),
        }
    }

    /// Nobody needs one of the collections any more. Some stores are told right away. The others learn
    /// it later, or when they are opened again.
    fn delete_collection(&mut self) {
        let at = self.random.below(self.collections.len());
        let name = std::mem::replace(&mut self.collections[at], self.next_collection);
        self.next_collection += 1;
        self.count(Count::Deleted);
        self.story.delete_all(&mut self.stores, &name.to_string());
        let gone = &self.stores.gone;
        self.early.retain(|(_, _, (_, wanted, _))| {
            let mut keys = wanted.iter().map(|(key, _)| key);
            keys.all(|key| gone.is_needed(key))
        });
        for slow in &mut self.slow {
            // It can find what was there when it began, or nothing.
            slow.seen
                .push(self.story.sure.get(&slow.search.key).cloned());
        }
        for at in 0..self.stores.disks.len() {
            if self.random.chance(50) {
                self.stores.tell(at);
            }
        }
    }

    /// Once all stores say that they have nothing of a collection, nobody remembers it. Whatever turned
    /// up after that would stay for ever.
    fn forget(&mut self) {
        let stores = self.stores.open.iter();
        let cleared = stores.map(|store| match store {
            Some(store) => store.shared().cleared(),
            None => ClearingNo(0),
        });
        let cleared = cleared.min().expect("there are some");
        for _ in 0..self.stores.gone.forget(cleared) {
            self.count(Count::Forgotten);
        }
    }

    /// Starts to move some partitions of one store to another one.
    fn start_trip(&mut self) {
        let from = self.store();
        let to =
            (from + 1 + self.random.below(self.stores.disks.len() - 1)) % self.stores.disks.len();
        let all = self.random.chance(20);
        let mut partitions = Vec::new();
        for partition in PARTITIONS {
            if (all || self.random.chance(30)) && owner(&self.stores, partition) == Some(from) {
                partitions.push(partition);
            }
        }
        // Some that nobody has any objects in.
        for _ in 0..self.random.below(3) {
            let empty = Partition(self.random.below(1 << 16) as u16);
            if owner(&self.stores, empty) == Some(from) && !partitions.contains(&empty) {
                partitions.push(empty);
            }
        }
        // Often, old data from them is still there. Then the new store cannot take them yet.
        let territory = self.stores.at(to).territory();
        let mut ranges = partitions.iter().map(|partition| partition.range());
        if ranges.any(|range| territory.can_take(range).is_err()) && self.random.chance(90) {
            let store = self.stores.at_mut(to);
            let _ = save_memory(store);
            while merge(store, false).unwrap_or(false) {}
        }
        if !partitions.is_empty() {
            self.trips.push(Trip::new(number(0), from, to, &partitions));
        }
    }

    fn go_on(&mut self) {
        if self.trips.is_empty() {
            return;
        }
        let at = self.random.below(self.trips.len());
        let trip = &mut self.trips[at];
        match &trip.state {
            // Each store gets them in order.
            State::Prepared(_) => {
                trip.number = self.next_number;
                self.next_number.count += 1;
            }
            State::Closed(..) | State::Written(..) | State::Complete(_)
                if self.random.chance(5) =>
            {
                trip.state = State::GivingUp;
            }
            // Nobody may read the partitions in the old store any more.
            State::Owned => {
                let (from, partitions) = (trip.from, trip.partitions.clone());
                self.finish_slow(|slow| slow.at == from && partitions.contains(&slow.partition));
            }
            _ => {}
        }
        let trip = &mut self.trips[at];
        if let State::Written(_, copy) = &trip.state
            && copy.cleared < self.stores.at(trip.to).shared().clearing().number
        {
            self.counts[Count::TooOld as usize] += 1;
        }
        let result = trip.go_on(&mut self.stores);
        if trip.has_ended() {
            let trip = self.trips.swap_remove(at);
            self.count(match trip.state {
                State::Released => Count::Moved,
                State::GivenUp => Count::GivenUp,
                _ => Count::Unclear,
            });
        } else if let Err(error) = result {
            // The partitions can be old data of the new store. Then it takes them later.
            assert!(!matches!(error, Error::Damaged { .. }), "{error}");
        }
    }

    /// Reads go to the old store until the partition belongs to the new one.
    fn start_slow(&mut self) {
        let partition = self.partition();
        let is_given = |trip: &&Trip| {
            matches!(trip.state, State::Given) && trip.partitions.contains(&partition)
        };
        let given = self.trips.iter().find(is_given).map(|trip| trip.from);
        let Some(at) = owner(&self.stores, partition).or(given) else {
            return;
        };
        let keys = self.keys(partition);
        let key = &keys[self.random.below(keys.len())];
        let store = self.stores.at(at);
        if let Answer::OnDisk(search) = store.shared().get(key).unwrap() {
            self.slow.push(Slow {
                at,
                partition,
                search,
                seen: vec![self.story.sure.get(key).cloned()],
            });
        }
    }

    fn finish_slow(&mut self, is_wanted: impl Fn(&Slow) -> bool) {
        for slow in self.slow.extract_if(.., |slow| is_wanted(slow)) {
            let store = self.stores.at(slow.at);
            let mut file = store.shared().open_file().unwrap();
            let Found::Here(found) = store.shared().search(&slow.search, &mut file).unwrap() else {
                panic!("the partition is not released yet");
            };
            let found = found.map(|(value, version)| (read(value, &mut file), version));
            let key = slow.search.key.escape_ascii();
            assert!(slow.seen.contains(&found), "{key} on {}", slow.at);
            self.counts[Count::SlowReads as usize] += 1;
        }
    }

    fn check(&self) {
        check(&self.stores, &self.story.sure);
        if self.slow.is_empty() {
            check_room(&self.stores, &self.trips);
        }
        // While partitions are on their way, nobody has them for a moment. But one of the stores
        // that still read them has what was saved last, unless it is missing. The others can only
        // have something older.
        for partition in PARTITIONS {
            let mut has_all = Vec::new();
            for store in self.stores.open.iter().flatten() {
                if !store.territory().own.covers(partition.range()) {
                    continue;
                }
                let mut file = store.shared().open_file().unwrap();
                has_all.push(self.keys(partition).iter().all(|key| {
                    let found = read_key(store, key, &mut file);
                    let now = self.story.sure.get(key);
                    let version =
                        |seen: Option<&(Object, Version)>| seen.map(|(_, version)| version.0);
                    let (old, new) = (version(found.as_ref()), version(now));
                    assert!(new.is_none() || old <= new);
                    found.as_ref() == now
                }));
            }
            let is_complete = self.stores.open.iter().all(Option::is_some);
            assert!(has_all.contains(&true) || !is_complete);
        }
    }

    fn plan_fault(&mut self) {
        let step = 1 + self.random.below(60) as u64;
        let at = self.store();
        self.stores.disks[at].plan(match self.random.below(8) {
            0..=2 => Fault::None,
            3 | 4 => Fault::PowerCut(step),
            5 => Fault::Fail(step),
            6 => Fault::Forget(step),
            _ => Fault::Broken(step),
        });
    }

    /// The program runs for a while.
    fn run(&mut self) {
        let mut was_stopped = false;
        for _ in 0..self.random.below(120) {
            match self.random.below(24) {
                20 if self.random.chance(50) => self.delete_collection(),
                20..=22 => {
                    let at = self.store();
                    self.stores.tell(at);
                }
                0..=6 | 23 => self.commit(),
                7 => self.try_wrong_commit(),
                8..=10 => self.work(),
                11 if self.trips.len() < 3 => self.start_trip(),
                12..=16 => self.go_on(),
                17 => self.start_slow(),
                18 => {
                    let at = self.random.below(4);
                    self.finish_slow(|slow| slow.at == at);
                }
                _ => self.look_up(),
            }
            if self.stores.disks.iter().any(FakeDisk::power_is_off) {
                self.count(Count::PowerCuts);
                break;
            }
            self.check();
            self.forget();
            let is_stopped = self.stores.open.iter().flatten().any(Store::is_stopped);
            if is_stopped && !was_stopped {
                self.count(Count::Stopped);
            }
            was_stopped = is_stopped;
            // The others go on for some time.
            if is_stopped && self.random.chance(5) {
                break;
            }
        }
    }

    /// The program ends, and is started again. The disks can fail again meanwhile.
    fn restart(&mut self) {
        self.trips.clear();
        self.slow.clear();
        self.early.clear();
        loop {
            self.count(Count::Restarts);
            let has_power = !self.stores.disks.iter().any(FakeDisk::power_is_off);
            let is_kill = has_power && self.random.chance(40);
            let random = &mut self.random;
            self.stores.restart(|disk| match is_kill {
                true => disk.after_kill(),
                false => disk.after_power_cut(random.next()),
            });
            self.next_number = MoveNo {
                opening: self.next_number.opening + 1,
                count: 1,
            };
            if self.random.chance(15) {
                self.go_on_without_one();
                continue;
            }
            if self.random.chance(30) {
                let step = 1 + self.random.below(20) as u64;
                let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
                let (at, fault) = (self.store(), faults[self.random.below(4)]);
                self.stores.disks[at].plan(fault(step));
            }
            match self.stores.open_all() {
                Ok(()) => {}
                Err(Error::Io(_)) => continue,
                Err(error) => panic!("{error}"),
            }
            self.story.settle(&self.stores);
            self.check();
            match self.stores.go_on() {
                Ok(done) => self.count_decisions(&done),
                Err(error) => {
                    assert!(
                        !matches!(error, Error::Invalid(_) | Error::Damaged { .. }),
                        "{error}"
                    );
                    continue;
                }
            }
            if self.stores.open.iter().flatten().any(Store::is_stopped) {
                continue;
            }
            for disk in &self.stores.disks {
                disk.plan(Fault::None);
            }
            self.story.settle(&self.stores);
            assert!(self.story.unknown.is_empty());
            check_all(&self.stores, &self.story.sure);
            return;
        }
    }

    fn count_decisions(&mut self, done: &[Todo]) {
        for what in done {
            self.count(match what {
                Todo::Drop => Count::DecidedToDrop,
                Todo::Own => Count::DecidedToOwn,
                Todo::Release => Count::DecidedToRelease,
            });
        }
    }

    /// One of the stores is missing for a while. The others only take commits.
    fn go_on_without_one(&mut self) {
        self.count(Count::Missing);
        let missing = self.store();
        for at in (0..self.stores.disks.len()).filter(|at| *at != missing) {
            self.stores.open_one(at).unwrap();
        }
        let done = self.stores.go_on().unwrap();
        self.count_decisions(&done);
        self.story.settle(&self.stores);
        self.check();
        for _ in 0..self.random.below(10) {
            let partition = self.partition();
            let changes = self.changes(partition);
            let Some(at) = owner(&self.stores, partition) else {
                continue;
            };
            let store = self.stores.open[at].as_mut().unwrap();
            self.story.save(store, vec![(changes, None)]).unwrap();
            let store = self.stores.at_mut(at);
            if self.random.chance(30) {
                save_all(store).unwrap();
                merge_all(store, false);
            }
            self.check();
        }
    }
}

/// One group of stores that lives through many faults and restarts.
fn live(seed: u64) -> [usize; COUNTS] {
    let mut life = Life::new(seed);
    for _ in 0..8 {
        life.plan_fault();
        life.run();
        life.restart();
    }
    // At the end, everything can be cleaned up.
    for at in 0..life.stores.disks.len() {
        life.stores.tell(at);
        let store = life.stores.at_mut(at);
        save_all(store).unwrap();
        merge_all(store, false);
        assert_eq!(store.territory().given, []);
        merge_all(store, true);
        assert_eq!(store.shared().cleared(), life.stores.gone.number);
    }
    let rest = life.stores.gone.forget(life.stores.gone.number);
    check_all(&life.stores, &life.story.sure);
    let forgotten = life.counts[Count::Forgotten as usize];
    assert_eq!(life.counts[Count::Deleted as usize], forgotten + rest);
    life.counts
}

/// Set `MOVES_SEEDS` to `<first>..<last>` for a longer run.
#[test]
fn random_lives_with_moves() {
    let seeds = std::env::var("MOVES_SEEDS").ok();
    let seeds = seeds.map_or(0..600, |seeds| {
        let (first, last) = seeds.split_once("..").expect("two numbers");
        first.parse().unwrap()..last.parse().unwrap()
    });
    let seeds: Vec<u64> = seeds.collect();
    let counts = on_threads(&seeds, |seed| live(*seed));
    println!("{} runs", seeds.len());
    let names = [
        Count::Saved,
        Count::Refused,
        Count::Changed,
        Count::LookedAgain,
        Count::UnknownCommits,
        Count::Moved,
        Count::GivenUp,
        Count::Unclear,
        Count::DecidedToDrop,
        Count::DecidedToOwn,
        Count::DecidedToRelease,
        Count::SlowReads,
        Count::Restarts,
        Count::PowerCuts,
        Count::Stopped,
        Count::Missing,
        Count::Deleted,
        Count::Forgotten,
        Count::TooOld,
    ];
    for name in names {
        println!("{name:?}: {}", counts[name as usize]);
    }
    assert!(counts.iter().all(|&count| count > 50));
}
