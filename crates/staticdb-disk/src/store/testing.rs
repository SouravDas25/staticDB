//! What tests need to look inside a store, here and in other crates.

use super::commits::*;
use super::layers::Layers;
use super::shared::*;
use super::*;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use crate::changes::Changes;
use crate::clearing::Marks;
use crate::compaction::Limits;
use crate::levels::Part;
use crate::space::Reserve;
use crate::stored::Stored;
use staticdb_files::testing::SLOT;
use staticdb_files::{Disk, OwnerId, PageFile, Place};
use staticdb_types::{Bound, CommitNo, Error, HashRange, Key, Object, Version};

use crate::table::{Cursor, Table};
use crate::wal::Recovery;
use staticdb_files::{create_complete, random};
use staticdb_joint::settle;

/// More than any test writes.
pub const NO_LIMIT: Option<u64> = Some(1 << 40);

/// The last file of a new store.
pub const STORE: &str = "STORE";

/// Tables are full after a few commits, only some of their heads fit in memory, and the
/// manifest is often written again.
pub const SMALL: Settings = Settings {
    memory_table: 6000,
    cache: 1 << 20,
    heads: 1500,
    growth: 4 * SLOT,
    manifest: 300,
    merging: Limits {
        new_tables: 3,
        ratio: 2,
        smallest_level: 1,
        table: 1,
        new_together: 30,
        step: 6,
    },
    most_small: 2 * 4080,
    most_unflushed: 5 * 4080,
    reserve: Reserve {
        logs: 0,
        merging: 0,
        smallest_limit: 0,
    },
};

/// The same with a cache that keeps nothing, hardly anything or everything.
pub const fn with_cache(settings: Settings, seed: u64) -> Settings {
    let cache = match seed % 3 {
        0 => 0,
        1 => 6000,
        _ => 1 << 20,
    };
    Settings { cache, ..settings }
}

pub type Objects = BTreeMap<Key, Object>;
/// The same with the version of each object.
pub type Versioned = BTreeMap<Key, (Object, Version)>;

/// The newest change to each key in some layers.
type Newest = BTreeMap<Key, (CommitNo, Option<Stored>)>;

pub fn waiting(changes: Changes, ticket: Ticket) -> Waiting {
    Waiting::new(changes, ticket)
}

impl Store {
    /// Opens a store that is alone, and makes a new one if there is none.
    pub fn open(
        disk: Arc<dyn Disk>,
        settings: Settings,
        limit: Option<u64>,
    ) -> Result<(Self, Recovery), Error> {
        Self::open_with(disk, settings, limit, |opening| opening)
    }

    /// The same, but this changes something before it starts.
    pub fn open_with(
        disk: Arc<dyn Disk>,
        settings: Settings,
        limit: Option<u64>,
        change: impl FnOnce(Opening) -> Opening,
    ) -> Result<(Self, Recovery), Error> {
        let lock = disk.lock("LOCK")?.ok_or(Error::Locked)?;
        disk.flush_names("")?;
        // As in a real database, this file comes last and has the secret.
        let secret = match disk.open(STORE) {
            Ok(file) => file
                .read_all()?
                .try_into()
                .expect("it is only written here"),
            Err(_) => {
                create(&*disk, 1, [HashRange::ALL].into_iter().collect())?;
                let secret = random(&*disk)?;
                create_complete(&*disk, STORE, &secret).map_err(io::Error::from)?;
                secret
            }
        };
        let opening = change(Opening::read(disk, lock, 1, secret, settings, limit)?);
        let outcomes = settle(&[opening.standing()]).expect("nobody else can know more");
        let (store, recovery) = opening.finish(&outcomes)?;
        store.start();
        Ok((store, recovery))
    }

    /// Saves these commits together and gives the number of the first one.
    pub fn commit(&mut self, group: &[Changes]) -> Result<CommitNo, Error> {
        let (group, results): (Vec<_>, Vec<_>) = group
            .iter()
            .map(|changes| {
                let (reply, result) = tokio::sync::oneshot::channel();
                let changes = changes.clone();
                let ticket = Ticket::Own(reply);
                (waiting(changes, ticket), result)
            })
            .unzip();
        let count = results.len() as u64;
        self.save(group);
        for mut result in results {
            result.try_recv().expect("nothing has to be waited for")?;
        }
        Ok(CommitNo(self.last_commit.0 + 1 - count))
    }
}

