//! A whole database against a simple model: collections of all kinds are created, deleted and listed,
//! commits change several objects in several of them, disks are left out or nearly full, and every life
//! ends in a crash. In most of them, a disk fails before that.

use std::collections::{BTreeMap, BTreeSet};

use super::collections::{Quiet, Story};
use super::deleting::assert_deleted;
use super::*;
use crate::address::{read_back, split};
use crate::collections::{CollectionNo, Holds};
use staticdb_disk::ListLimits;
use staticdb_disk::testing::{Reserve, check_slots, everything, objects};
use staticdb_types::testing::{ODD_GROUP, Random, odd_key};
use staticdb_types::{Key, Version};

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

/// What the disks have to have: the bytes for each key that a disk knows.
type Model = BTreeMap<Key, Vec<u8>>;
/// The same for one commit. `None` means that the object was deleted.
type Changed = BTreeMap<Key, Option<Vec<u8>>>;

/// Compared to a step of merging, the disks keep about as much free as in a real database. Without
/// that, not even deletes could be saved any more once they are full.
const WITH_RESERVE: Settings = Settings {
    disk: staticdb_disk::Settings {
        reserve: Reserve {
            logs: 700 << 10,
            merging: 3 << 20,
            smallest_limit: 0,
        },
        ..SMALL
    },
    placement: &ByRoom,
};
/// What is left of this for data is as much as 10 to 20 large values take.
const NEARLY_FULL: u64 = 4_800_000;

/// How often something has happened.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Seen {
    pub(super) saved: usize,
    pub(super) refused: usize,
    unknown: usize,
    unknown_but_there: usize,
    created: usize,
    pub(super) deleted: usize,
    left_out: usize,
    /// Commits to a collection of which nobody can tell whether it is deleted.
    pub(super) unclear: usize,
    /// Large values that were saved, and how many of them were copied to another disk before.
    pub(super) large: usize,
    copied: usize,
    /// Commits that were refused because a disk was full, and lives in which that has happened.
    full: usize,
    full_lives: usize,
    /// Commits with a check that were saved, and those whose object had changed.
    checked: usize,
    changed: usize,
    /// Objects that were deleted alone.
    alone: usize,
    /// Lists that went to their end, and those of them during which something changed.
    listed: usize,
    moved: usize,
}

impl Seen {
    const fn all(self) -> [usize; 17] {
        [
            self.saved,
            self.refused,
            self.unknown,
            self.unknown_but_there,
            self.created,
            self.deleted,
            self.left_out,
            self.unclear,
            self.large,
            self.copied,
            self.full,
            self.full_lives,
            self.checked,
            self.changed,
            self.alone,
            self.listed,
            self.moved,
        ]
    }
}

pub(super) struct World {
    pub(super) disks: Vec<FakeDisk>,
    limits: Vec<Option<u64>>,
    seed: u64,
    random: Random,
    pub(super) collections: Story,
    sure: Model,
    /// Nobody knows whether these commits were saved. No two of them have the same keys, because a
    /// store with such a commit takes no others.
    maybe: Vec<Changed>,
    /// Versions that somebody has read once, and the values that belong to them.
    versions: BTreeMap<Key, (Version, Vec<u8>)>,
    /// Lists that have begun.
    lists: Vec<Going>,
    /// Goes into every value, so that no two are the same.
    count: u64,
    pub(super) seen: Seen,
}

/// The number of the store on this disk, if there is one.
pub(super) fn store_no(disk: &FakeDisk) -> Option<u32> {
    let names = disk.list("").unwrap();
    names.iter().any(|name| name == "STORE").then(|| {
        let bytes = disk.read("STORE");
        u32::from_le_bytes(bytes[32..36].try_into().unwrap())
    })
}

/// The power goes off for all disks. One may lose it a moment before the others, but none of them
/// goes on after the first one was looked at.
pub(super) fn pull_the_plug(disks: &[FakeDisk], random: &mut Random) -> Vec<FakeDisk> {
    for disk in disks {
        if !disk.power_is_off() {
            disk.plan(Fault::PowerCut(1));
        }
    }
    let cut = |disk: &FakeDisk| disk.after_power_cut(random.next());
    disks.iter().map(cut).collect()
}

