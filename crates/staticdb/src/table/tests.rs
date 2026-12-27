//! Tables are checked against the sorted list of objects that they were made from.

use std::collections::BTreeMap;

use super::*;
use crate::disk::fake::{FakeDisk, Fault, Random};
use crate::disk::{Disk, WriteError};
use crate::pages::{BLOCK, Pages};
use crate::shard::{KeyHash, KeyHasher};

const FIRST: CommitNo = CommitNo(1000);
const NO_LIMIT: usize = usize::MAX;

type Objects = BTreeMap<(KeyHash, String), Found>;
/// Gives a random key length and value length.
type Sizes = fn(&mut Random) -> (usize, usize);

fn hasher() -> KeyHasher {
    KeyHasher::new([7; 16])
}

fn new_pages(disk: &FakeDisk) -> Pages {
    Pages::create(disk, 1).unwrap();
    Pages::open(disk, 1, 16).unwrap()
}

fn build(pages: &Pages, objects: &Objects) -> Result<Arc<Table>, WriteError> {
    let hasher = hasher();
    let mut builder = Builder::new(pages, FIRST).map_err(WriteError::Write)?;
    for ((_, key), found) in objects {
        builder
            .add(
                &hasher.with_hashes(key),
                found.commit_no,
                found.object.as_ref(),
            )
            .map_err(WriteError::Write)?;
    }
    builder.finish().map(Arc::new)
}

fn random_objects(random: &mut Random, count: usize, sizes: Sizes) -> Objects {
    let hasher = hasher();
    let labels = ["block", "text/plain", "image/png", "x"];
    let mut objects = Objects::new();
    for number in 0..count {
        let (key, value) = sizes(random);
        let key = match random.below(3) {
            // A large group, in which all keys have the same hash.
            0 => format!("{{group}}{number}{}", "k".repeat(key)),
            _ => format!("{number}{}", "k".repeat(key)),
        };
        let object = (!random.chance(10)).then(|| Object {
            data_type: DataType::label(labels[random.below(4)]).unwrap(),
            bytes: random.bytes(value).into(),
        });
        let commit_no = CommitNo(FIRST.0 + random.below(1_000_000) as u64);
        objects.insert((hasher.hash(&key), key), Found { commit_no, object });
    }
    objects
}

fn check(disk: &FakeDisk, table: &Arc<Table>, objects: &Objects) {
    let hasher = hasher();
    let heads = Heads::new(NO_LIMIT);
    let mut reader = Reader::open(disk).unwrap();
    for ((_, key), expected) in objects {
        let found = table.get(&hasher.with_hashes(key), &heads, &mut reader);
        assert_eq!(found.unwrap().as_ref(), Some(expected));
        // Keys that are not there, close to one that is.
        for missing in [format!("{key}x"), format!("{{group}}{key}")] {
            if !objects.contains_key(&(hasher.hash(&missing), missing.clone())) {
                let key = hasher.with_hashes(&missing);
                assert_eq!(table.get(&key, &heads, &mut reader).unwrap(), None);
                assert!(!table.rules_out(&hasher.with_hashes("")) || !objects.is_empty());
            }
        }
    }
    let all = table.scan(&heads, &mut reader).unwrap();
    let expected = objects.iter().map(|((_, key), found)| (key, found));
    assert!(all.iter().map(|(key, found)| (key, found)).eq(expected));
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
        let table = build(&pages, &objects).unwrap();
        check(&disk, &table, &objects);
        // It has exactly the slots that it needs.
        assert_eq!(table.slots.count(), table.blocks.div_ceil(16));
        assert_eq!(
            pages.slots().total() - pages.slots().free(),
            1 + table.slots.count()
        );

        // The same after opening it again.
        let info = table.info();
        drop(table);
        assert_eq!(pages.slots().total() - pages.slots().free(), 1);
        let slots = pages.slots().claim(&info.ranges).unwrap();
        let table = Arc::new(Table::new(info.owner, info.blocks, slots));
        check(&disk, &table, &objects);
    }
}

