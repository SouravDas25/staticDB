//! Lists are compared with everything that the store had while they went on.

use std::collections::BTreeSet;

use super::*;
use crate::clearing::IsNeeded;
use staticdb_files::PAGES;
use staticdb_types::{KeyHasher, split_key};

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

fn everything() -> Listing {
    Listing::Only(Arc::new(|_| true))
}

/// Everything with this first field.
fn field(name: impl AsRef<[u8]>) -> Listing {
    Listing::Prefix(in_group(name, b""))
}

const fn limits(objects: usize, bytes: usize, read: usize) -> ListLimits {
    ListLimits {
        objects,
        bytes,
        read,
    }
}

/// The normal limits, or some that end a part after a few objects.
pub(super) const fn with_parts(settings: Settings, seed: u64) -> Settings {
    let list = match seed % 5 {
        0 => settings.list,
        1 => limits(1, usize::MAX, usize::MAX),
        2 => limits(4, usize::MAX, usize::MAX),
        3 => limits(usize::MAX, 500, usize::MAX),
        _ => limits(usize::MAX, usize::MAX, 300),
    };
    Settings { list, ..settings }
}

/// A list that takes long. Anything can happen between its parts.
pub(super) struct SlowList {
    listing: Listing,
    last: Option<Key>,
    found: Vec<(Key, ListedValue)>,
    pub(super) parts: usize,
    /// All that the store had at some moment since the list began.
    pub(super) had: Vec<Versioned>,
}

impl SlowList {
    pub(super) fn new(listing: Listing, now: &Versioned) -> Self {
        Self {
            listing,
            last: None,
            found: Vec::new(),
            parts: 0,
            had: vec![now.clone()],
        }
    }

    /// Reads the next part. Gives `false` if it was the last one.
    pub(super) fn go_on(&mut self, shared: &Shared, file: &mut PageFile) -> Result<bool, Error> {
        let part = shared.list(&self.listing, self.last.take(), file)?;
        self.found.extend(part.objects);
        self.parts += 1;
        self.last = part.next;
        Ok(self.last.is_some())
    }

    /// Everything that was there all the time is in it exactly once, and nothing else but what was
    /// there at some moment. What is not needed does not count.
    pub(super) fn check(&self, hasher: &KeyHasher, is_needed: impl Fn(&[u8]) -> bool) {
        let place = |key: &Key| (hasher.hash(key), key.clone());
        assert!(
            self.found
                .is_sorted_by(|(a, _), (b, _)| place(a) < place(b))
        );
        let is_wanted = |key: &[u8]| match &self.listing {
            Listing::Prefix(prefix) => key.starts_with(prefix),
            Listing::Only(is_wanted) => is_wanted(key),
        };
        let mut found = BTreeMap::new();
        for (key, value) in self.found.iter().filter(|(key, _)| is_needed(key)) {
            assert!(is_wanted(key), "{} is too many", key.escape_ascii());
            let mut values = self.had.iter().filter_map(|had| had.get(key));
            let was_there = values.any(|(object, _)| listed(object) == *value);
            assert!(was_there, "{} never was that", key.escape_ascii());
            found.insert(key, value);
        }
        for key in self.had[0].keys().filter(|key| is_wanted(key)) {
            let is_missing = is_needed(key) && !found.contains_key(key);
            let was_there = self.had.iter().all(|had| had.contains_key(key));
            assert!(!(is_missing && was_there), "{}", key.escape_ascii());
        }
    }
}

/// What a list says about this object.
fn listed(object: &Arc<[u8]>) -> ListedValue {
    match object.len() > SMALL.most_small {
        true => ListedValue::Large(object.len() as u64),
        false => ListedValue::Small(Arc::clone(object)),
    }
}