/// The bytes of a partition key, or of an ID without one. Most of them fit several types.
pub(super) fn partition_key(number: usize) -> Key {
    match number {
        0..4 => format!("user{number}").into_bytes(),
        // These are as long as numbers.
        4..12 => format!("user{number:04}").into_bytes(),
        12..18 => {
            let number = [i64::MIN, -1, 0, 1, 300, i64::MAX][number - 12];
            (number ^ i64::MIN).to_be_bytes().into()
        }
        18 => ODD_GROUP.into(),
        _ => odd_key(number - 19),
    }
}

pub(super) const GROUPS: usize = 24;
const NAMES: usize = 6;

/// An ID below a partition key.
fn id(ty: KeyType, number: usize) -> Part<'static> {
    match ty {
        KeyType::Text => ["\0", "10", "9", "a", "é"][number].into(),
        KeyType::Number => [i64::MIN, -1, 0, 9, 10][number].into(),
        KeyType::Bytes => [&b"\0"[..], b"\0\xFF", b"\x01", b"\xC3", b"\xFF"][number].into(),
    }
}
const IDS: usize = 5;

/// Where something with this partition key is in the collection. There is no such place if it has
/// another type there.
fn address_in<'a>(collection: &Collection, first: &'a Key, number: usize) -> Option<Address<'a>> {
    let kind = collection.kind();
    Some(match &kind.partition_key {
        Some(field) => (Part::read(first, field.ty)?, id(kind.id.ty, number)).into(),
        None => Part::read(first, kind.id.ty)?.into(),
    })
}

/// A list that goes on while other things happen.
struct Going {
    list: List,
    collection: Collection,
    /// The partition key, if it is not a list of everything.
    first: Option<Key>,
    /// What each object had since the list began. `None` means that it was not there.
    values: BTreeMap<Key, Vec<Option<Vec<u8>>>>,
    found: Vec<Key>,
}

impl Going {
    fn has(&self, key: &[u8]) -> bool {
        let (first, number, _) = split(key).unwrap();
        let is_first = |expected: &Key| expected == first;
        number == self.collection.entry().number && self.first.as_ref().is_none_or(is_first)
    }

    fn change(&mut self, changed: &Changed) {
        for (key, value) in changed {
            if self.has(key) {
                let values = self.values.entry(key.clone());
                values.or_insert_with(|| vec![None]).push(value.clone());
            }
        }
    }

    /// Gives up to this many objects, and whether it has ended. With an error, it is not at its end.
    async fn go_on(&mut self, count: usize) -> Result<bool, Error> {
        for _ in 0..count {
            let Some(listed) = self.list.next().await? else {
                self.check_end();
                return Ok(true);
            };
            let key = address_of(&listed).key_in(self.collection.entry()).unwrap();
            let is_file = self.collection.kind().holds == Holds::Files;
            let is_right = |value: &Vec<u8>| {
                let expected = (!is_file).then_some(&value[..]);
                listed.size == value.len() as u64 && listed.value.as_deref() == expected
            };
            let mut values = self.values.get(&key).into_iter().flatten().flatten();
            assert!(
                values.any(is_right),
                "{} {}",
                key.escape_ascii(),
                listed.size
            );
            if self.first.is_some() {
                let last = self.found.last();
                assert!(last.is_none_or(|last| *last < key), "it is not sorted");
            }
            self.found.push(key);
        }
        Ok(false)
    }

    /// What was there all the time came exactly once, and nothing came twice.
    fn check_end(&self) {
        let found: BTreeSet<_> = self.found.iter().collect();
        assert_eq!(found.len(), self.found.len(), "something came twice");
        for (key, values) in &self.values {
            let was_gone = values.iter().any(Option::is_none);
            assert!(was_gone || found.contains(key), "{}", key.escape_ascii());
        }
    }
}

impl World {
    /// In every second one, the disks are nearly full.
    pub(super) fn new(seed: u64, count: usize) -> Self {
        let mut random = Random(seed);
        let limit = |_| match seed % 2 {
            0 => NO_LIMIT,
            _ => Some(NEARLY_FULL + random.below(1 << 20) as u64),
        };
        Self {
            limits: (0..count).map(limit).collect(),
            disks: (0..count as u64)
                .map(|at| FakeDisk::new(seed * 100 + at))
                .collect(),
            seed,
            random,
            collections: Story::default(),
            sure: Model::new(),
            maybe: Vec::new(),
            versions: BTreeMap::new(),
            lists: Vec::new(),
            count: 0,
            seen: Seen::default(),
        }
    }

