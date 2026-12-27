//! What tests need to look inside a store, here and in other crates.

use super::commits::*;
use super::shared::*;
use super::*;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use crate::changes::Changes;
use crate::compaction::Limits;
use crate::levels::Part;
use crate::space::Reserve;
use crate::stored::Stored;
use staticdb_files::testing::SLOT;
use staticdb_files::{Disk, PageFile, Place};
use staticdb_types::{CommitNo, Error, HashRange, Object};

use crate::table::Cursor;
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
    reserve: Reserve {
        logs: 0,
        merging: 0,
        smallest_limit: 0,
    },
};

pub type Objects = BTreeMap<Vec<u8>, Object>;

pub fn waiting(changes: Changes, ticket: Ticket) -> Waiting {
    Waiting {
        changes,
        ticket,
        refused: None,
    }
}

impl Store {
    /// Opens a store that is alone, and makes a new one if there is none.
    pub fn open(
        disk: Arc<dyn Disk>,
        settings: Settings,
        limit: Option<u64>,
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
        let opening = Opening::read(disk, lock, 1, secret, settings, limit)?;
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
/// it belongs. What is left of keys that were given away does not count.
pub fn objects(store: &Store) -> Objects {
    let shared = store.shared();
    let layers = shared.now().0;
    let mut file = shared.open_file().unwrap();
    let mut newest = BTreeMap::new();
    let mut add = |key: Vec<u8>, commit_no: CommitNo, stored: Option<Stored>| {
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
                add(key, commit_no, stored);
            }
        }
    }
    for part in layers.tables.taken.iter().chain(&layers.tables.new) {
        for (key, commit_no, stored) in scan(shared, part, &mut file) {
            add(key, commit_no, stored);
        }
    }
    let full = layers.full.iter().map(|full| &full.recent);
    for recent in full.chain([&layers.recent]) {
        let result: Result<(), ()> = recent.memory.each_newest(|key, commit_no, stored| {
            add(key.to_owned(), commit_no, stored.cloned());
            Ok(())
        });
        result.unwrap();
    }

    let mut large_values = 0;
    let mut objects = Objects::new();
    for (key, (_, stored)) in newest {
        if !layers.territory.own.contains(shared.hasher.hash(&key)) {
            continue;
        }
        let value = shared
            .resolve(&key, stored)
            .expect("the store knows every large value that is not replaced");
        large_values += usize::from(matches!(value, Some(Value::Large(..))));
        if let Some(value) = value {
            objects.insert(key, read(value, &mut file));
        }
    }
    assert_eq!(
        shared.large_values(),
        large_values,
        "a large value is left over"
    );
    objects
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
) -> Vec<(Vec<u8>, CommitNo, Option<Stored>)> {
    let mut all = Vec::new();
    let mut cursor = Cursor::open(&part.table, &part.start, &shared.hasher, file).unwrap();
    while let Some(now) = &mut cursor {
        all.push((
            now.key().key.to_owned(),
            now.commit_no(),
            now.entry().stored(),
        ));
        if !now.advance(&shared.hasher, file).unwrap() {
            cursor = None;
        }
    }
    all
}

/// Every slot is either free or belongs to exactly one table or large value.
pub fn check_slots(store: &Store) {
    assert_eq!(store.shared().unknown_slots(), 0);
}