/// Lists everything in every way: all of it, some of it, each first field, and some that begin with
/// more than that. Nothing changes meanwhile.
pub(super) fn check_lists(shared: &Shared, now: &Versioned, is_needed: impl Fn(&[u8]) -> bool) {
    let mut file = shared.open_file().unwrap();
    let mut prefixes = BTreeSet::from([in_group("none", b""), in_group("group1", b"none")]);
    for (at, key) in now.keys().enumerate() {
        if let Some((_, rest)) = split_key(key) {
            prefixes.insert(key[..key.len() - rest.len()].into());
            prefixes.insert(key[..key.len() - rest.len().min(at % 4)].into());
        }
    }
    let some = Listing::Only(Arc::new(|key| key.len() % 2 == 0));
    let prefixes = prefixes.into_iter().map(Listing::Prefix);
    for listing in prefixes.chain([everything(), some]) {
        let mut list = SlowList::new(listing, now);
        while list.go_on(shared, &mut file).unwrap() {}
        list.check(&shared.hasher, &is_needed);
    }
}

fn random_listing(random: &mut Random) -> Listing {
    match random.below(4) {
        0 => everything(),
        1 => field(format!("group{}", random.below(2))),
        2 => field(ODD_GROUP),
        _ => {
            let key = in_group("group1", format!("key{}", random.below(4)));
            Listing::Prefix(key[..key.len() - random.below(5)].into())
        }
    }
}

/// Lists that go on while a store lives. See [`live`].
#[derive(Default)]
pub(super) struct Lists {
    going_on: Vec<SlowList>,
    /// How many ended after something had changed between two of their parts.
    pub(super) ended: u64,
}

impl Lists {
    /// Sometimes begins a new list, and sometimes reads a part of each.
    pub(super) fn go_on(
        &mut self,
        random: &mut Random,
        shared: &Shared,
        file: &mut PageFile,
        now: &Versioned,
        is_needed: impl Fn(&[u8]) -> bool,
    ) {
        if random.chance(20) {
            let listing = random_listing(random);
            self.going_on.push(SlowList::new(listing, now));
        }
        self.going_on.retain_mut(|list| {
            if random.chance(50) || list.go_on(shared, file).unwrap() {
                return true;
            }
            list.check(&shared.hasher, &is_needed);
            self.ended += u64::from(list.parts > 1 && list.had.len() > 1);
            false
        });
    }

    /// The store has this now.
    pub(super) fn changed(&mut self, now: &Versioned) {
        for list in &mut self.going_on {
            list.had.push(now.clone());
        }
    }

    /// Reads the rest of all of them.
    pub(super) fn end(
        self,
        shared: &Shared,
        file: &mut PageFile,
        is_needed: impl Fn(&[u8]) -> bool,
    ) {
        for mut list in self.going_on {
            while list.go_on(shared, file).unwrap() {}
            list.check(&shared.hasher, &is_needed);
        }
    }
}

fn delete(key: impl AsRef<[u8]>) -> Changes {
    let mut changes = Changes::new();
    changes.delete(key).unwrap();
    changes
}

/// Saves all of these in one commit.
fn commit_all(store: &mut Store, objects: impl IntoIterator<Item = (Key, Vec<u8>)>) {
    let mut changes = Changes::new();
    for (key, value) in objects {
        changes.set(key, value).unwrap();
    }
    commit(store, &[changes]).unwrap();
}

/// The keys and values in one part, and where the next one starts.
fn part(store: &Store, listing: &Listing, last: Option<Key>) -> ListPart {
    let mut file = store.shared().open_file().unwrap();
    store.shared().list(listing, last, &mut file).unwrap()
}

fn all_parts(shared: &Shared, listing: &Listing) -> Result<Vec<(Key, ListedValue)>, Error> {
    let mut list = SlowList::new(listing.clone(), &Versioned::new());
    let mut file = shared.open_file().unwrap();
    while list.go_on(shared, &mut file)? {}
    Ok(list.found)
}