    /// The same on copies of the disks, which nobody may have open.
    pub(super) fn copy(&self) -> Self {
        Self {
            disks: self.disks.iter().map(FakeDisk::after_kill).collect(),
            limits: self.limits.clone(),
            random: self.random.clone(),
            collections: self.collections.clone(),
            sure: self.sure.clone(),
            maybe: self.maybe.clone(),
            versions: self.versions.clone(),
            lists: Vec::new(),
            seen: Seen::default(),
            ..*self
        }
    }

    pub(super) async fn open(&self) -> Database {
        let options = some_cache(self.seed);
        let database = open_with(&self.disks, &self.limits, self.settings(), options).await;
        database.unwrap()
    }

    /// The parts of lists are normal, or so small that every list needs several.
    fn settings(&self) -> Settings {
        let list = match self.seed / 6 % 3 {
            0 => SMALL.list,
            1 => ListLimits {
                objects: 3,
                ..SMALL.list
            },
            _ => ListLimits {
                read: 2000,
                ..SMALL.list
            },
        };
        let disk = staticdb_disk::Settings {
            list,
            ..WITH_RESERVE.disk
        };
        Settings {
            disk,
            ..WITH_RESERVE
        }
    }

    fn name(&mut self) -> String {
        format!("collection {}", self.random.below(NAMES))
    }

    pub(super) async fn create(&mut self, database: &Database) {
        let name = self.name();
        let kind = self.collections.some_kind(&name, &mut self.random);
        let result = self.collections.create_in(database, &name, &kind).await;
        self.seen.created += usize::from(result.is_ok());
    }

    pub(super) async fn delete(&mut self, database: &Database) -> Result<bool, Error> {
        let name = self.name();
        let result = self.collections.delete_in(database, &name).await;
        self.seen.deleted += usize::from(matches!(result, Ok(true)));
        result
    }

    /// One commit with one partition key, in all of the collections where it has the right type.
    pub(super) async fn commit(&mut self, database: &Database) {
        let group = self.random.below(GROUPS);
        self.commit_to(database, group).await;
    }