/// Every key and its object, read from everywhere. It also checks that everything is where
/// it belongs. What is left of keys that were given away or that are not needed does not count.
pub fn objects(store: &Store) -> Objects {
    let all = versioned_objects(store).into_iter();
    all.map(|(key, (object, _))| (key, object)).collect()
}

/// The same, and which commit saved each object last.
pub fn versioned_objects(store: &Store) -> Versioned {
    let shared = store.shared();
    let layers = shared.now().0;
    let mut file = shared.open_file().unwrap();
    let mut newest = Newest::new();
    let add = |newest: &mut Newest, key: Key, commit_no: CommitNo, stored: Option<Stored>| {
        if !layers.territory.own.contains(shared.hasher.hash(&key)) {
            return;
        }
        if let Some((older, _)) = newest.insert(key, (commit_no, stored)) {
            assert!(older < commit_no, "an older change is above a newer one");
        }
    };
    let levels = layers.tables.levels.iter();
    for (depth, level) in levels.enumerate() {
        assert!(level.is_sorted_by(|a, b| a.start < b.start));
        for (at, part) in level.iter().enumerate() {
            let end = level.get(at + 1).map(|next| &next.start);
            for (key, commit_no, stored) in scan(shared, part, &mut file) {
                let hash = shared.hasher.hash(&key);
                assert!(end.is_none_or(|end| !end.is_before(hash, &key)));
                assert!(
                    depth > 0 || stored.is_some(),
                    "a delete is kept for nothing"
                );
                add(&mut newest, key, commit_no, stored);
            }
        }
    }
    for part in layers.tables.taken.iter().chain(&layers.tables.new) {
        for (key, commit_no, stored) in scan(shared, part, &mut file) {
            add(&mut newest, key, commit_no, stored);
        }
    }
    check_cache(shared, &layers, &newest);
    let full = layers.full.iter().map(|full| &full.recent);
    for recent in full.chain([&layers.recent]) {
        let result: Result<(), ()> = recent.memory.each_newest(|key, commit_no, stored| {
            add(&mut newest, Key::from(key), commit_no, stored.cloned());
            Ok(())
        });
        result.unwrap();
    }

    let mut large_values = 0;
    let mut objects = Versioned::new();
    let clearing = shared.clearing();
    for (key, (commit_no, stored)) in newest {
        if !layers.territory.own.contains(shared.hasher.hash(&key)) {
            continue;
        }
        if !clearing.is_needed(&key) {
            // Its large value is gone already, or it still knows it.
            if let Some(Stored::Large(pointer)) = &stored {
                let value = shared.large_value(shared.hasher.id(&key), pointer.owner);
                large_values += usize::from(value.is_some());
            }
            continue;
        }
        let stored = stored.map(|stored| (stored, Version(commit_no)));
        let found = shared
            .resolve(&key, stored)
            .expect("the store knows every large value that is not replaced");
        if let Some((value, version)) = found {
            large_values += usize::from(matches!(value, Value::Large(..)));
            objects.insert(key, (read(value, &mut file), version));
        }
    }
    assert_eq!(
        shared.large_values(),
        large_values,
        "a large value is left over"
    );
    objects
}

/// Everything in the cache has to be what the sorted tables have. If a memory table could not be
/// saved, it can also be from there.
fn check_cache(shared: &Shared, layers: &Layers, saved: &Newest) {
    let mut waiting = Vec::new();
    for full in &layers.full {
        let result: Result<(), ()> = full.recent.memory.each_newest(|key, commit_no, stored| {
            waiting.push((Key::from(key), commit_no, stored.cloned()));
            Ok(())
        });
        result.unwrap();
    }
    for (key, commit_no, stored) in shared.cache.objects() {
        let hash = shared.hasher.hash(&key);
        if !layers.territory.own.contains(hash) {
            // It must be gone before the range can come back.
            let mut given = layers.territory.given.iter();
            let is_listed = given.any(|(range, _)| range.contains(hash));
            assert!(is_listed, "{} is still in the cache", key.escape_ascii());
            continue;
        }
        if !shared.clearing().is_needed(&key) {
            // Nobody asks for it, and it goes when there is no more room.
            continue;
        }
        let change = (commit_no, Some(stored));
        let is_right = saved.get(&key) == Some(&change)
            || waiting.contains(&(key.clone(), change.0, change.1.clone()));
        assert!(is_right, "{} is wrong in the cache", key.escape_ascii());
    }
}

