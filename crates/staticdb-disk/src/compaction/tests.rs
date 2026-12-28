//! Merging is checked against a map with the newest change to every key.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::stored::Stored;
use crate::table::{Entry, Heads};
use staticdb_files::fake::FakeDisk;
use staticdb_files::testing::{self, SLOT, slots_for};
use staticdb_files::{OwnerId, PAGES};
use staticdb_types::testing::{ODD_GROUP, Random, joined, odd_key};
use staticdb_types::{DataType, HashRange, HashedKey, Key, KeyHash};

const SMALL: Limits = Limits {
    new_tables: 3,
    ratio: 3,
    smallest_level: 20,
    table: 10,
    new_together: 60,
    step: 30,
};

/// The newest change to a key: the commit, and the value unless it was deleted.
type Newest = (CommitNo, Option<Vec<u8>>);
type Model = BTreeMap<Key, Newest>;

/// Tables without a store around them.
struct Bench {
    disk: FakeDisk,
    pages: Pages,
    hasher: KeyHasher,
    limits: Limits,
    tables: Tables,
    model: Model,
    last_commit: u64,
    threads: usize,
    /// Everything in here is in the manifest right away.
    territory: Territory,
    /// Everything that was ever given away.
    given: Vec<(HashRange, CommitNo)>,
    is_cleaning: bool,
}

impl Bench {
    fn new(limits: Limits) -> Self {
        let disk = FakeDisk::new(1);
        Pages::create(&disk, 1).unwrap();
        Self {
            pages: Pages::open(Arc::new(disk.clone()), 1, 16 * SLOT).unwrap(),
            disk,
            hasher: KeyHasher::new([3; 16]),
            limits,
            tables: Tables::default(),
            model: Model::new(),
            last_commit: 0,
            threads: 1,
            territory: Territory::new([HashRange::ALL].into_iter().collect()),
            given: Vec::new(),
            is_cleaning: true,
        }
    }

    /// Adds a new table with these changes.
    fn add(&mut self, changes: impl IntoIterator<Item = (impl AsRef<[u8]>, Option<Vec<u8>>)>) {
        self.add_while_giving(changes, None);
    }

    /// The same, but this range is given away in the middle, before the change with this
    /// number. Changes to keys that the store does not have are left out.
    fn add_while_giving(
        &mut self,
        changes: impl IntoIterator<Item = (impl AsRef<[u8]>, Option<Vec<u8>>)>,
        giving: Option<(usize, HashRange)>,
    ) {
        let clean = CommitNo(self.last_commit);
        let mut sorted = BTreeMap::new();
        for (number, (key, value)) in changes.into_iter().enumerate() {
            if let Some((at, range)) = giving
                && at == number
            {
                self.give(range);
            }
            let key = Key::from(key.as_ref());
            let hash = self.hasher.hash(&key);
            if !self.territory.own.contains(hash) {
                continue;
            }
            self.last_commit += 1;
            let commit_no = CommitNo(self.last_commit);
            self.model.insert(key.clone(), (commit_no, value.clone()));
            sorted.insert((hash, key), (commit_no, value));
        }
        self.add_table(sorted, CommitNo(clean.0 + 1), clean);
    }

    fn add_table(
        &mut self,
        sorted: BTreeMap<(KeyHash, Key), Newest>,
        first: CommitNo,
        clean: CommitNo,
    ) {
        if sorted.is_empty() {
            return;
        }
        let mut builder = Builder::new(&self.pages, first, true);
        for ((_, key), (commit_no, value)) in &sorted {
            let entry = Entry {
                kind: value.as_ref().map_or(Kind::Delete, |_| Kind::Put),
                data_type: &DataType::Block,
                bytes: value.as_deref().unwrap_or_default(),
            };
            let key = self.hasher.with_hashes(key);
            builder.add(&key, *commit_no, entry).unwrap();
        }
        let table = vec![builder.finish().unwrap()];
        let table = UnflushedTable::flush(table, &self.pages).unwrap().remove(0);
        self.tables.new.push(Part {
            table: Arc::new(table),
            start: Bound::START,
            clean,
            marks: Marks::default(),
        });
    }

    /// Gives a range to another store. From then on, all of its keys here are dead.
    fn give(&mut self, range: HashRange) {
        self.last_commit += 1;
        let commit = CommitNo(self.last_commit);
        self.territory.give(range, commit).unwrap();
        self.given.push((range, commit));
        for (key, newest) in &mut self.model {
            if range.contains(self.hasher.hash(key)) {
                *newest = (commit, None);
            }
        }
    }

    /// Takes a range from another store, with these values.
    fn take(&mut self, range: HashRange, values: impl IntoIterator<Item = (Key, Vec<u8>)>) {
        self.last_commit += 1;
        let commit = CommitNo(self.last_commit);
        self.territory.take(range).unwrap();
        let mut sorted = BTreeMap::new();
        for (key, value) in values {
            let hash = self.hasher.hash(&key);
            if range.contains(hash) {
                self.model
                    .insert(key.clone(), (commit, Some(value.clone())));
                sorted.insert((hash, key), (commit, Some(value)));
            }
        }
        self.add_table(sorted, commit, commit);
    }