    /// The same with the partition key that has this number.
    pub(super) async fn commit_to(&mut self, database: &Database, group: usize) {
        let first = partition_key(group);
        let mut all = database.collections();
        all.retain(|one| address_in(one, &first, 0).is_some());
        if all.is_empty() {
            return;
        }
        if self.random.chance(10) {
            let collection = &all[self.random.below(all.len())];
            return self.delete_one(collection, &first).await;
        }
        let mut changes = Changes::new();
        let check = match self.random.chance(40) {
            true => self.check(&all, &first, &mut changes).await,
            false => None,
        };
        let mut changed = Changed::new();
        let mut copied = BTreeSet::new();
        for _ in 0..=self.random.below(6) {
            let collection = &all[self.random.below(all.len())];
            let number = self.random.below(IDS);
            let address = address_in(collection, &first, number).unwrap();
            let key = address.key_in(collection.entry()).unwrap();
            if changed.contains_key(&key) {
                // Only the first change counts, and nothing gets lost silently.
                let results = [
                    changes.delete(collection, address),
                    changes.set(collection, address, *b"twice"),
                ];
                assert!(
                    results
                        .iter()
                        .all(|one| matches!(one, Err(Error::Invalid(_))))
                );
                continue;
            }
            if self.random.chance(25) {
                changes.delete(collection, address).unwrap();
                changed.insert(key, None);
                continue;
            }
            self.count += 1;
            let most = [40, 700, 3000, 3 * BIG][self.random.below(4)];
            let size = self.random.below(most);
            let mut value = format!("{} {}", self.count, collection.name()).into_bytes();
            value.resize(value.len().max(size), self.count as u8);
            let result = if self.random.chance(25) {
                // It can be uploaded for another address first, which may be on another disk.
                let mut other = partition_key(self.random.below(GROUPS));
                if address_in(collection, &other, number).is_none() {
                    other.clone_from(&first);
                }
                let for_other = address_in(collection, &other, number).unwrap();
                let Ok(upload) = collection.upload(for_other, &value[..], None).await else {
                    continue;
                };
                let [here, there] = [&first, &other].map(|key| store_of(database, key).ok());
                if here != there && value.len() >= SMALL.most_small {
                    copied.insert(key.clone());
                }
                changes.set_uploaded(collection, address, upload)
            } else {
                changes.set(collection, address, value.clone())
            };
            result.unwrap();
            changed.insert(key, Some(value));
        }
        if changed.is_empty() {
            return;
        }
        let holds = check.as_ref().is_none_or(|(_, holds)| *holds);
        let mut unclear = all.iter().filter(|one| one.entry().is_closing);
        let is_unclear = unclear.any(|one| {
            let mut keys = changed.keys().chain(check.as_ref().map(|(key, _)| key));
            keys.any(|key| number_in(key) == one.entry().number)
        });
        let needs_room = changed.values().any(Option::is_some);
        match database.commit(changes).await {
            Err(Error::Unavailable) if is_unclear => self.seen.unclear += 1,
            Ok(()) | Err(Error::ResultUnknown { .. }) if is_unclear => {
                panic!("the collection can be deleted already")
            }
            Err(Error::Changed | Error::Exists) if !holds => self.seen.changed += 1,
            Ok(()) | Err(Error::ResultUnknown { .. }) if !holds => {
                panic!("it was based on something else")
            }
            Ok(()) => {
                self.seen.saved += 1;
                self.seen.checked += usize::from(check.is_some());
                self.seen.copied += copied.len();
                let values = changed.values().flatten();
                let large = values.filter(|value| value.len() >= SMALL.most_small);
                self.seen.large += large.count();
                for list in &mut self.lists {
                    list.change(&changed);
                }
                apply(&mut self.sure, changed);
            }
            Err(Error::ResultUnknown { .. }) => {
                self.seen.unknown += 1;
                self.maybe.push(changed);
            }
            // Nothing has changed. Deleting always works.
            Err(Error::StoreFull(_)) if needs_room => self.seen.full += 1,
            Err(Error::NotSaved { .. } | Error::Io { .. }) => self.seen.refused += 1,
            Err(Error::Unavailable) => {
                self.seen.refused += 1;
                // Its disk is missing or has failed before.
                let store = store_of(database, &first).ok();
                let mut stores = database.stores().into_iter();
                let store = store.and_then(|number| stores.find(|store| store.store == number));
                assert!(store.is_none_or(|store| store.is_stopped));
            }
            Err(error) => panic!("{error}"),
        }
    }

    /// Deletes an object in a commit of its own, which says whether there was one.
    async fn delete_one(&mut self, collection: &Collection, first: &Key) {
        let address = address_in(collection, first, self.random.below(IDS)).unwrap();
        let key = address.key_in(collection.entry()).unwrap();
        let was_there = self.sure.contains_key(&key);
        let changed = Changed::from([(key, None)]);
        match collection.delete(address).await {
            Ok(found) => {
                assert_eq!(found, was_there);
                self.seen.alone += usize::from(found);
                for list in &mut self.lists {
                    list.change(&changed);
                }
                apply(&mut self.sure, changed);
            }
            Err(Error::ResultUnknown { .. }) => self.maybe.push(changed),
            Err(Error::NotSaved { .. } | Error::Io { .. } | Error::Unavailable) => {}
            Err(error) => panic!("{error}"),
        }
    }

    /// Adds a check for one object with this partition key. Its version is the current one, or was read
    /// some time ago, or there has to be none. Gives its key and whether the check holds.
    async fn check(
        &mut self,
        all: &[Collection],
        first: &Key,
        changes: &mut Changes,
    ) -> Option<(Key, bool)> {
        let known = self.versions.iter().filter_map(|(key, seen)| {
            let (own, number, _) = split(key)?;
            let collection = all.iter().find(|one| one.entry().number == number)?;
            let address = read_back(key, collection.kind())?;
            (own == *first).then_some((collection, address, key, seen))
        });
        let known: Vec<_> = known.collect();
        if known.is_empty() {
            return None;
        }
        let (collection, address, key, seen) = known[self.random.below(known.len())];
        let now = collection.get_with_version(address).await.ok()?;
        let now = now.map(|(value, version)| (version, value.to_vec()));
        let holds = now.as_ref().is_some_and(|(version, _)| *version == seen.0);
        assert!(
            !holds || now.as_ref() == Some(seen),
            "a version of two values"
        );
        if self.random.chance(30) {
            changes.check_new(collection, address).unwrap();
            return Some((key.clone(), now.is_none()));
        }
        let (version, holds) = match now {
            Some((version, _)) if self.random.chance(50) => (version, true),
            _ => (seen.0, holds),
        };
        changes.check(collection, address, version).unwrap();
        Some((key.clone(), holds))
    }

