//! Tables are checked against the sorted list of objects that they were made from.

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::manifest::{Change, Manifest};
use staticdb_files::fake::{FakeDisk, Fault};
use staticdb_files::testing::{self, SLOT, slots_for, slots_in_use};
use staticdb_files::{Disk, PAGES, Pages, SaveError, WriteError};
use staticdb_types::testing::{ODD_GROUP, Random, all_kinds_of_keys, in_group, joined, odd_key};
use staticdb_types::{Key, KeyHash, KeyHasher, write_short};

const FIRST: CommitNo = CommitNo(1000);
const NO_LIMIT: usize = usize::MAX;

type Objects = BTreeMap<(KeyHash, Key), Found>;
/// Gives a random key length and value length.
type Sizes = fn(&mut Random) -> (usize, usize);

fn hasher() -> KeyHasher {
    KeyHasher::new([7; 16])
}

fn new_pages(disk: &FakeDisk) -> Pages {
    Pages::create(disk, 1).unwrap();
    Pages::open(Arc::new(disk.clone()), 1, 16 * SLOT).unwrap()
}

/// The page file for reading.
fn disk_file(disk: &FakeDisk) -> PageFile {
    let pages = Pages::open(Arc::new(disk.clone()), 1, 16 * SLOT).unwrap();
    pages.open_file().unwrap()
}

fn build(pages: &Pages, objects: &Objects) -> Result<Arc<Table>, WriteError> {
    build_with(pages, objects, true)
}

fn build_with(
    pages: &Pages,
    objects: &Objects,
    has_filter: bool,
) -> Result<Arc<Table>, WriteError> {
    let hasher = hasher();
    let write = || {
        let mut builder = Builder::new(pages, FIRST, has_filter);
        for ((_, key), found) in objects {
            let mut place = [0; _];
            let entry = Entry::new(found.stored.as_ref(), &mut place);
            builder.add(&hasher.with_hashes(key), found.commit_no, entry)?;
        }
        builder.finish()
    };
    let table = write().map_err(WriteError::Write)?;
    let mut tables = UnflushedTable::flush(vec![table], pages)?;
    Ok(Arc::new(tables.remove(0)))
}

/// Everything in a table from a place on, in order.
fn scan(table: &Arc<Table>, start: &Bound, file: &mut PageFile) -> Vec<(Key, Found)> {
    let hasher = hasher();
    let mut all = Vec::new();
    let mut cursor = Cursor::open(table, start, &hasher, file).unwrap();
    while let Some(now) = &mut cursor {
        let stored = now.entry().stored();
        let commit_no = now.commit_no();
        let key = now.key();
        assert_eq!(key.whole, hasher.with_hashes(key.key).whole);
        all.push((Key::from(key.key), Found { commit_no, stored }));
        if !now.advance(&hasher, file).unwrap() {
            cursor = None;
        }
    }
    all
}

/// A cursor for a list reads less at once, and has to give the same.
fn check_list(table: &Arc<Table>, start: &Bound, all: &[(Key, Found)], file: &mut PageFile) {
    let (hasher, heads) = (hasher(), Heads::new(NO_LIMIT));
    let mut cursor = Cursor::open_for_list(table, start, &heads, &hasher, file).unwrap();
    for (key, found) in all {
        let now = cursor.as_mut().expect("there is more");
        assert_eq!(
            (now.key().key, now.commit_no()),
            (&key[..], found.commit_no)
        );
        assert_eq!(now.entry().stored(), found.stored);
        if !now.advance(&hasher, file).unwrap() {
            cursor = None;
        }
    }
    assert!(cursor.is_none());
}

fn random_objects(random: &mut Random, count: usize, sizes: Sizes) -> Objects {
    let hasher = hasher();
    let mut objects = Objects::new();
    for number in 0..count {
        let (key, value) = sizes(random);
        let (text, odd) = (number.to_string().into_bytes(), odd_key(number));
        let key = match random.below(5) {
            // Two large groups, in which all keys have the same hash.
            0 => in_group("group", joined(&[&text, &b"k".repeat(key)])),
            1 => in_group(ODD_GROUP, joined(&[&odd, &b"\xFE".repeat(key)])),
            2 => joined(&[&odd, &b"\xFE".repeat(key)]),
            _ => joined(&[&text, &b"k".repeat(key)]),
        };
        let stored = match random.below(20) {
            0 | 1 => None,
            2 => Some(Stored::Large(OwnerId(random.next()))),
            _ => Some(Stored::Small(random.bytes(value).into())),
        };
        let commit_no = CommitNo(FIRST.0 + random.below(1_000_000) as u64);
        objects.insert((hasher.hash(&key), key), Found { commit_no, stored });
    }
    objects
}