/// Whatever the keys are and wherever they are: in one or two memory tables, in new tables and in
/// levels, with older values and deleted keys below them.
#[test]
fn every_kind_of_key_is_listed() {
    let numbers = ["", "1", "10", "100", "2", "9"];
    let mut keys = all_kinds_of_keys();
    for user in ["user1", "user10", "user2"] {
        keys.extend(numbers.map(|number| in_group(user, format!("order-{number}"))));
    }
    for end in [
        &b""[..],
        b"\0",
        b"\0\0",
        b"\0\xFF",
        b"\xFF",
        b"\xFF\0",
        b"\xFF\xFF",
    ] {
        keys.push(in_group("ends", end));
        keys.push(in_group("ends", [b"a", end].concat()));
        keys.push([b"ends", end].concat());
    }
    let mut random = Random(1);
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    for step in 0..5 {
        let mut changes = Changes::new();
        for key in &keys {
            if step == 0 || random.chance(20) {
                let size = [10, 200, BIG][usize::from(random.chance(5)) + random.below(2)];
                changes.set(key, random.bytes(size)).unwrap();
            } else if random.chance(20) {
                changes.delete(key).unwrap();
            }
        }
        commit(&mut store, &[changes]).unwrap();
        match step {
            // First one level, then two new tables, and then two memory tables.
            0 | 1 => {
                save_all(&mut store).unwrap();
                merge_all(&store, true);
            }
            2 | 3 => save_all(&mut store).unwrap(),
            _ => {}
        }
        if step == 4 {
            store.save_early().unwrap();
            commit(&mut store, &[delete(&keys[3]), set(&keys[4], b"new")]).unwrap();
        }
        let now = versioned_objects(&store);
        let layers = store.shared().now().0;
        let counts = (layers.full.len(), layers.tables.new.len());
        assert_eq!(counts, [(0, 0), (0, 0), (0, 1), (0, 2), (1, 2)][step]);
        assert!(layers.tables.levels[0].len() > 5);
        drop(layers);
        for seed in 0..5 {
            let (again, _) = open(&disk.after_kill(), with_parts(LARGE, seed)).unwrap();
            check_lists(again.shared(), &now, |_| true);
        }
    }
}

/// The length in front keeps `user1` and `user10` apart. After the field, it is only about the bytes.
#[test]
fn a_prefix_is_not_taken_for_a_longer_one() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    let mut keys = Vec::new();
    for user in ["user1", "user10"] {
        keys.extend(["order-1", "order-10", "order-2"].map(|order| in_group(user, order)));
    }
    commit_all(&mut store, keys.iter().map(|key| (key.clone(), vec![1])));
    for is_saved in [false, true] {
        if is_saved {
            save_all(&mut store).unwrap();
        }
        let found = |listing: &Listing| -> Vec<Key> {
            let part = part(&store, listing, None);
            assert_eq!(part.next, None);
            part.objects.into_iter().map(|(key, _)| key).collect()
        };
        assert_eq!(found(&field("user1")), keys[..3]);
        assert_eq!(found(&field("user10")), keys[3..]);
        assert_eq!(found(&field("user")), Vec::<Key>::new());
        let longer = Listing::Prefix(keys[0].clone());
        assert_eq!(found(&longer), keys[..2]);
        // It goes on after any key, also after one that is not there or not in it.
        let after = |key: &Key| {
            let part = part(&store, &longer, Some(key.clone())).objects.into_iter();
            part.map(|(key, _)| key).collect::<Vec<_>>()
        };
        assert_eq!(after(&in_group("user1", "a")), keys[..2]);
        assert_eq!(after(&in_group("user1", "order-1")), keys[1..2]);
        assert_eq!(after(&in_group("user1", "order-1\0")), keys[1..2]);
        assert_eq!(after(&in_group("user1", "order-10")), Vec::<Key>::new());
    }
    let mut file = store.shared().open_file().unwrap();
    for bad in [
        &b""[..],
        b"\x05",
        b"\x05\0",
        b"\x05\0user",
        b"\0\0user1",
        b"user1",
    ] {
        let result = store
            .shared()
            .list(&Listing::Prefix(bad.into()), None, &mut file);
        assert!(matches!(result, Err(Error::Invalid(_))), "{bad:?}");
    }
}