    /// Reads one object. A commit that is not certain cannot be seen.
    pub(super) async fn read(&mut self, database: &Database, can_be_missing: bool) {
        let first = partition_key(self.random.below(GROUPS));
        let number = self.random.below(IDS);
        for collection in database.collections() {
            let Some(address) = address_in(&collection, &first, number) else {
                continue;
            };
            let key = address.key_in(collection.entry()).unwrap();
            let found = match collection.get_with_version(address).await {
                Ok(Some((value, version))) => {
                    let value = value.to_vec();
                    self.versions.insert(key.clone(), (version, value.clone()));
                    Some(value)
                }
                Ok(None) => None,
                Err(Error::Unavailable) if can_be_missing => continue,
                Err(error) => panic!("{error}"),
            };
            let is_right = found.as_ref() == self.sure.get(&key);
            // If this opening is the first one after an unknown result, both are possible.
            let mut maybe = self.maybe.iter().filter_map(|changed| changed.get(&key));
            let is_possible = can_be_missing && maybe.any(|value| *value == found);
            assert!(
                is_right || is_possible,
                "{} {}",
                collection.name(),
                key.escape_ascii()
            );
        }
    }

    /// Begins a list of this partition key, or of everything.
    fn begin(&self, collection: &Collection, first: Option<Key>) -> Result<Going, Error> {
        let ty = collection.kind().partition_key.as_ref().map(|one| one.ty);
        let part = first.as_ref().map(|first| Part::read(first, ty.unwrap()));
        let mut going = Going {
            list: collection.list(part.map(Option::unwrap))?,
            collection: collection.clone(),
            first,
            values: BTreeMap::new(),
            found: Vec::new(),
        };
        let there = self.sure.iter().filter(|(key, _)| going.has(key));
        let there = there.map(|(key, value)| (key.clone(), vec![Some(value.clone())]));
        going.values = there.collect();
        Ok(going)
    }

    /// Which partition keys could be listed in this collection.
    fn firsts(collection: &Collection) -> Vec<Key> {
        let has_any = collection.kind().partition_key.is_some();
        let mut all: Vec<_> = (0..GROUPS).map(partition_key).collect();
        all.retain(|first| has_any && address_in(collection, first, 0).is_some());
        all
    }

    /// Begins a list, or goes on with one. One that has ended for whatever reason is gone.
    async fn list(&mut self, database: &Database) {
        let all = database.collections();
        if self.lists.len() < 4 && !all.is_empty() {
            let collection = &all[self.random.below(all.len())];
            let mut firsts = Self::firsts(collection);
            let is_whole = firsts.is_empty() || self.random.chance(70);
            let first = (!is_whole).then(|| firsts.swap_remove(self.random.below(firsts.len())));
            let list = self.begin(collection, first).unwrap();
            self.lists.push(list);
        }
        if !self.lists.is_empty() {
            let at = self.random.below(self.lists.len());
            let count = self.random.below(12);
            match self.lists[at].go_on(count).await {
                Ok(false) => return,
                Ok(true) => {
                    self.seen.listed += 1;
                    let mut values = self.lists[at].values.values();
                    self.seen.moved += usize::from(values.any(|values| values.len() > 1));
                }
                error => {
                    assert!(self.lists[at].collection.entry().check_exists().is_err());
                    assert_deleted(error);
                }
            }
            self.lists.swap_remove(at);
        }
    }

    /// Lists everything in all ways. As long as a disk is missing, some of that is impossible, and
    /// commits that are not certain can be there or not.
    async fn list_all(&self, database: &Database) {
        let is_missing = !database.missing().is_empty();
        for collection in database.collections() {
            let firsts = Self::firsts(&collection).into_iter().map(Some);
            for first in firsts.chain([None]) {
                let can_work = match &first {
                    Some(first) => store_of(database, first).is_ok(),
                    None => !is_missing,
                };
                let mut list = match self.begin(&collection, first) {
                    Ok(list) => list,
                    Err(error) => {
                        assert!(matches!(error, Error::Unavailable) && !can_work, "{error}");
                        continue;
                    }
                };
                assert!(can_work, "nobody knows whether that is all");
                for changed in &self.maybe {
                    list.change(changed);
                }
                assert!(list.go_on(usize::MAX).await.unwrap());
            }
        }
    }