fn check(disk: &FakeDisk, table: &Arc<Table>, objects: &Objects) {
    check_lookups(disk, table, objects);
    check_scans(disk, table, objects);
}

fn check_lookups(disk: &FakeDisk, table: &Arc<Table>, objects: &Objects) {
    let hasher = hasher();
    let heads = Heads::new(NO_LIMIT);
    let mut file = disk_file(disk);
    for ((_, key), expected) in objects {
        let found = table.get(&hasher.with_hashes(key), &heads, &mut file);
        assert_eq!(found.unwrap().as_ref(), Some(expected));
        // Keys that are not there, close to one that is.
        for missing in [joined(&[key, b"x"]), in_group("group", key)] {
            if !objects.contains_key(&(hasher.hash(&missing), missing.clone())) {
                let key = hasher.with_hashes(&missing);
                assert_eq!(table.get(&key, &heads, &mut file).unwrap(), None);
                assert!(!table.rules_out(&hasher.with_hashes(b"")) || !objects.is_empty());
            }
        }
    }
}

fn check_scans(disk: &FakeDisk, table: &Arc<Table>, objects: &Objects) {
    let mut file = disk_file(disk);
    let deletes = objects.values().filter(|found| found.stored.is_none());
    let counts = (table.objects() as usize, table.deletes() as usize);
    assert_eq!(counts, (objects.len(), deletes.count()));

    // From the start, from some keys on, and from between them.
    let places = objects.keys().step_by(objects.len().div_ceil(9));
    let mut starts = vec![Bound::START];
    for (hash, key) in places {
        for key in [None, Some(key.clone()), Some(joined(&[key, b"\0"]))] {
            starts.push(Bound { hash: *hash, key });
        }
    }
    starts.push(Bound {
        hash: KeyHash(u64::MAX),
        key: None,
    });
    for start in starts {
        let expected = objects
            .iter()
            .filter(|((hash, key), _)| start.is_before(*hash, key))
            .map(|((_, key), found)| (key, found));
        let all = scan(table, &start, &mut file);
        assert!(all.iter().map(|(key, found)| (key, found)).eq(expected));
        check_list(table, &start, &all, &mut file);
    }
}

#[test]
fn every_object_is_found() {
    let shapes: [(usize, Sizes); 7] = [
        (1, |_| (3, 10)),
        (3000, |random| (random.below(20), random.below(200))),
        (3000, |_| (0, 0)),
        // Around the size of a block.
        (100, |random| (random.below(20), 4040 + random.below(50))),
        (40, |random| (random.below(10), random.below(100_000))),
        (40, |random| (random.below(65_000), random.below(5000))),
        (300, |random| match random.below(10) {
            0 => (random.below(9000), random.below(50_000)),
            _ => (random.below(30), random.below(100)),
        }),
    ];
    for (seed, (count, sizes)) in (0..).zip(shapes) {
        let mut random = Random(seed);
        let disk = FakeDisk::new(seed);
        let pages = new_pages(&disk);
        let objects = random_objects(&mut random, count, sizes);
        let without_filter = build_with(&pages, &objects, false).unwrap();
        check(&disk, &without_filter, &objects);
        drop(without_filter);
        let table = build(&pages, &objects).unwrap();
        check(&disk, &table, &objects);
        // It has exactly the slots that it needs.
        assert_eq!(slots_in_use(&pages), slots_for(table.place.size()));

        // The same after opening it again.
        let info = table.info(0, Bound::START);
        drop(table);
        assert_eq!(slots_in_use(&pages), 0);
        let place = pages.claim(&info.place).unwrap();
        let table = Arc::new(Table::new(&info, place));
        check(&disk, &table, &objects);
    }
}