/// Each limit ends a part right after the object that reaches it. There is no empty part at the end.
#[test]
fn parts_end_where_they_should() {
    const NO: usize = usize::MAX;
    // Each key has 8 bytes and each value 92.
    let key = |number: usize| in_group("user", number.to_string());
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    let object = |number| (key(number), vec![number as u8; 100 - key(number).len()]);
    commit_all(&mut store, (0..9).map(object));
    commit_all(&mut store, [(in_group("other", "1"), vec![1])]);
    let sizes = |store: &Store, listing: &Listing| {
        let (mut last, mut sizes) = (None, Vec::new());
        loop {
            let part = part(store, listing, last);
            sizes.push(part.objects.len());
            match part.next {
                Some(next) => last = Some(next),
                None => return sizes,
            }
        }
    };
    for is_saved in [false, true] {
        if is_saved {
            save_all(&mut store).unwrap();
            // Deletes and older values are gone through as well.
            commit(&mut store, &[set(key(0), &[0; 93])]).unwrap();
        }
        for (list, expected) in [
            (limits(9, NO, NO), &[9][..]),
            (limits(8, NO, NO), &[8, 1]),
            (limits(3, NO, NO), &[3, 3, 3]),
            (limits(1, NO, NO), &[1; 9]),
            (limits(NO, 900, NO), &[9]),
            (limits(NO, 800, NO), &[8, 1]),
            (limits(NO, 801, NO), &[9]),
            (limits(NO, 300, NO), &[3, 3, 3]),
            (limits(NO, 301, NO), &[4, 4, 1]),
            (limits(NO, NO, 1), &[1; 9]),
        ] {
            let settings = Settings { list, ..LARGE };
            let (again, _) = open(&disk.after_kill(), settings).unwrap();
            assert_eq!(sizes(&again, &field("user")), expected, "{list:?}");
        }
    }
    // A large value counts with its key only.
    commit(&mut store, &[set(key(4), &[1; BIG])]).unwrap();
    let settings = Settings {
        list: limits(NO, 200, NO),
        ..LARGE
    };
    let (again, _) = open(&disk.after_kill(), settings).unwrap();
    assert_eq!(sizes(&again, &field("user")), [2, 2, 3, 2]);
}

/// Nobody has to wait long because of objects that are deleted or not wanted. A part of the list can be
/// empty then, and it still goes on.
#[test]
fn a_part_ends_although_nothing_was_found() {
    let disk = FakeDisk::new(1);
    let settings = Settings {
        list: limits(1000, 1 << 20, 1000),
        ..LARGE
    };
    let (mut store, _) = open(&disk, settings).unwrap();
    let key = |number: usize| in_group("user", format!("{number:03}"));
    commit_all(
        &mut store,
        (0..200).map(|number| (key(number), vec![1; 50])),
    );
    let mut deletes = Changes::new();
    for number in 0..199 {
        deletes.delete(key(number)).unwrap();
    }
    let last_only = Listing::Only(Arc::new(move |other| *other == key(199)));
    let check = |store: &Store, listing: &Listing| {
        let (mut last, mut parts, mut found) = (None, 0, Vec::new());
        loop {
            let part = part(store, listing, last.clone());
            parts += 1;
            found.extend(part.objects);
            let Some(next) = part.next else { break };
            assert!(found.is_empty() && last < Some(next.clone()));
            last = Some(next);
        }
        assert_eq!(found.len(), 1);
        // Each object counts for a little more than its bytes.
        assert!((15..=60).contains(&parts), "{parts}");
    };
    check(&store, &last_only);
    save_all(&mut store).unwrap();
    check(&store, &last_only);
    commit(&mut store, &[deletes]).unwrap();
    check(&store, &field("user"));
    save_all(&mut store).unwrap();
    check(&store, &field("user"));
    commit(&mut store, &[delete(in_group("user", "199"))]).unwrap();
    assert_eq!(all_parts(store.shared(), &field("user")).unwrap(), []);
}