    /// A random part of a range that the store has.
    fn random_range(&self, random: &mut Random) -> Option<HashRange> {
        let own = &self.territory.own;
        let range = own.iter().nth(random.below(own.iter().len().max(1)))?;
        let size = (range.last.0 - range.first.0) / [1, 2, 8, 64][random.below(4)];
        let first = range.first.0 + random.next() % (range.last.0 - range.first.0 - size).max(1);
        Some(HashRange {
            first: KeyHash(first),
            last: KeyHash(first + size),
        })
    }

    fn borders(&self) -> Borders {
        Borders {
            territory: Arc::new(self.territory.clone()),
            last_commit: CommitNo(self.last_commit),
            is_cleaning: self.is_cleaning,
            clearing: Arc::default(),
        }
    }

    fn pick(&self, everything: bool) -> Option<Step> {
        self.pick_for(if everything {
            Goal::Everything(CommitNo(self.last_commit))
        } else {
            Goal::Normal
        })
    }

    fn pick_for(&self, goal: Goal) -> Option<Step> {
        pick(&self.tables, &self.limits, goal, &self.borders())
    }

    fn run(&self, step: &Step) -> Result<Merged, Failure> {
        let mut files: Vec<_> = (0..self.threads)
            .map(|_| self.pages.open_file().unwrap())
            .collect();
        let is_closing = AtomicBool::new(false);
        let (borders, blocks) = (self.borders(), self.limits.table);
        let (pages, hasher) = (&self.pages, &self.hasher);
        step.run(&borders, pages, hasher, &mut files, blocks, &is_closing)
    }

    /// Does one step, and gives `false` if there is nothing to do.
    fn merge(&mut self, everything: bool) -> bool {
        let Some(step) = self.pick(everything) else {
            return false;
        };
        let finished = self.run(&step).unwrap();
        step.apply(&mut self.tables, finished);
        true
    }

    /// Forgets ranges as a store does. Afterwards, there must be no dead data that is not on
    /// the list.
    fn forget(&mut self) {
        let tables = &self.tables;
        self.territory
            .forget(|range, commit| tables.may_have(range, commit));
        self.check_dead();
    }

    /// Looks at every object that counts in a table that is not damaged.
    fn check_dead(&self) {
        let mut file = self.pages.open_file().unwrap();
        let given = |hash, given: &[(HashRange, CommitNo)]| {
            let with = given.iter().filter(|(range, _)| range.contains(hash));
            with.map(|(_, commit)| *commit).max()
        };
        for (part, end) in self.parts().filter(|(part, _)| !part.table.is_damaged()) {
            let cursor = Cursor::open(&part.table, &part.start, &self.hasher, &mut file);
            // It can be damaged without anybody having noticed.
            let Ok(mut cursor) = cursor else { continue };
            while let Some(now) = &mut cursor {
                let key = now.key();
                assert!(end.is_none_or(|end| !end.is_before(key.hash, key.key)));
                if !self.territory.own.contains(key.hash) {
                    let last = given(key.hash, &self.given).expect("it had this key once");
                    assert!(part.clean < last, "a table is not as clean as it says");
                    let listed = given(key.hash, &self.territory.given);
                    assert!(listed.is_some(), "old data was forgotten");
                }
                if !matches!(now.advance(&self.hasher, &mut file), Ok(true)) {
                    cursor = None;
                }
            }
        }
    }

    /// All tables, each with where it ends.
    fn parts(&self) -> impl Iterator<Item = (&Part, Option<&Bound>)> {
        let new = self.tables.new.iter().map(|part| (part, None));
        new.chain(self.tables.levels.iter().flat_map(|level| with_ends(level)))
    }

    /// Merges until there is nothing left to do.
    fn merge_all(&mut self, everything: bool) {
        while self.merge(everything) {}
        self.forget();
        assert!(self.pick(everything).is_none());
    }

    /// The change to a key that a read would find.
    fn find(&self, key: &HashedKey<'_>) -> Option<Newest> {
        self.try_find(key).unwrap()
    }

    fn try_find(&self, key: &HashedKey<'_>) -> Result<Option<Newest>, Error> {
        let mut file = self.pages.open_file().unwrap();
        let heads = Heads::new(usize::MAX);
        for table in self.tables.with_key(key) {
            if let Some(found) = table.get(key, &heads, &mut file)? {
                return Ok(Some((found.commit_no, found.stored.map(bytes_of))));
            }
        }
        Ok(None)
    }

    /// Reads every key, and some that do not exist.
    fn check(&self) {
        self.check_keys();
        for key in self.model.keys() {
            let missing = [key, &b"?"[..]].concat();
            assert_eq!(self.find(&self.hasher.with_hashes(&missing)), None);
        }
    }

    fn check_keys(&self) {
        assert_eq!(self.check_readable_keys(), 0);
    }