#[test]
fn any_bytes_can_be_a_key() {
    let hasher = hasher();
    let mut random = Random(1);
    let objects: Objects = all_kinds_of_keys()
        .into_iter()
        .map(|key| {
            let is_there = random.chance(80);
            let stored = is_there.then(|| Stored::Small(random.bytes(20).into()));
            let commit_no = FIRST;
            ((hasher.hash(&key), key), Found { commit_no, stored })
        })
        .collect();
    let disk = FakeDisk::new(1);
    let pages = new_pages(&disk);
    let table = build(&pages, &objects).unwrap();
    check(&disk, &table, &objects);
}

#[test]
fn the_layout_matches_the_design() {
    let value = Stored::Small(b"xyz"[..].into());
    let all = [
        // The kind, the length of the key, the distance from the first commit, and for a value its
        // length.
        ("a", Some(value), &b"\x01\x01\x05\x03axyz"[..]),
        ("bc", None, b"\x02\x02\x05bc"),
        (
            "d",
            Some(Stored::Large(OwnerId(77))),
            b"\x03\x01\x05d\x4D\0\0\0\0\0\0\0",
        ),
    ];
    let hash = |key: &str| hasher().hash(key.as_bytes());
    let (mut objects, mut sorted) = (Objects::new(), BTreeMap::new());
    for (key, stored, bytes) in all {
        let commit_no = CommitNo(FIRST.0 + 5);
        objects.insert((hash(key), key.into()), Found { commit_no, stored });
        sorted.insert(hash(key), bytes);
    }
    let disk = FakeDisk::new(1);
    let table = build(&new_pages(&disk), &objects).unwrap();
    let (first, bytes) = (sorted.keys().next().unwrap(), sorted.values());
    let mut expected = [&[0, 0], &bytes.copied().collect::<Vec<_>>().concat()[..]].concat();
    let size = expected.len() as u64 - 2;
    expected.resize(BLOCK, 0);
    // The index has one block, without a key. The filter has 10 bits for each key.
    expected.extend_from_slice(&[1, 0]);
    expected.extend_from_slice(&first.0.to_le_bytes());
    let hashes: Vec<_> = objects
        .keys()
        .map(|(_, key)| hasher().with_hashes(key).whole)
        .collect();
    expected.extend_from_slice(&Filter::new(&hashes).0);
    expected.resize(2 * BLOCK, 0);
    expected.extend_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
    expected.extend_from_slice(&size.to_le_bytes());
    expected.extend_from_slice(&FIRST.0.to_le_bytes());
    expected.extend_from_slice(&[10, 0, 0, 0, 4, 0, 0, 0]);
    let mut found = Vec::new();
    let result = disk_file(&disk).read_into(&table.place, 0, usize::MAX, &mut found);
    result.unwrap();
    assert!(found == expected);
}

/// A small object costs few bytes on top of its key and value.
#[test]
fn small_objects_take_little_space() {
    let hasher = hasher();
    let bytes: Arc<[u8]> = [7; 100].into();
    let mut objects = Objects::new();
    for number in 0..100_000_u64 {
        let key = Key::from(format!("key{number:017}").as_bytes());
        let stored = Some(Stored::Small(Arc::clone(&bytes)));
        let commit_no = CommitNo(FIRST.0 + number);
        objects.insert((hasher.hash(&key), key), Found { commit_no, stored });
    }
    let disk = FakeDisk::new(1);
    let pages = new_pages(&disk);
    let table = build(&pages, &objects).unwrap();
    let bytes = f64::from(table.blocks()) * testing::BLOCK as f64 / 100_000.0;
    assert!((120.0..129.0).contains(&bytes), "{bytes} bytes per object");

    let heads = Heads::new(NO_LIMIT);
    let mut file = disk_file(&disk);
    table
        .get(&hasher.with_hashes(b"a"), &heads, &mut file)
        .unwrap();
    let head = heads::loaded(&table).unwrap();
    assert_eq!(head.index.memory(), 8 * head.object_blocks as usize);
}