    /// The database is gone. Whatever a list still gives is right, and it does not end too early.
    async fn end_lists(&mut self) {
        for mut list in std::mem::take(&mut self.lists) {
            match list.go_on(usize::MAX).await {
                Ok(is_over) => assert!(is_over),
                Err(Error::Unavailable) => {}
                error => assert_deleted(error),
            }
        }
    }

    /// Opens the database without threads and compares everything that is on the disks with the
    /// model.
    pub(super) fn inspect(&mut self) {
        let quiet = Quiet::open(&self.disks, false).unwrap();
        self.collections.after_opening(&quiet.collections());
        let kinds = quiet.collections().into_iter();
        let kinds: BTreeMap<_, _> = kinds.map(|one| (one.number, one.kind)).collect();
        // Only what was deleted is gone. The list was compared before.
        self.sure
            .retain(|key, _| kinds.contains_key(&number_in(key)));
        for changed in &mut self.maybe {
            changed.retain(|key, _| kinds.contains_key(&number_in(key)));
        }
        let mut found = Model::new();
        for (at, (store, _)) in quiet.stores.iter().enumerate() {
            check_slots(store);
            for (key, object) in objects(store) {
                let (first, number, _) = split(&key).expect("only addresses are saved");
                let kind = kinds.get(&number).expect("a collection is not in the list");
                assert!(read_back(&key, kind).is_some(), "a key of another kind");
                let expected = quiet.table.find(first).unwrap();
                assert_eq!(at, expected, "an object is on the wrong disk");
                found.insert(key, object.to_vec());
            }
        }
        for changed in std::mem::take(&mut self.maybe) {
            let is_new = |(key, value): (&Key, &Option<Vec<u8>>)| found.get(key) == value.as_ref();
            // If not all of it is there, nothing of it can be. That is checked below.
            if changed.iter().all(is_new) {
                self.seen.unknown_but_there += 1;
                apply(&mut self.sure, changed);
            }
        }
        let keys: BTreeSet<_> = found.keys().chain(self.sure.keys()).collect();
        for key in keys {
            let [found, expected] = [&found, &self.sure].map(|model| model.get(key));
            // The values are too long for a message.
            let start = |value: Option<&Vec<u8>>| {
                value.map(|value| value[..value.len().min(20)].escape_ascii().to_string())
            };
            assert!(
                found == expected,
                "{} is {:?} instead of {:?}",
                key.escape_ascii(),
                start(found),
                start(expected)
            );
        }
    }

    /// Opens the database without one of its disks. What can be read is right, and it can be changed.
    async fn leave_one_out(&mut self) {
        let left_out = self.random.below(self.disks.len());
        self.leave_out(left_out).await;
    }

    pub(super) async fn leave_out(&mut self, left_out: usize) {
        let (mut some, mut limits) = (self.disks.clone(), self.limits.clone());
        some.remove(left_out);
        limits.remove(left_out);
        let options = Options {
            without_missing: true,
            ..some_cache(self.seed)
        };
        let database = open_with(&some, &limits, self.settings(), options).await;
        let database = database.unwrap();
        self.seen.left_out += 1;
        assert_eq!(database.missing().len(), 1);
        self.collections
            .after_opening_some(&database.router.collections().all());
        self.list_all(&database).await;
        for _ in 0..10 {
            self.read(&database, true).await;
            // What is not certain can be there or not, so nothing is changed on top of it.
            if self.maybe.is_empty() {
                self.commit(&database).await;
            }
        }
        let result = database.create_collection("too early", &PLAIN).await;
        assert!(matches!(result, Err(Error::Missing(_))));
        let result = self.delete(&database).await;
        assert!(matches!(result, Err(Error::Missing(_))));
        database.close().await;
    }

    /// After some time, nothing of the deleted collections is on any disk.
    pub(super) async fn clear_out(&mut self) {
        let database = self.open().await;
        database.compact().await.unwrap();
        database.close().await;
        let quiet = Quiet::open(&self.disks, false).unwrap();
        let numbers: BTreeSet<_> = quiet.collections().iter().map(|one| one.number).collect();
        for (store, _) in &quiet.stores {
            let all = everything(store.shared()).into_iter();
            for (key, _) in all {
                assert!(numbers.contains(&number_in(&key)), "a deleted object");
            }
        }
        drop(quiet);
        self.inspect();
    }