/// What can happen to a large value.
#[derive(Debug, Clone, Copy)]
enum Meanwhile {
    Large,
    Small,
    Delete,
    Twice,
    NotNeeded,
}

/// A large value goes right after the list has found its key. Its slots can have other data by then.
/// The list has the new one, or nothing if there is none.
#[test]
fn a_large_value_goes_while_it_is_listed() {
    let key = in_group("user", "1/large");
    for meanwhile in [
        Meanwhile::Large,
        Meanwhile::Small,
        Meanwhile::Delete,
        Meanwhile::Twice,
        Meanwhile::NotNeeded,
    ] {
        for (is_saved, saves) in [(false, false), (true, false), (false, true), (true, true)] {
            let disk = FakeDisk::new(1);
            let (mut store, _) = open(&disk, SMALL).unwrap();
            commit_all(
                &mut store,
                [
                    (key.clone(), vec![1; BIG]),
                    (in_group("user", "0"), vec![2; BIG + 1]),
                    (in_group("user", "2"), vec![3]),
                ],
            );
            if is_saved {
                save_all(&mut store).unwrap();
            }
            let shared = Arc::clone(store.shared());
            let mut file = shared.open_file().unwrap();
            // The function is asked after the layers were taken, and before the value is looked up.
            let (store, large) = (std::sync::Mutex::new(store), key.clone());
            let change = move |other: &[u8]| {
                if *other == *large {
                    let mut store = store.lock().unwrap();
                    let new: &[Changes] = match meanwhile {
                        Meanwhile::Large => &[set(&large, &[4; BIG + 2])],
                        Meanwhile::Small => &[set(&large, b"new")],
                        Meanwhile::Delete => &[delete(&large)],
                        Meanwhile::Twice => &[set(&large, &[4; BIG]), set(&large, &[5; BIG + 3])],
                        Meanwhile::NotNeeded => &[],
                    };
                    for changes in new {
                        commit(&mut store, std::slice::from_ref(changes)).unwrap();
                    }
                    if new.is_empty() {
                        let is_needed: IsNeeded = Arc::new(|key| !key.ends_with(b"1/large"));
                        store.clear_out(ClearingNo(1), is_needed);
                    }
                    if saves || new.is_empty() {
                        save_all(&mut store).unwrap();
                        merge_all(&store, true);
                    }
                    assert_eq!(
                        store.shared().large_values(),
                        match meanwhile {
                            Meanwhile::Large | Meanwhile::Twice => 2,
                            _ => 1,
                        }
                    );
                }
                true
            };
            let listing = Listing::Only(Arc::new(change));
            let part = shared.list(&listing, None, &mut file).unwrap();
            let expected = match meanwhile {
                Meanwhile::Large => Some(ListedValue::Large(BIG as u64 + 2)),
                Meanwhile::Small => Some(ListedValue::Small((*b"new").into())),
                Meanwhile::Twice => Some(ListedValue::Large(BIG as u64 + 3)),
                Meanwhile::Delete | Meanwhile::NotNeeded => None,
            };
            let all = [
                Some((in_group("user", "0"), ListedValue::Large(BIG as u64 + 1))),
                expected.map(|value| (key.clone(), value)),
                Some((in_group("user", "2"), ListedValue::Small([3].into()))),
            ];
            let all: Vec<_> = all.into_iter().flatten().collect();
            assert_eq!((part.objects, part.next), (all, None), "{meanwhile:?}");
        }
    }
}

/// Without a newer commit, a large value that is not listed is damage. A list must not leave it out.
#[test]
fn a_large_value_that_is_not_listed_ends_the_list() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    commit(&mut store, &[set("large", &[1; BIG]), set("a", b"1")]).unwrap();
    let id = store.shared().hasher.id(b"large");
    store.shared().large.write().unwrap().set(id, None);
    for _ in 0..2 {
        let result = all_parts(store.shared(), &everything());
        assert!(matches!(result, Err(Error::Damaged { .. })));
        save_all(&mut store).unwrap();
    }
}