#[test]
fn every_damaged_block_is_noticed() {
    let mut random = Random(4);
    let disk = FakeDisk::new(4);
    let pages = new_pages(&disk);
    let objects = random_objects(&mut random, 100, |random| {
        (random.below(20), random.below(6000))
    });
    let table = build(&pages, &objects).unwrap();
    let good = disk.read(PAGES);
    let hasher = hasher();
    for block in 0..table.blocks() {
        let position = usize::try_from(testing::position(&table.place, start_of(block)));
        let position = position.unwrap();
        let mut bad = good.clone();
        bad[position + random.below(testing::BLOCK)] ^= 1 << random.below(8);
        disk.overwrite(PAGES, &bad);
        let heads = Heads::new(NO_LIMIT);
        let mut file = disk_file(&disk);
        let mut errors = 0;
        for ((_, key), expected) in &objects {
            match table.get(&hasher.with_hashes(key), &heads, &mut file) {
                Ok(found) => assert_eq!(found.as_ref(), Some(expected)),
                Err(Error::Damaged { position: at, .. }) => {
                    assert_eq!(at, position as u64);
                    errors += 1;
                }
                Err(error) => panic!("{error}"),
            }
        }
        // Only the keys in that block fail, unless it belongs to the head.
        assert!(errors > 0, "block {block}");
        assert!(errors < 10 || errors == objects.len(), "block {block}");
        // The next table starts without a head.
        *table.head.write().unwrap() = None;
    }
}