    /// One of the disks fails in one of the next steps.
    fn plan_fault(&mut self, most: usize) {
        let step = 1 + self.random.below(most) as u64;
        let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
        let fault = faults[self.random.below(4)](step);
        self.disks[self.random.below(self.disks.len())].plan(fault);
    }

    async fn live(&mut self) {
        let database = self.open().await;
        self.collections
            .after_opening(&database.router.collections().all());
        self.list_all(&database).await;
        if self.random.chance(80) {
            self.plan_fault(400);
        }
        let before = self.seen.full;
        for _ in 0..self.random.below(110) {
            match self.random.below(100) {
                0..8 => self.create(&database).await,
                8..11 => drop(self.delete(&database).await),
                11..70 => self.commit(&database).await,
                70..85 => self.read(&database, false).await,
                85..94 => self.list(&database).await,
                94..97 => tokio::time::sleep(Duration::from_millis(3)).await,
                _ => drop(database.compact().await),
            }
        }
        self.seen.full_lives += usize::from(self.seen.full > before);
        if self.random.chance(30) {
            // Something goes wrong while a collection is deleted.
            self.plan_fault(12);
            let _ = self.delete(&database).await;
        }
        // The program ends in the middle of everything that goes on in the background.
        self.disks = match self.random.chance(70) {
            true => {
                let disks = pull_the_plug(&self.disks, &mut self.random);
                drop(database);
                disks
            }
            false => {
                database.close().await;
                pull_the_plug(&self.disks, &mut self.random)
            }
        };
        self.end_lists().await;
    }
}

/// The number of the collection in a key.
fn number_in(key: &[u8]) -> CollectionNo {
    let (_, number, _) = split(key).expect("only addresses are saved");
    number
}

fn apply(model: &mut Model, changed: Changed) {
    for (key, value) in changed {
        match value {
            Some(value) => drop(model.insert(key, value)),
            None => drop(model.remove(&key)),
        }
    }
}

fn run(seed: u64) -> Seen {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    let runtime = builder.enable_time().build().unwrap();
    let mut world = World::new(seed, 1 + seed as usize / 2 % 3);
    for _ in 0..6 {
        runtime.block_on(world.live());
        if world.disks.len() > 1 && world.random.chance(30) {
            runtime.block_on(world.leave_one_out());
        }
        world.inspect();
    }
    runtime.block_on(world.clear_out());
    world.seen
}

/// `WORLDS=<first>..<last>` says which seeds to use, if not the usual ones. The threads of the
/// database are not the same every time, so a seed that has failed may not fail again.
#[test]
fn a_database_is_the_same_as_a_simple_model() {
    const THREADS: u64 = 12;
    let seeds = match std::env::var("WORLDS") {
        Ok(seeds) => {
            let (first, last) = seeds.split_once("..").expect("two numbers");
            first.parse().unwrap()..last.parse().unwrap()
        }
        Err(_) => 0..120,
    };
    let start = |thread: u64| {
        let seeds = seeds.clone().filter(|seed| seed % THREADS == thread);
        seeds.fold([0; 17], |sum, seed| {
            let seen = std::panic::catch_unwind(|| run(seed));
            let seen = seen.unwrap_or_else(|_| panic!("seed {seed} failed, see above"));
            std::array::from_fn(|at| sum[at] + seen.all()[at])
        })
    };
    let seen = thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|thread| scope.spawn(move || start(thread)))
            .collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 17], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!(
        "saved, refused, unknown, but there, created, deleted, left out, unclear, large, copied, \
         full, lives, checked, changed, alone, listed, moved:\n{seen:?}"
    );
    // All of this has to happen, but not always equally often.
    assert!(seen.iter().all(|&count| count > 2), "{seen:?}");
    let [
        ..,
        large,
        copied,
        full,
        full_lives,
        checked,
        changed,
        alone,
        listed,
        moved,
    ] = seen;
    let lives = 6 * (seeds.end - seeds.start) as usize;
    assert!(large > 4 * lives && copied > lives / 3 && full > 3 * lives && full_lives > lives / 6);
    assert!(checked > lives && changed > lives / 4 && alone > lives / 4);
    assert!(listed > lives && moved > lives / 4);
}