/// Each table has more blocks than a list reads at first.
const LARGE_TABLES: Settings = Settings {
    merging: Limits {
        table: 100,
        ..SMALL.merging
    },
    ..LARGE
};

/// A store with a level, two new tables and something in memory.
fn full_of_tables(settings: Settings) -> (FakeDisk, Store) {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, settings).unwrap();
    let mut random = Random(1);
    for step in 0..4 {
        let numbers = (0..100).filter(|number| step == 0 || number % 3 == step % 3);
        let objects = numbers.map(|number| {
            let key = in_group(format!("user{}", number % 7), number.to_string());
            (key, random.bytes(if number == 5 { BIG } else { 900 }))
        });
        commit_all(&mut store, objects);
        if step < 3 {
            save_all(&mut store).unwrap();
        }
        if step == 0 {
            merge_all(&store, true);
        }
    }
    let tables = store.shared().now().0.tables.clone();
    assert_eq!((tables.levels.len(), tables.new.len()), (1, 2));
    assert!(tables.all().all(|part| part.table.blocks() > 7));
    (disk, store)
}

/// A wrong bit anywhere gives an error, or is not noticed because the list does not need the block. It
/// is only a read, so no table is marked: a step of merging may have been chosen just before.
#[test]
fn a_damaged_block_ends_the_list() {
    let [noticed, unharmed] = on_threads(&[0, 1, 2, 3, 4], |&seed| {
        let mut random = Random(seed);
        let [mut noticed, mut unharmed] = [0; 2];
        let (disk, store) = full_of_tables(with_parts(LARGE_TABLES, seed));
        let shared = store.shared();
        let listings: Vec<_> = (0..7).map(|user| field(format!("user{user}"))).collect();
        let good: Vec<_> = listings
            .iter()
            .map(|all| all_parts(shared, all).unwrap())
            .collect();
        let whole = all_parts(shared, &everything()).unwrap();
        assert_eq!(whole.len(), good.iter().map(Vec::len).sum());
        let bytes = disk.read(PAGES);
        let layers = shared.now().0;
        for table in layers.tables.all().map(|part| &part.table) {
            for block in 0..table.blocks() {
                let at = u64::from(block) * 4080;
                let at = staticdb_files::testing::position(table.place(), at) as usize;
                let mut bad = bytes.clone();
                bad[at + random.below(4096)] ^= 1 << random.below(8);
                disk.overwrite(PAGES, &bad);
                // Nothing is in memory yet.
                let (again, _) = open(&disk.after_kill(), with_parts(LARGE_TABLES, seed)).unwrap();
                let result = all_parts(again.shared(), &everything());
                assert!(
                    matches!(result, Err(Error::Damaged { .. })),
                    "block {block}"
                );
                for (listing, good) in listings.iter().zip(&good) {
                    match all_parts(again.shared(), listing) {
                        Ok(found) => {
                            assert_eq!(found, *good);
                            unharmed += 1;
                        }
                        Err(Error::Damaged { .. }) => noticed += 1,
                        Err(error) => panic!("{error}"),
                    }
                }
                let tables = again.shared().now().0.tables.clone();
                assert!(tables.all().all(|part| !part.table.is_damaged()));
            }
        }
        disk.overwrite(PAGES, &bytes);
        assert_eq!(all_parts(shared, &everything()).unwrap(), whole);
        [noticed, unharmed]
    });
    assert!(noticed > 50 && unharmed > 50, "{noticed} {unharmed}");
}

/// The disk fails at each read, one after the other. Afterwards the same list works.
#[test]
fn a_disk_that_cannot_read_ends_the_list() {
    on_threads(&[0, 1, 2, 3, 4], |&seed| {
        let (disk, store) = full_of_tables(with_parts(LARGE_TABLES, seed));
        let (whole, one) = (everything(), field("user3"));
        for listing in [&whole, &one] {
            let good = all_parts(store.shared(), listing).unwrap();
            for count in 0.. {
                let disk = disk.after_kill();
                let (again, _) = open(&disk, with_parts(LARGE_TABLES, seed)).unwrap();
                disk.fail_reads_after(Some(count));
                let result = all_parts(again.shared(), listing);
                disk.fail_reads_after(None);
                if let Ok(found) = &result {
                    assert!(*found == good && count > 5, "{count}");
                    break;
                }
                assert!(matches!(result, Err(Error::Io { .. })));
                assert_eq!(all_parts(again.shared(), listing).unwrap(), good);
            }
        }
        []
    });
}

