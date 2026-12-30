//! Merging is checked against a map with the newest change to every key.

use std::collections::BTreeMap;

use super::*;
use crate::stored::Stored;
use crate::table::{Entry, Heads};
use staticdb_files::PAGES;
use staticdb_files::fake::FakeDisk;
use staticdb_files::testing::{self, SLOT, slots_for};
use staticdb_types::testing::{ODD_GROUP, Random, in_group, odd_key};
use staticdb_types::{HashedKey, Key, KeyHash};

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
        }
    }

    /// Adds a new table with these changes.
    fn add(&mut self, changes: impl IntoIterator<Item = (impl AsRef<[u8]>, Option<Vec<u8>>)>) {
        let first = CommitNo(self.last_commit + 1);
        let mut sorted = BTreeMap::new();
        for (key, value) in changes {
            let key = Key::from(key.as_ref());
            self.last_commit += 1;
            let commit_no = CommitNo(self.last_commit);
            self.model.insert(key.clone(), (commit_no, value.clone()));
            sorted.insert((self.hasher.hash(&key), key), (commit_no, value));
        }
        let mut builder = Builder::new(&self.pages, first, true);
        for ((_, key), (commit_no, value)) in &sorted {
            let entry = Entry {
                kind: value.as_ref().map_or(Kind::Delete, |_| Kind::Put),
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
            marks: Marks::default(),
        });
    }

    fn pick(&self, everything: bool) -> Option<Step> {
        self.pick_for(if everything {
            Goal::Everything(CommitNo(self.last_commit))
        } else {
            Goal::Normal
        })
    }

    fn pick_for(&self, goal: Goal) -> Option<Step> {
        pick(&self.tables, &self.limits, goal)
    }

    fn run(&self, step: &Step) -> Result<Merged, Failure> {
        let mut files: Vec<_> = (0..self.threads)
            .map(|_| self.pages.open_file().unwrap())
            .collect();
        let is_closing = AtomicBool::new(false);
        let (clearing, blocks) = (Clearing::default(), self.limits.table);
        let (pages, hasher) = (&self.pages, &self.hasher);
        step.run(&clearing, pages, hasher, &mut files, blocks, &is_closing)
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

    /// Checks all keys, and gives how many are in a damaged block.
    fn check_readable_keys(&self) -> usize {
        let mut damaged = 0;
        for (key, expected) in &self.model {
            let key = self.hasher.with_hashes(key);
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
        let slots = self.tables.all().map(|part| part.table.place().size());
        assert_eq!(self.slots_in_use(), slots.map(slots_for).sum::<u64>());
    }

    fn slots_in_use(&self) -> u64 {
        testing::slots_in_use(&self.pages)
    }

    /// How many objects are in all tables together, older versions and deletes included.
    fn objects(&self) -> usize {
        let parts = self.tables.all();
        parts.map(|part| part.table.objects() as usize).sum()
    }

    fn level_size(&self, level: usize) -> u32 {
        let level = self.tables.levels.get(level).map_or(&[][..], Vec::as_slice);
        level.iter().map(|part| part.table.blocks()).sum()
    }
}

fn bytes_of(stored: Stored) -> Vec<u8> {
    match stored {
        Stored::Small(bytes) => bytes.to_vec(),
        Stored::Large(_) => panic!("there are no large values here"),
    }
}

fn random_changes(random: &mut Random, keys: usize) -> Vec<(Key, Option<Vec<u8>>)> {
    let count = 1 + random.below(60);
    let mut change = || {
        let number = random.below(keys);
        let key = match number % 6 {
            0 => in_group("group", number.to_string()),
            1 => in_group(ODD_GROUP, odd_key(number)),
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
            bench.check_slots();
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
    let text = |number: usize| in_group("group", number.to_string());
    let odd = |number: usize| in_group(ODD_GROUP, odd_key(number));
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
    /// Flips a byte in a block of this table.
    fn damage(&self, part: &Part, block: u32) {
        let at = u64::from(block) * BLOCK as u64;
        let position = usize::try_from(testing::position(part.table.place(), at)).unwrap();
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
        bench.damage(&damaged, 0);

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

/// Merging does not need the filter, and the new tables have no damage any more.
#[test]
fn merging_replaces_a_table_with_a_damaged_filter() {
    let mut bench = Bench::new(SMALL);
    bench.add((0..5000).map(|number| (format!("{number}"), Some(vec![1; 10]))));
    let part = bench.tables.new[0].clone();
    // The last block is the footer, and the one before has nothing but filter.
    bench.damage(&part, part.table.blocks() - 2);
    assert_eq!(bench.merge_around_damage(true), 0);
    assert!(!part.table.is_damaged() && bench.tables.new.is_empty());
    let mut file = bench.pages.open_file().unwrap();
    for part in bench.tables.all() {
        let result = file.read(part.table.place(), 0, part.table.place().size(), |_| ());
        result.unwrap();
    }
    bench.check_keys();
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
    bench.damage(&damaged, 0);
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

/// A step looks into the same tables many times and on several threads.
#[test]
fn a_step_reads_the_head_of_each_table_once() {
    let limits = Limits {
        smallest_level: 100,
        new_together: 100,
        step: 100,
        ..SMALL
    };
    let mut bench = Bench::new(limits);
    let changes = |count: usize| (0..count).map(|key| (key.to_string(), Some(vec![1; 1000])));
    bench.add(changes(200));
    while bench.merge(true) {}
    for _ in 0..4 {
        bench.add(changes(50));
    }
    bench.threads = 4;
    let step = bench.pick(false).unwrap();
    assert_eq!((step.from.len(), step.into.len()), (4, 5));
    bench.run(&step).unwrap();
    let parts = step.from.iter().chain(&step.into);
    let reads = parts.map(|part| part.table.head_reads.load(atomic::Ordering::Relaxed));
    assert_eq!(reads.collect::<Vec<_>>(), [1; 9]);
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
        &Clearing::default(),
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

/// Someone waits until everything from before is merged. More comes all the time, and that must not
/// keep it from ending.
#[test]
fn merging_everything_ends_while_more_is_added() {
    let mut random = Random(1);
    let mut bench = Bench::new(SMALL);
    for _ in 0..150 {
        bench.add(random_changes(&mut random, 4000));
        while bench.merge(false) {}
    }
    assert!(bench.tables.levels.len() >= 3);
    bench.add(random_changes(&mut random, 4000));
    let tables = bench.tables.count();
    let last = CommitNo(bench.last_commit);
    let mut steps = 0;
    while let Some(step) = bench.pick_for(Goal::Everything(last)) {
        let merged = bench.run(&step).unwrap();
        step.apply(&mut bench.tables, merged);
        bench.add(random_changes(&mut random, 4000));
        steps += 1;
        assert!(steps < 2 * tables, "it does not end");
    }
    println!("{steps} steps for {tables} tables");
    // All that is above the deepest level came later.
    let above = bench.tables.levels.iter().skip(1).flatten();
    let mut above = above.chain(&bench.tables.new);
    assert!(above.all(|part| part.table.first_commit() > last));
    assert!(bench.tables.new.len() >= steps);
    bench.check();
}

/// Tables are damaged at random. Each of them is tried once at most, and everything else goes on.
#[test]
fn damage_anywhere_is_left_alone() {
    let [mut damaged, mut found, mut unreadable] = [0; 3];
    for seed in 0..60 {
        let mut random = Random(seed);
        let mut bench = Bench::new(SMALL);
        for round in 0..60 {
            bench.add(random_changes(&mut random, 2000));
            if round > 20 && random.chance(10) {
                let count = bench.tables.count();
                let part = bench.tables.all().nth(random.below(count)).unwrap().clone();
                bench.damage(&part, 0);
                damaged += usize::from(!part.table.is_damaged());
            }
            found += bench.merge_around_damage(random.chance(10));
            assert!(found <= damaged, "it is tried again and again");
        }
        found += bench.merge_around_damage(random.chance(50));
        assert!(found <= damaged, "it is tried again and again");
        unreadable += bench.check_readable_keys();
        bench.check_slots();
    }
    println!("{damaged} damaged, {found} found by merging, {unreadable} keys unreadable");
    assert!(damaged > 100 && found > 50 && unreadable > 20);
}