    /// Checks the keys that the store has, and gives how many are in a damaged block.
    fn check_readable_keys(&self) -> usize {
        let mut damaged = 0;
        for (key, expected) in &self.model {
            let key = self.hasher.with_hashes(key);
            if !self.territory.own.contains(key.hash) {
                continue;
            }
            let found = match self.try_find(&key) {
                Ok(found) => found,
                Err(Error::Damaged { .. }) => {
                    damaged += 1;
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            match &expected.1 {
                Some(_) => assert_eq!(found.as_ref(), Some(expected), "{key:?}"),
                // A delete may be gone, but the value may not be back.
                None => assert!(found.is_none_or(|(_, value)| value.is_none()), "{key:?}"),
            }
        }
        damaged
    }

    /// How many keys have a value.
    fn values(&self) -> usize {
        let values = self.model.values();
        values.filter(|(_, value)| value.is_some()).count()
    }

    /// Every slot that is in use belongs to a table.
    fn check_slots(&self) {
        let slots = self.parts().map(|(part, _)| part.table.place().size());
        assert_eq!(self.slots_in_use(), slots.map(slots_for).sum::<u64>());
    }

    fn slots_in_use(&self) -> u64 {
        testing::slots_in_use(&self.pages)
    }

    /// How many objects are in all tables together, older versions and deletes included.
    fn objects(&self) -> usize {
        let levels = self.tables.levels.iter().flatten();
        let parts = levels.chain(&self.tables.new);
        parts.map(|part| part.table.objects() as usize).sum()
    }

    fn level_size(&self, level: usize) -> u32 {
        let level = self.tables.levels.get(level).map_or(&[][..], Vec::as_slice);
        level.iter().map(|part| part.table.blocks()).sum()
    }
}

fn bytes_of(stored: Stored) -> Vec<u8> {
    match stored {
        Stored::Small(object) => object.bytes.to_vec(),
        Stored::Large(_) => panic!("there are no large values here"),
    }
}

fn random_changes(random: &mut Random, keys: usize) -> Vec<(Key, Option<Vec<u8>>)> {
    let count = 1 + random.below(60);
    let mut change = || {
        let number = random.below(keys);
        let key = match number % 6 {
            0 => joined(&[b"{group}", number.to_string().as_bytes()]),
            1 => joined(&[ODD_GROUP, &odd_key(number)]),
            2 | 3 => odd_key(number),
            _ => Key::from(number.to_string().as_bytes()),
        };
        let size = random.below(1500);
        (key, (!random.chance(25)).then(|| random.bytes(size)))
    };
    (0..count).map(|_| change()).collect()
}

#[test]
fn merging_never_changes_what_is_found() {
    let mut most_levels = 0;
    for seed in 0..60 {
        let mut random = Random(seed);
        let mut bench = Bench::new(SMALL);
        bench.threads = 1 + random.below(4);
        let keys = [20, 300, 3000][random.below(3)];
        for _ in 0..60 {
            let changes = random_changes(&mut random, keys);
            bench.add(changes);
            let everything = random.chance(5);
            for _ in 0..random.below(6) {
                bench.merge(everything);
            }
            most_levels = most_levels.max(bench.tables.levels.len());
        }
        bench.check();
        while bench.merge(false) {}
        bench.check();

        // Now only the newest changes are left, and no deletes.
        while bench.merge(true) {}
        bench.check();
        assert_eq!((bench.tables.levels.len(), bench.tables.new.len()), (1, 0));
        assert_eq!(bench.objects(), bench.values(), "seed {seed}");
    }
    assert!(most_levels >= 3, "{most_levels}");
}

/// Most of the data is in the deepest level, so old values never take much space, and
/// each step needs little.
#[test]
fn levels_have_the_right_sizes() {
    let mut random = Random(1);
    let mut bench = Bench::new(SMALL);
    let mut next = 0;
    let mut largest_step = 0;
    for _ in 0..500 {
        // Every second change replaces an older value.
        let changes: Vec<_> = (0..40)
            .map(|at| {
                next += at % 2;
                let number = if at % 2 == 0 {
                    random.below(next + 1)
                } else {
                    next
                };
                (format!("{number}"), Some(random.bytes(500)))
            })
            .collect();
        bench.add(changes);
        while let Some(step) = bench.pick(false) {
            let before = bench.slots_in_use();
            let finished = bench.run(&step).unwrap();
            largest_step = largest_step.max(bench.slots_in_use() - before);
            step.apply(&mut bench.tables, finished);
        }

        assert!(bench.tables.new.len() < SMALL.new_tables);
        let deepest = f64::from(bench.level_size(0));
        for level in 1..bench.tables.levels.len() {
            let wanted = deepest / f64::from(SMALL.ratio).powi(i32::try_from(level).unwrap());
            assert!(f64::from(bench.level_size(level)) <= wanted);
        }
    }
    let sizes: Vec<_> = (0..5).map(|level| bench.level_size(level)).collect();
    println!("{sizes:?} blocks, at most {largest_step} slots for a step");
    assert!(
        sizes[0] > 1000 && sizes[2] > 20 && sizes[4] == 0,
        "{sizes:?}"
    );
    // With a ratio of 3, the levels above the deepest one have at most half of its size.
    let values: usize = bench.model.values().map(|_| 1).sum();
    assert!(
        bench.objects() < values * 8 / 5,
        "{} {values}",
        bench.objects()
    );
    // 60 blocks of new tables and 30 of the deeper level, in slots of 16 blocks that are
    // not all full.
    assert!((3..=16).contains(&largest_step), "{largest_step}");
    bench.check();
}

/// Deletes are small, but they have to free the space of large values soon.
#[test]
fn deletes_free_space_by_themselves() {
    let mut random = Random(1);
    let limits = Limits {
        smallest_level: 100,
        table: 50,
        ..SMALL
    };
    let mut bench = Bench::new(limits);
    let key = |number: usize| format!("large{number}");
    for tables in 0..30 {
        bench.add((0..5).map(|at| (key(tables * 5 + at), Some(random.bytes(20_000)))));
        while bench.merge(false) {}
    }
    let full = bench.slots_in_use();
    assert!(full > 40, "{full}");
    // One table with 135 deletes takes only three blocks.
    bench.add((0..135).map(|number| (key(number), None)));
    while bench.merge(false) {}
    bench.check();
    let left = bench.slots_in_use();
    assert!(left < full / 3, "{left} of {full} slots");
}

/// A large key group is split between tables, although all of its keys have the same hash.
#[test]
fn a_key_group_can_be_larger_than_a_table() {
    let text = |number: usize| joined(&[b"{group}", number.to_string().as_bytes()]);
    let odd = |number: usize| joined(&[ODD_GROUP, &odd_key(number)]);
    for key in [text, odd] {
        let mut random = Random(1);
        let mut bench = Bench::new(SMALL);
        for round in 0..40 {
            let keys = (0..50).map(|number| key(number * 40 + round));
            bench.add(keys.map(|key| (key, Some(random.bytes(300)))));
            while bench.merge(false) {}
        }
        bench.check();
        while bench.merge(true) {}
        bench.check();
        let parts = &bench.tables.levels[0];
        assert!(parts.len() > 10, "{}", parts.len());
        assert!(parts[1..].iter().all(|part| part.start.key.is_some()));
        // Each key is in one table only, so finding it takes one read.
        for key in bench.model.keys() {
            let key = bench.hasher.with_hashes(key);
            assert_eq!(bench.tables.with_key(&key).count(), 1);
        }
    }
}

impl Bench {
    /// Flips a byte in the first block of this table.
    fn damage(&self, part: &Part) {
        let position = usize::try_from(testing::position(part.table.place(), 0)).unwrap();
        let mut bytes = self.disk.read(PAGES);
        bytes[position + 1000] ^= 1;
        self.disk.overwrite(PAGES, &bytes);
    }

    /// Merges until there is nothing left to do, and gives how often damage was found.
    fn merge_around_damage(&mut self, everything: bool) -> usize {
        let mut failed = 0;
        let mut steps = 0;
        while let Some(step) = self.pick(everything) {
            steps += 1;
            assert!(steps < 10_000, "it does not end");
            match self.run(&step) {
                Ok(merged) => step.apply(&mut self.tables, merged),
                Err(Failure::Read(Error::Damaged { .. })) => {
                    failed += 1;
                    assert!(failed < 10, "it is tried again and again");
                }
                Err(error) => panic!("{error:?}"),
            }
        }
        failed
    }
}

/// Keys in a damaged table cannot be merged any more. All others can, wherever it is.
#[test]
fn merging_goes_on_around_a_damaged_table() {
    let mut random = Random(1);
    let key = |number: usize| format!("{number}");
    // Small stores have only one level. New tables go right to the damaged one there.
    let one_level = Limits {
        smallest_level: 10_000,
        ..SMALL
    };
    for (limits, place) in [SMALL, one_level]
        .into_iter()
        .flat_map(|limits| [0, 1, 2, 3].map(|place| (limits, place)))
    {
        let mut bench = Bench::new(limits);
        for table in 0..40 {
            bench.add((0..20).map(|at| (key(table * 20 + at), Some(random.bytes(1000)))));
            while bench.merge(false) {}
        }
        while bench.merge(true) {}
        let damaged = if place < 3 {
            // The first, one in the middle, or the last table of the only level.
            let level = &bench.tables.levels[0];
            level[place * (level.len() - 1) / 2].clone()
        } else {
            // One that is not in a level yet.
            bench.add((0..20).map(|number| (key(number), Some(random.bytes(1000)))));
            bench.tables.new[0].clone()
        };
        bench.damage(&damaged);

        let mut failed = 0;
        let mut most_new = 0;
        for round in 0..5 {
            for table in 0..40 {
                bench.add((0..20).map(|at| (key(table * 20 + at), Some(random.bytes(1000)))));
                failed += bench.merge_around_damage(false);
                most_new = most_new.max(bench.tables.new.len());
            }
            // Everything has a newer value by now, so all of it can be read.
            bench.check_keys();
            if round == 2 {
                failed += bench.merge_around_damage(true);
                bench.check_keys();
            }
        }
        // It was tried once, and never again.
        assert_eq!(failed, 1, "place {place}");
        let owner = damaged.table.owner();
        let mut parts = bench.tables.levels.iter().flatten();
        assert!(parts.any(|part| part.table.owner() == owner));
        assert!(most_new <= SMALL.new_tables, "place {place}: {most_new}");
        // Old values are still removed, except next to the damage. A damaged new table has
        // keys from everywhere, so what is older stays below it.
        failed += bench.merge_around_damage(true);
        assert_eq!(failed, 1);
        let most = if place == 3 { 1700 } else { 1000 };
        assert!(bench.objects() < most, "place {place}: {}", bench.objects());
    }
}

/// Damage in an upper level blocks only its own range. The level above it stays as small as
/// it should be.
#[test]
fn a_damaged_range_does_not_grow() {
    let mut random = Random(1);
    let limits = Limits { ratio: 4, ..SMALL };
    let mut bench = Bench::new(limits);
    let add = |bench: &mut Bench, random: &mut Random| {
        let changes: Vec<_> = (0..40)
            .map(|_| (format!("{}", random.below(9000)), Some(random.bytes(300))))
            .collect();
        bench.add(changes);
        bench.merge_around_damage(false)
    };
    for _ in 0..600 {
        add(&mut bench, &mut random);
    }
    let sizes = |bench: &Bench| [0, 1, 2].map(|level| bench.level_size(level));
    let before = sizes(&bench);
    assert!(before[2] > 20, "{before:?}");
    // One in the middle of the second level.
    let level = &bench.tables.levels[1];
    let damaged = level[level.len() / 2].clone();
    bench.damage(&damaged);
    let mut failed = 0;
    for _ in 0..1500 {
        failed += add(&mut bench, &mut random);
    }
    assert_eq!(failed, 1);
    let after = sizes(&bench);
    println!("{before:?} blocks before the damage, {after:?} after it");
    assert!(after[2] < 3 * before[2], "{before:?} {after:?}");
}

/// Bringing everything down rewrites each deeper table about once, however many levels there
/// are and however few keys come down.
#[test]
fn merging_everything_writes_little_more_than_the_store() {
    let mut random = Random(1);
    let limits = Limits {
        new_tables: 3,
        ratio: 4,
        smallest_level: 30,
        table: 10,
        new_together: 60,
        step: 40,
    };
    let mut bench = Bench::new(limits);
    let mut next = 0;
    for _ in 0..700 {
        let changes: Vec<_> = (0..40)
            .map(|_| {
                next += 1;
                (format!("{next}"), Some(random.bytes(500)))
            })
            .collect();
        bench.add(changes);
        while bench.merge(false) {}
    }
    assert!(bench.tables.levels.len() >= 4);
    // One key in every tenth table or so.
    for keys in [2000, 20] {
        let size: u32 = (0..5).map(|level| bench.level_size(level)).sum();
        bench.add((0..keys).map(|number| (format!("{}", number * 13), Some(vec![1; 500]))));
        let mut written = 0;
        while let Some(step) = bench.pick(true) {
            let merged = bench.run(&step).unwrap();
            let blocks = merged.finished.iter().map(|part| part.table.blocks());
            written += blocks.sum::<u32>();
            step.apply(&mut bench.tables, merged);
        }
        println!("{keys} keys: wrote {written} blocks, the store has {size}");
        let most = if keys == 20 { size / 4 } else { size * 5 / 2 };
        assert!(written <= most, "{keys} keys: {written} of {size}");
        assert_eq!((bench.tables.levels.len(), bench.tables.new.len()), (1, 0));
        assert_eq!(bench.objects(), bench.model.len());
    }
    bench.check_keys();
}

#[test]
fn closing_interrupts_a_step() {
    let mut bench = Bench::new(SMALL);
    for table in 0..3 {
        bench.add((0..50).map(|number| (format!("{table}-{number}"), Some(vec![1; 1000]))));
    }
    let before = bench.slots_in_use();
    let step = bench.pick(false).unwrap();
    let result = step.run(
        &bench.borders(),
        &bench.pages,
        &bench.hasher,
        &mut [bench.pages.open_file().unwrap()],
        SMALL.table,
        &AtomicBool::new(true),
    );
    assert!(matches!(result, Err(Failure::Interrupted)));
    assert_eq!(bench.slots_in_use(), before);
    bench.check();
}

#[test]
fn slices_cover_everything_once() {
    let bound = |hash, key: Option<&[u8]>| Bound {
        hash: KeyHash(hash),
        key: key.map(Into::into),
    };
    for (start, end, count, expected) in [
        (Bound::START, None, 4, 4),
        (Bound::START, None, 0, 1),
        (bound(1000, Some(b"a")), Some(bound(1010, None)), 3, 3),
        // There is not enough room between these, as in one large key group.
        (bound(5, None), Some(bound(6, None)), 4, 1),
        (bound(5, Some(b"a")), Some(bound(5, Some(b"b"))), 4, 1),
        (bound(u64::MAX, None), None, 4, 1),
    ] {
        let whole = Slice {
            start: start.clone(),
            end: end.clone(),
        };
        let slices = whole.split(count, None);
        assert_eq!(slices.len(), expected);
        assert_eq!(
            (&slices[0].start, &slices[expected - 1].end),
            (&start, &end)
        );
        for pair in slices.windows(2) {
            assert_eq!(pair[0].end.as_ref(), Some(&pair[1].start));
            assert!(pair[0].start < pair[1].start);
        }
    }
}

/// Compares with looking at every part.
#[test]
fn overlapping_parts_are_found() {
    let mut bench = Bench::new(SMALL);
    bench.add([("a".to_owned(), None)]);
    let part = bench.tables.new[0].clone();
    let bound = |hash| Bound {
        hash: KeyHash(hash),
        key: None,
    };
    let level: Vec<_> = [10, 20, 30, 40]
        .map(|start| Part {
            table: Arc::clone(&part.table),
            start: bound(start),
            clean: CommitNo(0),
            marks: Marks::default(),
        })
        .into();
    for start in 0..50 {
        for end in (start + 1..=50).map(Some).chain([None]) {
            let expected: Vec<_> = (0..4)
                .filter(|at| {
                    // The first part also takes over what is before it.
                    let from = [0, 20, 30, 40][*at];
                    let to = [20, 30, 40, u64::MAX][*at];
                    from < end.unwrap_or(u64::MAX) && start < to
                })
                .collect();
            let found = overlap(&level, &bound(start), end.map(bound).as_ref());
            let is_before_all = end.is_some_and(|end| end <= 10);
            if is_before_all {
                assert!(found.is_empty());
            } else {
                assert_eq!(found.collect::<Vec<_>>(), expected, "{start} {end:?}");
            }
        }
    }
    assert!(overlap(&[], &bound(3), None).is_empty());
}

/// Ranges are given away and taken back at random points, also in the middle of what one
/// table has. Every key that the store has keeps its newest value, and nothing else is left
/// in the end.
#[test]
fn data_that_was_given_away_goes_away() {
    let [mut most_levels, mut given, mut taken] = [0; 3];
    for seed in 0..120 {
        let mut random = Random(seed);
        let mut bench = Bench::new(SMALL);
        bench.threads = 1 + random.below(4);
        let keys = [20, 300, 3000][random.below(3)];
        for _ in 0..50 {
            let changes = random_changes(&mut random, keys);
            let range = bench.random_range(&mut random);
            let range = range.filter(|_| random.chance(15));
            given += usize::from(range.is_some());
            let giving = range.map(|range| (random.below(changes.len()), range));
            bench.add_while_giving(changes, giving);
            if let Some((range, _)) = bench.given.get(random.below(20)).copied()
                && bench.territory.can_take(range).is_ok()
            {
                let values = random_changes(&mut random, keys).into_iter();
                bench.take(range, values.filter_map(|(key, value)| Some((key, value?))));
                taken += 1;
            }
            bench.is_cleaning = random.chance(50);
            let everything = random.chance(10);
            for _ in 0..random.below(6) {
                bench.merge(everything);
                if random.chance(50) {
                    bench.forget();
                }
            }
            bench.check_slots();
            most_levels = most_levels.max(bench.tables.levels.len());
        }
        bench.check();
        bench.is_cleaning = random.chance(50);
        let everything = !bench.is_cleaning || random.chance(50);
        bench.merge_all(everything);
        assert_eq!(bench.territory.given, [], "seed {seed}");
        bench.check();
        bench.check_slots();

        bench.merge_all(true);
        bench.check();
        bench.check_slots();
        assert_eq!(bench.objects(), bench.values(), "seed {seed}");
    }
    println!("{most_levels} levels, {given} ranges given away, {taken} taken back");
    assert!(most_levels >= 3 && given > 500 && taken > 200);
}

/// A store with several levels, whose tables are all clean.
fn with_levels(random: &mut Random) -> Bench {
    let mut bench = Bench::new(SMALL);
    for _ in 0..150 {
        bench.add((0..40).map(|_| (format!("{}", random.below(4000)), Some(random.bytes(300)))));
        bench.merge_all(false);
    }
    assert!(bench.tables.levels.len() >= 3);
    bench
}

fn range(first: u64, last: u64) -> HashRange {
    HashRange {
        first: KeyHash(first),
        last: KeyHash(last),
    }
}

impl Bench {
    fn owners(&self) -> BTreeSet<u64> {
        self.parts().map(|(part, _)| part.table.owner().0).collect()
    }

    /// Where the tables of each level start.
    fn starts(&self) -> Vec<Vec<Bound>> {
        let levels = self.tables.levels.iter();
        let starts = levels.map(|level| level.iter().map(|part| part.start.clone()));
        starts.map(Iterator::collect).collect()
    }
}

/// Tables without anything from the store's own ranges are not even opened.
#[test]
fn dead_tables_are_only_dropped() {
    let mut random = Random(1);
    let mut bench = with_levels(&mut random);
    let given = range(u64::MAX / 4, u64::MAX / 4 * 3);
    bench.give(given);
    bench.is_cleaning = false;
    let is_inside = |part: &Part, end: Option<&Bound>| {
        given.contains(part.start.hash) && end.is_some_and(|end| given.contains(end.hash))
    };
    let parts: Vec<_> = bench.parts().collect();
    let dead = parts.iter().filter(|(part, end)| is_inside(part, *end));
    let dead: BTreeSet<_> = dead.map(|(part, _)| part.table.owner().0).collect();
    assert!(dead.len() > 10 && dead.len() < parts.len() - 5);
    // Damage does not matter.
    let damaged = parts.iter().find(|(part, end)| is_inside(part, *end));
    bench.damage(damaged.unwrap().0);
    drop(parts);

    let before = bench.owners();
    for goal in [Goal::Normal, Goal::FreeSpace, Goal::Everything(CommitNo(1))] {
        let step = bench.pick_for(goal).unwrap();
        assert_eq!(step.from.len(), dead.len(), "{goal:?}");
    }
    let step = bench.pick(false).unwrap();
    let steps = bench.disk.steps();
    // Without a file, it cannot read anything.
    let (borders, closing) = (bench.borders(), AtomicBool::new(false));
    let merged = step.run(&borders, &bench.pages, &bench.hasher, &mut [], 10, &closing);
    let merged = merged.unwrap();
    let removed = step
        .changes(&merged)
        .into_iter()
        .map(|change| match change {
            Change::RemoveTable(OwnerId(owner)) => owner,
            change => panic!("{change:?}"),
        });
    assert_eq!(removed.collect::<BTreeSet<_>>(), dead);
    step.apply(&mut bench.tables, merged);
    assert_eq!(bench.disk.steps(), steps);
    assert_eq!(bench.owners(), &before - &dead);
    bench.check();
    bench.check_slots();
}

/// A store that has nothing left drops everything, new tables too.
#[test]
fn a_store_without_ranges_drops_everything() {
    let mut random = Random(1);
    let mut bench = with_levels(&mut random);
    bench.add([("a".to_owned(), Some(vec![1; 100]))]);
    bench.give(HashRange::ALL);
    bench.is_cleaning = false;
    assert!(bench.merge(false));
    bench.forget();
    assert_eq!((bench.tables.count(), bench.slots_in_use()), (0, 0));
    assert_eq!(bench.territory, Territory::default());
}

/// Rewriting tables only to get rid of dead data can be put off.
#[test]
fn nothing_is_cleaned_while_that_is_off() {
    let mut random = Random(1);
    let mut bench = with_levels(&mut random);
    bench.is_cleaning = false;
    // Each of these is only a small part of a table.
    for part in 1..5 {
        let first = u64::MAX / 5 * part;
        bench.give(range(first, first + u64::MAX / 2000));
    }
    // This one is not clean either.
    let changes = random_changes(&mut random, 4000);
    let own = bench.random_range(&mut random).unwrap();
    bench.add_while_giving(changes, Some((1, range(own.first.0, own.first.0 + 1000))));

    let before = bench.owners();
    assert!(!bench.merge(false));
    bench.forget();
    assert_eq!(bench.territory.given.len(), 5);
    // A full store needs the space, and someone who wants everything to be merged gets that.
    for goal in [
        Goal::FreeSpace,
        Goal::Everything(CommitNo(bench.last_commit)),
    ] {
        assert!(bench.pick_for(goal).is_some());
    }

    // The new table is merged, although there is only one.
    bench.is_cleaning = true;
    let step = bench.pick(false).unwrap();
    assert_eq!(step.from[0].start, Bound::START);
    let top = step.level;
    let merged = bench.run(&step).unwrap();
    step.apply(&mut bench.tables, merged);
    assert!(bench.tables.new.is_empty());
    // The others stay where they are.
    let starts = bench.starts();
    while let Some(step) = bench.pick(false) {
        assert!((step.from.len(), step.into.len()) == (1, 0) && step.level <= top);
        let merged = bench.run(&step).unwrap();
        assert!(
            merged
                .finished
                .iter()
                .all(|part| part.clean == bench.borders().last_commit)
        );
        step.apply(&mut bench.tables, merged);
        assert_eq!(bench.starts(), starts);
    }
    let same = bench.owners().intersection(&before).count();
    assert!(same > before.len() / 2, "{same} of {}", before.len());
    bench.forget();
    assert_eq!(bench.territory.given, []);
    bench.check();
    bench.check_slots();
}

/// Someone waits until everything from before is merged. More ranges are given away all the
/// time, and that must not keep it from ending.
#[test]
fn merging_everything_ends_while_ranges_are_given_away() {
    let mut random = Random(1);
    let mut bench = with_levels(&mut random);
    let tables = bench.tables.count();
    bench.is_cleaning = false;
    let first = range(1 << 60, 1 << 61);
    bench.give(first);
    let last = CommitNo(bench.last_commit);
    let goal = Goal::Everything(last);
    let mut steps = 0;
    while let Some(step) = bench.pick_for(goal) {
        let merged = bench.run(&step).unwrap();
        step.apply(&mut bench.tables, merged);
        // This makes one more table in each level dirty.
        let own = bench.random_range(&mut random).unwrap();
        let given = range(own.first.0, own.last.0.min(own.first.0 + (1 << 50)));
        let changes = random_changes(&mut random, 4000);
        bench.add_while_giving(changes, Some((1, given)));
        steps += 1;
        assert!(steps < 2 * tables, "it does not end");
    }
    println!("{steps} steps for {tables} tables");
    // Nothing from the first range is left, but the others are still waiting.
    assert!(!bench.tables.may_have(first, last));
    bench.forget();
    assert!(!bench.territory.given.is_empty());
    bench.check();
}

/// Damaged tables stay as they are, together with the ranges that they can have data from.
/// Everything else goes on.
#[test]
fn damage_does_not_keep_dead_data_elsewhere() {
    let [mut still_listed, mut forgotten, mut unreadable] = [0; 3];
    for seed in 0..60 {
        let mut random = Random(seed);
        let mut bench = Bench::new(SMALL);
        let mut found = 0;
        let mut damaged = BTreeMap::new();
        for round in 0..60 {
            let changes = random_changes(&mut random, 2000);
            let range = bench.random_range(&mut random);
            let range = range.filter(|_| random.chance(20));
            let giving = range.map(|range| (random.below(changes.len()), range));
            bench.add_while_giving(changes, giving);
            let count = bench.parts().count();
            if round > 20 && count > 0 && random.chance(10) {
                let part = bench.parts().nth(random.below(count)).unwrap().0.clone();
                bench.damage(&part);
                damaged.insert(part.table.owner().0, part.clean);
            }
            bench.is_cleaning = random.chance(50);
            found += bench.merge_around_damage(random.chance(10));
            bench.forget();
        }
        bench.is_cleaning = true;
        found += bench.merge_around_damage(random.chance(50));
        assert!(found <= damaged.len(), "it is tried again and again");
        bench.forget();
        unreadable += bench.check_readable_keys();
        bench.check_slots();

        // Whatever is still listed is there because of damage.
        for level in std::iter::once(&bench.tables.new).chain(&bench.tables.levels) {
            let mut is_after_damage = false;
            for (part, end) in with_ends(level) {
                let is_damaged = part.table.is_damaged();
                let mut given = bench.territory.given.iter();
                if given.any(|&(range, commit)| part.may_have(end, range, commit)) {
                    let has_to_stay = is_after_damage && bench.borders().is_dead(part, end);
                    assert!(is_damaged || has_to_stay, "seed {seed}");
                }
                if is_damaged {
                    assert_eq!(part.clean, damaged[&part.table.owner().0]);
                }
                is_after_damage = is_damaged;
            }
        }
        still_listed += bench.territory.given.len();
        forgotten += bench.given.len() - bench.territory.given.len();
    }
    println!("{still_listed} ranges still listed, {forgotten} not, {unreadable} keys unreadable");
    assert!(still_listed > 20 && forgotten > 200 && unreadable > 20);
}

/// If the table after a damaged one went away, the damaged one would take over its range, and
/// nothing could be merged there any more.
#[test]
fn the_table_after_a_damaged_one_stays() {
    let mut random = Random(1);
    let mut bench = with_levels(&mut random);
    bench.merge_all(true);
    let level = bench.tables.levels[0].clone();
    let at = level.len() / 2;
    bench.damage(&level[at]);
    let mut file = bench.pages.open_file().unwrap();
    let opened = Cursor::open(&level[at].table, &level[at].start, &bench.hasher, &mut file);
    assert!(opened.is_err() && level[at].table.is_damaged());

    // All of the next three tables.
    let [first, next] = [1, 4].map(|after| level[at + after].start.hash.0);
    bench.give(range(first, next - 1));
    assert_eq!(bench.merge_around_damage(false), 0);
    assert_eq!(bench.merge_around_damage(true), 0);
    let owners = |level: &[Part]| -> Vec<_> {
        let owners = level.iter().map(|part| part.table.owner().0);
        owners.collect()
    };
    let mut expected = owners(&level);
    expected.drain(at + 2..at + 4);
    assert_eq!(owners(&bench.tables.levels[0]), expected);
    bench.forget();
    assert_eq!(bench.territory.given.len(), 1);

    // If the damaged one is given away as well, everything can go.
    let start = level[at].start.hash.0;
    bench.give(range(start, first - 1));
    assert_eq!(bench.merge_around_damage(false), 0);
    expected.drain(at..at + 2);
    assert_eq!(owners(&bench.tables.levels[0])[at..], expected[at..]);
    drop(level);
    bench.forget();
    assert_eq!(bench.territory.given, []);
    bench.check();
    bench.check_slots();
}