/// A small object costs few bytes on top of its key and value.
#[test]
fn small_objects_take_little_space() {
    let hasher = hasher();
    let bytes: Arc<[u8]> = [7; 100].into();
    let mut objects = Objects::new();
    for number in 0..100_000_u64 {
        let key = format!("key{number:017}");
        let data_type = DataType::label("application/json").unwrap();
        let object = Some(Object {
            data_type,
            bytes: Arc::clone(&bytes),
        });
        let commit_no = CommitNo(FIRST.0 + number);
        objects.insert((hasher.hash(&key), key), Found { commit_no, object });
    }
    let disk = FakeDisk::new(1);
    let pages = new_pages(&disk);
    let table = build(&pages, &objects).unwrap();
    let bytes = f64::from(table.blocks) * BLOCK as f64 / 100_000.0;
    assert!((120.0..129.0).contains(&bytes), "{bytes} bytes per object");

    let heads = Heads::new(NO_LIMIT);
    let mut reader = Reader::open(&disk).unwrap();
    table
        .get(&hasher.with_hashes("a"), &heads, &mut reader)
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
    for block in 0..table.blocks {
        let position = usize::try_from(crate::pages::position(table.slots.ranges(), block));
        let position = position.unwrap();
        let mut bad = good.clone();
        bad[position + random.below(BLOCK)] ^= 1 << random.below(8);
        disk.overwrite(PAGES, &bad);
        let heads = Heads::new(NO_LIMIT);
        let mut reader = Reader::open(&disk).unwrap();
        let mut errors = 0;
        for ((_, key), expected) in &objects {
            match table.get(&hasher.with_hashes(key), &heads, &mut reader) {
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
        let block = u32::try_from(random.below(table.blocks as usize)).unwrap();
        let position = usize::try_from(crate::pages::position(table.slots.ranges(), block));
        let position = position.unwrap();
        let mut data = good[position + 16..position + BLOCK].to_vec();
        for _ in 0..=random.below(3) {
            let near_start = random.chance(50);
            let at = random.below(if near_start { 40 } else { data.len() });
            data[at] = [0, 1, 0x7F, 0x80, 0xFF][random.below(5)];
        }
        let mut bad = Vec::new();
        crate::pages::write_block(&mut bad, table.owner, block, &data);
        let file = disk.open(PAGES).unwrap();
        file.write_all_at(&bad, position as u64).unwrap();

        *table.head.write().unwrap() = None;
        let heads = Heads::new(NO_LIMIT);
        let mut reader = Reader::open(&disk).unwrap();
        for (_, key) in objects.keys() {
            let found = table.get(&hasher.with_hashes(key), &heads, &mut reader);
            errors += usize::from(found.is_err());
        }
        file.write_all_at(&good[position..position + BLOCK], position as u64)
            .unwrap();
    }
    assert!(errors > 1000, "{errors}");
    check(&disk, &table, &objects);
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
        match build(&pages, &objects) {
            Ok(_) => break,
            Err(WriteError::Write(_)) => writes += 1,
            Err(WriteError::Flush(_)) => flushes += 1,
        }
        assert_eq!(pages.slots().total() - pages.slots().free(), 1);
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
    let mut reader = Reader::open(&disk).unwrap();
    let one = {
        let heads = Heads::new(NO_LIMIT);
        heads.get(&tables[0].0, &mut reader).unwrap().memory()
    };
    *tables[0].0.head.write().unwrap() = None;

    // There is room for three of the ten.
    let limit = one * 7 / 2;
    let heads = Heads::new(limit);
    let mut read = |random: &mut Random, tables: &[(Arc<Table>, Objects)]| {
        let (table, objects) = &tables[random.below(tables.len())];
        let ((_, key), expected) = objects.iter().nth(random.below(500)).unwrap();
        let found = table.get(&hasher.with_hashes(key), &heads, &mut reader);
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
    let mut reader = Reader::open(&disk).unwrap();
    let one = Head::read(&tables[0], &mut reader).unwrap().memory();
    let heads = Heads::new(3 * one);
    for table in [0, 1, 2, 0, 3] {
        heads.get(&tables[table], &mut reader).unwrap();
    }
    let loaded = tables.iter().map(|table| heads::loaded(table).is_some());
    assert_eq!(loaded.collect::<Vec<_>>(), [true, false, true, true]);
}