/// Readers find the same as what is in the layers, whether it is in the cache or not. Nothing may
/// wait to be shown to them.
pub fn check_readers(store: &Store, keys: impl IntoIterator<Item = Key>) {
    let shared = store.shared();
    let expected = versioned_objects(store);
    let mut file = shared.open_file().unwrap();
    for key in keys {
        // The second time, it usually comes from the cache.
        for _ in 0..2 {
            let found = match shared.get(&key).unwrap() {
                Answer::Known(found) => found,
                Answer::OnDisk(search) => shared.search(&search, &mut file).unwrap(),
            };
            let Found::Here(value) = found else {
                assert!(!expected.contains_key(&key));
                continue;
            };
            let found = value.map(|(value, version)| (read(value, &mut file), version));
            assert_eq!(found.as_ref(), expected.get(&key), "{}", key.escape_ascii());
        }
    }
    // Reading has put more into the cache.
    objects(store);
}

/// The whole value.
pub fn read(value: Value, file: &mut PageFile) -> Object {
    match value {
        Value::Small(object) => object,
        Value::Large(data_type, large) => Object {
            data_type,
            bytes: read_large(&large, file).into(),
        },
    }
}

pub fn read_large(large: &Place, file: &mut PageFile) -> Vec<u8> {
    let mut bytes = Vec::new();
    file.read_into(large, 0, usize::MAX, &mut bytes).unwrap();
    bytes
}

/// The part of a table that counts, in order.
pub fn scan(
    shared: &Shared,
    part: &Part,
    file: &mut PageFile,
) -> Vec<(Key, CommitNo, Option<Stored>)> {
    let mut all = Vec::new();
    let mut cursor = Cursor::open(&part.table, &part.start, &shared.hasher, file).unwrap();
    while let Some(now) = &mut cursor {
        all.push((
            Key::from(now.key().key),
            now.commit_no(),
            now.entry().stored(),
        ));
        if !now.advance(&shared.hasher, file).unwrap() {
            cursor = None;
        }
    }
    all
}

/// Everything that a store has anywhere: in all tables, in the memory tables, and in copies that nobody
/// uses. Gives the keys of all objects and deletes, and the large value if it says that there is one.
/// What is in a damaged table is left out.
pub fn everything(shared: &Shared) -> Vec<(Key, Option<OwnerId>)> {
    let layers = shared.now().0;
    let mut file = shared.open_file().unwrap();
    let mut found = Vec::new();
    let owner = |stored: Option<&Stored>| match stored {
        Some(Stored::Large(pointer)) => Some(pointer.owner),
        _ => None,
    };
    let copies = lock(&shared.copies);
    let copies = copies.values().flat_map(|copy| &copy.table);
    let copies: Vec<_> = copies.map(whole).collect();
    let parts = layers.tables.all().chain(&copies);
    for part in parts.filter(|part| !part.table.is_damaged()) {
        let objects = scan(shared, part, &mut file).into_iter();
        found.extend(objects.map(|(key, _, stored)| (key, owner(stored.as_ref()))));
    }
    let full = layers.full.iter().map(|full| &full.recent);
    for recent in full.chain([&layers.recent]) {
        let result: Result<(), ()> = recent.memory.each_newest(|key, _, stored| {
            found.push((key.into(), owner(stored)));
            Ok(())
        });
        result.unwrap();
    }
    found
}

fn whole(table: &Arc<Table>) -> Part {
    Part {
        table: Arc::clone(table),
        start: Bound::START,
        clean: CommitNo(0),
        marks: Marks::default(),
    }
}

/// Every slot is either free or belongs to exactly one table or large value.
pub fn check_slots(store: &Store) {
    assert_eq!(store.shared().unknown_slots(), 0);
}