/// A filter only rules keys out, so nothing is lost if a block with nothing else is damaged.
#[test]
fn a_damaged_filter_loses_nothing() {
    let mut random = Random(10);
    let disk = FakeDisk::new(10);
    let pages = new_pages(&disk);
    let objects = random_objects(&mut random, 10_000, |_| (5, 200));
    let table = build(&pages, &objects).unwrap();
    let (hasher, mut file) = (hasher(), disk_file(&disk));
    let head = Head::read(&table, true, &mut file).unwrap();
    let mut index = Vec::new();
    head.index.write(&mut index);
    // One block with only the index, one with both, and some with only the filter. Then the footer.
    let blocks = head.object_blocks..table.blocks();
    let only_filter = blocks.start + 2..blocks.end - 1;
    assert_eq!(index.len().div_ceil(BLOCK), 2);
    assert!(only_filter.len() > 1);

    let good = disk.read(PAGES);
    for block in blocks {
        let position = testing::position(&table.place, start_of(block));
        let mut bad = good.clone();
        bad[usize::try_from(position).unwrap() + random.below(testing::BLOCK)] ^= 1;
        disk.overwrite(PAGES, &bad);
        *table.head.write().unwrap() = None;
        let is_harmless = only_filter.contains(&block);
        // Merging comes first, because it would take the head that a lookup keeps in memory.
        let cursor = Cursor::open(&table, &Bound::START, &hasher, &mut file);
        assert_eq!(cursor.is_ok(), is_harmless, "block {block}");
        let heads = Heads::new(NO_LIMIT);
        for ((_, key), expected) in objects.iter().step_by(50) {
            for (key, expected) in [(key, Some(expected)), (&joined(&[key, b"x"]), None)] {
                match table.get(&hasher.with_hashes(key), &heads, &mut file) {
                    Ok(found) => assert!(is_harmless && found.as_ref() == expected),
                    Err(Error::Damaged { position: at, .. }) => {
                        assert!(!is_harmless && at == position, "block {block}");
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        }
        assert_eq!(heads.memory() > 0, is_harmless);
    }
}

/// This can go away, so nobody goes on without the filter.
#[test]
fn a_filter_that_cannot_be_read_is_an_error() {
    let mut random = Random(11);
    let disk = FakeDisk::new(11);
    let objects = random_objects(&mut random, 100, |_| (5, 20));
    let table = build(&new_pages(&disk), &objects).unwrap();
    let (heads, mut file) = (Heads::new(NO_LIMIT), disk_file(&disk));
    // The footer can still be read.
    disk.fail_reads_after(Some(1));
    assert!(matches!(
        heads.get(&table, &mut file),
        Err(Error::Io { .. })
    ));
    assert_eq!(table.head_reads.load(Ordering::Relaxed), 1);
    disk.fail_reads_after(None);
    assert!(!heads.get(&table, &mut file).unwrap().filter.0.is_empty());
}

/// Bytes with a good checksum can still be nonsense from another version. They must
/// give an error or another answer, and never a panic.
#[test]
fn nonsense_never_panics() {
    let mut random = Random(5);
    let disk = FakeDisk::new(5);
    let pages = new_pages(&disk);
    let objects = random_objects(&mut random, 60, |random| {
        (random.below(20), random.below(700))
    });
    let table = build(&pages, &objects).unwrap();
    let hasher = hasher();
    let good = disk.read(PAGES);
    let mut errors = 0;
    for _ in 0..3000 {
        let block = u32::try_from(random.below(table.blocks() as usize)).unwrap();
        let position = usize::try_from(testing::position(&table.place, start_of(block)));
        let position = position.unwrap();
        let good = &good[position..position + testing::BLOCK];
        let mut data = testing::data_of(good).to_vec();
        for _ in 0..=random.below(3) {
            let near_start = random.chance(50);
            let at = random.below(if near_start { 40 } else { data.len() });
            data[at] = [0, 1, 0x7F, 0x80, 0xFF][random.below(5)];
        }
        let bad = testing::forged_block(&table.place, start_of(block), &data);
        let raw_file = disk.open(PAGES).unwrap();
        raw_file.write_all_at(&bad, position as u64).unwrap();

        *table.head.write().unwrap() = None;
        let heads = Heads::new(NO_LIMIT);
        let mut file = disk_file(&disk);
        for (_, key) in objects.keys() {
            let found = table.get(&hasher.with_hashes(key), &heads, &mut file);
            errors += usize::from(found.is_err());
        }
        raw_file.write_all_at(good, position as u64).unwrap();
    }
    assert!(errors > 1000, "{errors}");
    check(&disk, &table, &objects);
}

/// Numbers that no object can have are damage, also if they are so large that adding them up goes
/// wrong.
#[test]
fn impossible_numbers_are_damage() {
    let hasher = hasher();
    let disk = FakeDisk::new(1);
    let stored = Some(Stored::Small([7; 10].into()));
    let found = Found {
        commit_no: FIRST,
        stored,
    };
    let objects = Objects::from([((hasher.hash(b"a"), (*b"a").into()), found)]);
    let table = build(&new_pages(&disk), &objects).unwrap();
    let raw_file = disk.open(PAGES).unwrap();
    let longest = MAX_KEY as u64;
    // The length of the key, the distance of the commit and the length of the value.
    for (kind, numbers, is_good) in [
        (1, [1, 0, 10], true),
        (0, [1, 0, 10], false),
        (4, [1, 0, 10], false),
        (1, [0, 0, 10], false),
        (1, [longest + 1, 0, 10], false),
        (1, [1, u64::MAX, 10], false),
        (1, [1, 0, 100], false),
        (1, [1, 0, u64::MAX], false),
    ] {
        let mut data = vec![0, 0, kind];
        for number in numbers {
            write_short(&mut data, number);
        }
        data.extend_from_slice(b"a\x07\x07\x07\x07\x07\x07\x07\x07\x07\x07");
        data.resize(BLOCK, 0);
        let block = testing::forged_block(&table.place, 0, &data);
        let position = testing::position(&table.place, 0);
        raw_file.write_all_at(&block, position).unwrap();
        *table.head.write().unwrap() = None;
        let mut file = disk_file(&disk);
        let heads = Heads::new(NO_LIMIT);
        let found = table.get(&hasher.with_hashes(b"a"), &heads, &mut file);
        let cursor = Cursor::open(&table, &Bound::START, &hasher, &mut file);
        match is_good {
            true => assert!(found.unwrap().is_some() && cursor.unwrap().is_some()),
            false => {
                assert!(matches!(found, Err(Error::Damaged { .. })), "{numbers:?}");
                assert!(matches!(cursor, Err(Error::Damaged { .. })), "{numbers:?}");
            }
        }
    }
}

/// A table that could not be finished leaves nothing behind.
#[test]
fn a_failed_table_gives_its_slots_back() {
    let mut random = Random(6);
    let objects = random_objects(&mut random, 200, |random| {
        (random.below(20), random.below(20_000))
    });
    let (mut writes, mut flushes) = (0, 0);
    for step in 1.. {
        let disk = FakeDisk::new(step);
        let pages = new_pages(&disk);
        disk.plan(Fault::Fail(step));
        let result = build(&pages, &objects);
        if disk.steps() < step {
            break;
        }
        match result {
            // Making the file longer is tried a second time.
            Ok(table) => drop(table),
            Err(WriteError::Write(_)) => writes += 1,
            Err(WriteError::Flush(_)) => {
                // The next flush works, but it says nothing about what was lost before.
                assert!(matches!(build(&pages, &objects), Err(WriteError::Flush(_))));
                flushes += 1;
                continue;
            }
        }
        assert_eq!(slots_in_use(&pages), 0);
        let table = build(&pages, &objects).unwrap();
        check(&disk, &table, &objects);
    }
    assert!(writes > 5 && flushes == 1, "{writes} {flushes}");
}

#[test]
fn heads_stay_under_their_limit() {
    let mut random = Random(8);
    let disk = FakeDisk::new(8);
    let pages = new_pages(&disk);
    let mut tables: Vec<_> = (0..10)
        .map(|_| {
            let objects = random_objects(&mut random, 500, |_| (5, 20));
            (build(&pages, &objects).unwrap(), objects)
        })
        .collect();
    let hasher = hasher();
    let mut file = disk_file(&disk);
    let one = {
        let heads = Heads::new(NO_LIMIT);
        heads.get(&tables[0].0, &mut file).unwrap().memory()
    };
    *tables[0].0.head.write().unwrap() = None;

    // There is room for three of the ten.
    let limit = one * 7 / 2;
    let heads = Heads::new(limit);
    let mut read = |random: &mut Random, tables: &[(Arc<Table>, Objects)]| {
        let (table, objects) = &tables[random.below(tables.len())];
        let ((_, key), expected) = objects.iter().nth(random.below(500)).unwrap();
        let found = table.get(&hasher.with_hashes(key), &heads, &mut file);
        assert_eq!(found.unwrap().as_ref(), Some(expected));
        assert!(heads.memory() <= limit);
    };
    for round in 0..400 {
        read(&mut random, &tables);
        assert!(round < 50 || heads.memory() > one * 5 / 2);
    }
    // Tables that are gone no longer count, so all of the others stay in memory.
    tables.truncate(3);
    for _ in 0..50 {
        read(&mut random, &tables);
    }
    assert!(
        tables
            .iter()
            .all(|(table, _)| heads::loaded(table).is_some())
    );
}

#[test]
fn the_head_used_least_goes_first() {
    let mut random = Random(9);
    let disk = FakeDisk::new(9);
    let pages = new_pages(&disk);
    let objects = random_objects(&mut random, 500, |_| (5, 20));
    let tables: Vec<_> = (0..4).map(|_| build(&pages, &objects).unwrap()).collect();
    let mut file = disk_file(&disk);
    let one = Head::read(&tables[0], true, &mut file).unwrap().memory();
    let heads = Heads::new(3 * one);
    for table in [0, 1, 2, 0, 3] {
        heads.get(&tables[table], &mut file).unwrap();
    }
    let loaded = tables.iter().map(|table| heads::loaded(table).is_some());
    assert_eq!(loaded.collect::<Vec<_>>(), [true, false, true, true]);
}

/// Tables come and go for a long time, with crashes and failures in between. No slot may
/// ever have two owners, none may be lost, and the file must stop growing.
#[test]
fn slots_are_used_again_and_never_twice() {
    let totals = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..12)
            .map(|thread| {
                let seeds = (thread..60).step_by(12);
                scope.spawn(|| seeds.map(use_slots).collect::<Vec<_>>())
            })
            .collect();
        let totals = threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap());
        totals.fold([0; 5], |a, b| {
            let sum = |i| a[i] + b[i];
            [sum(0), sum(1), sum(2), sum(3), a[4].max(b[4])]
        })
    });
    let [added, removed, failed, crashes, largest] = totals;
    println!("{added} added, {removed} removed, {failed} failed, {crashes} crashes");
    assert!(
        added > 3000 && removed > 2000 && failed > 100,
        "{added} {removed} {failed}"
    );
    // A table has 5 slots on average. At most 8 are in use, and some are still read.
    assert!((60..250).contains(&largest), "{largest} slots");
}