/// What begins with one first field is in a few tables only, and no others are read.
#[test]
fn a_short_list_reads_little() {
    let disk = FakeDisk::new(1);
    let settings = Settings {
        heads: 1 << 20,
        ..SMALL
    };
    let (mut store, _) = open(&disk, settings).unwrap();
    for _ in 0..2 {
        for number in 0..300 {
            let key = in_group(format!("user{}", number % 30), number.to_string());
            commit_all(&mut store, [(key, vec![1; 900])]);
        }
        save_all(&mut store).unwrap();
        merge_all(&store, true);
    }
    let level = store.shared().now().0.tables.levels[0].len();
    assert!(level > 50, "{level}");
    // From here on, all heads are in memory.
    assert_eq!(all_parts(store.shared(), &everything()).unwrap().len(), 300);
    for user in 0..30 {
        disk.fail_reads_after(Some(12));
        let found = all_parts(store.shared(), &field(format!("user{user}")));
        assert_eq!(found.unwrap().len(), 10);
    }
}

/// A table can only have commits that were there when it was saved. Everything else is damage.
#[test]
fn a_commit_from_the_future_ends_the_list() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    commit(&mut store, &[set("a", b"1"), set("b", b"2")]).unwrap();
    save_all(&mut store).unwrap();
    store.shared().visible.store(1, Ordering::Release);
    let result = all_parts(store.shared(), &everything());
    assert!(matches!(result, Err(Error::Damaged { .. })));
}

/// Commits that nobody can see yet are not in a list, whatever they change.
#[test]
fn a_commit_that_is_not_visible_is_not_listed() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    commit(&mut store, &[set("a", b"1"), set("b", b"2")]).unwrap();
    let before = all_parts(store.shared(), &everything()).unwrap();
    assert_eq!(before.len(), 2);
    let hidden = [set("a", b"new"), delete("b"), set("c", b"3")];
    commit(&mut store, &hidden).unwrap();
    store.shared().visible.store(2, Ordering::Release);
    assert_eq!(all_parts(store.shared(), &everything()).unwrap(), before);
}

/// The store is closed in the middle of a part.
#[test]
fn closing_ends_a_part() {
    let (_, store) = full_of_tables(LARGE_TABLES);
    let shared = Arc::clone(store.shared());
    let asked = Arc::new(AtomicU64::new(0));
    let listing = {
        let (shared, asked) = (Arc::clone(&shared), Arc::clone(&asked));
        Listing::Only(Arc::new(move |_| {
            if asked.fetch_add(1, Ordering::Relaxed) == 2 {
                shared.close();
            }
            true
        }))
    };
    let result = all_parts(&shared, &listing);
    assert!(matches!(result, Err(Error::Unavailable)));
    assert_eq!(asked.load(Ordering::Relaxed), 3);
}

/// A list neither puts anything into the cache nor takes it from there.
#[test]
fn the_cache_is_left_alone() {
    let (disk, _) = full_of_tables(LARGE_TABLES);
    let (store, _) = open(&disk, SMALL).unwrap();
    let shared = store.shared();
    let before = all_parts(shared, &everything()).unwrap();
    assert_eq!(shared.cached_objects(), 0);
    // This would be wrong, but nobody looks at it.
    for (key, _) in &before {
        let key = shared.hasher.with_hashes(key);
        let stored = Some(Stored::Small((*b"wrong").into()));
        shared
            .cache
            .change()
            .set(&key, CommitNo(1), stored.as_ref());
    }
    assert_eq!(all_parts(shared, &everything()).unwrap(), before);
}