/// Gives how many tables were added and removed, how often that failed, how many crashes
/// there were, and the largest number of slots in the file.
fn use_slots(seed: u64) -> [u64; 5] {
    let (mut added, mut removed, mut failed, mut crashes) = (0, 0, 0, 0);
    let mut largest = 0;
    let mut random = Random(seed);
    let mut disk = FakeDisk::new(seed);
    Pages::create(&disk, 1).unwrap();
    Manifest::create(&disk, 1).unwrap();
    // The contents of every table that was ever made.
    let mut contents = HashMap::new();
    // The tables that have to be there, and those that may be there instead.
    let mut possible = vec![Vec::new()];
    for _ in 0..15 {
        disk.plan(Fault::None);
        // The store does this first too. A killed program may not have got to it.
        disk.flush_names("").unwrap();
        let (mut manifest, contents_now) = Manifest::open(Arc::new(disk.clone()), 1, 500).unwrap();
        let pages = Pages::open(Arc::new(disk.clone()), 1, 4 * SLOT).unwrap();
        let mut tables = Vec::new();
        for info in &contents_now.tables {
            let place = pages.claim(&info.place).unwrap();
            tables.push(Arc::new(Table::new(info, place)));
        }
        let owners = |tables: &[Arc<Table>]| -> Vec<_> {
            tables.iter().map(|table| table.owner().0).collect()
        };
        assert!(possible.contains(&owners(&tables)));
        for table in &tables {
            check_lookups(&disk, table, &contents[&table.owner().0]);
        }

        // Removed tables that someone is still reading.
        let mut reading: Vec<Arc<Table>> = Vec::new();
        let step = 1 + random.below(120) as u64;
        disk.plan(match random.below(4) {
            0 => Fault::Fail(step),
            1 => Fault::Forget(step),
            2 => Fault::Broken(step),
            _ => Fault::PowerCut(step),
        });
        for _ in 0..random.below(40) {
            let mut changes = Vec::new();
            let mut next = tables.clone();
            if next.len() < 8 && random.chance(70) {
                let count = 1 + random.below(30);
                let objects = random_objects(&mut random, count, |random| {
                    (random.below(10), random.below(20_000))
                });
                match build(&pages, &objects) {
                    Ok(table) => {
                        contents.insert(table.owner().0, objects);
                        changes.push(Change::AddTable(table.info(0, Bound::START)));
                        next.push(table);
                    }
                    Err(WriteError::Write(_)) => {
                        failed += 1;
                        continue;
                    }
                    Err(WriteError::Flush(_)) => break,
                }
            }
            if !tables.is_empty() && random.chance(60) {
                let old = next.remove(random.below(tables.len()));
                changes.push(Change::RemoveTable(old.owner()));
            }
            let adds = matches!(changes.first(), Some(Change::AddTable(_)));
            match manifest.change(&changes) {
                Ok(()) => {
                    possible = vec![owners(&next)];
                    let old = std::mem::replace(&mut tables, next);
                    added += u64::from(adds);
                    for old in old {
                        if !owners(&tables).contains(&old.owner().0) {
                            removed += 1;
                            if random.chance(50) {
                                reading.push(old);
                            }
                        }
                    }
                }
                Err(SaveError::NotSaved { .. }) => {
                    failed += 1;
                    drop(next); // The new table gives its slots back.
                }
                Err(_) => {
                    possible = vec![owners(&tables), owners(&next)];
                    break;
                }
            }
            if !reading.is_empty() && random.chance(40) {
                // Whatever was written since, it is still the same.
                let table = reading.swap_remove(random.below(reading.len()));
                check_lookups(&disk, &table, &contents[&table.owner().0]);
            }
            let sizes = tables
                .iter()
                .chain(&reading)
                .map(|table| table.place.size());
            let used: u64 = sizes.map(slots_for).sum();
            assert_eq!(slots_in_use(&pages), used, "seed {seed}");
            largest = largest.max(pages.sizes().0 / SLOT);
        }
        crashes += 1;
        disk = if disk.power_is_off() || random.chance(50) {
            disk.after_power_cut(random.next())
        } else {
            disk.after_kill()
        };
    }
    [added, removed, failed, crashes, largest]
}
