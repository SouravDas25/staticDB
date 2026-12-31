//! The list of a store's sorted tables and large values, and where reading the WAL starts.
//!
//! Each group is one complete change of the list. When the file gets long, a new one
//! with only the current list replaces it. The list itself is not kept in memory.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::sync::Arc;

use crate::large::{read_large, write_large};
use crate::table::{TableInfo, read_table, write_table};
use crate::wal::WalStart;
use staticdb_files::{Disk, FileKind, Log, LogId, OwnerId, PlaceInfo, SaveError};
use staticdb_types::{Bound, CommitNo, Error, Input, KeyId, Problem, read_bound, write_bound};

pub const MANIFEST: &str = "MANIFEST";

const ENTRY_HEAD: usize = 8;
const ADD_TABLE: u8 = 1;
const REMOVE_TABLE: u8 = 2;
const WAL_START: u8 = 3;
const SAVED: u8 = 4;
const TABLE_START: u8 = 5;
const LARGE_VALUE: u8 = 6;
const NO_LARGE_VALUE: u8 = 7;
// Older versions had others in between.
const REPLACE_TABLE: u8 = 14;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// If the table is not in a level, its commits are newer than those in all others.
    AddTable(TableInfo),
    RemoveTable(OwnerId),
    /// This one takes the place of the first one, also in the order. It has the same objects, or all
    /// that are still needed. If it is the same table, only its marks are new.
    ReplaceTable(OwnerId, TableInfo),
    /// From now on, a table counts only from this point on.
    TableStart(OwnerId, Bound),
    /// Everything before this is in sorted tables.
    WalStart(WalStart),
    /// The last commit that is in sorted tables.
    Saved(CommitNo),
    /// The large value of this key, or that it no longer has one.
    LargeValue(KeyId, Option<PlaceInfo>),
}

/// What the manifest says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contents {
    pub wal_start: WalStart,
    pub last_commit: CommitNo,
    /// Those that are not in a level are in order, oldest first.
    pub tables: Vec<TableInfo>,
    pub large: HashMap<KeyId, PlaceInfo>,
}

impl Contents {
    /// What a new store has.
    fn new() -> Self {
        Self {
            wal_start: WalStart::FIRST,
            last_commit: CommitNo(0),
            tables: Vec::new(),
            large: HashMap::new(),
        }
    }

    /// The changes that turn an empty list into this one, ready to be written.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_change(&mut out, &Change::WalStart(self.wal_start));
        write_change(&mut out, &Change::Saved(self.last_commit));
        for table in &self.tables {
            write_change(&mut out, &Change::AddTable(table.clone()));
        }
        for (key, info) in &self.large {
            write_change(&mut out, &Change::LargeValue(*key, Some(info.clone())));
        }
        out
    }
}

/// What the changes up to some point say. Each one takes about the same time, however many tables
/// there are.
struct Replay {
    /// The tables are missing until the end.
    contents: Contents,
    /// Each one comes with a number that says where it is in the order.
    tables: HashMap<OwnerId, (u64, TableInfo)>,
    /// Where the tables of the levels start.
    starts: BTreeSet<(u8, Bound)>,
    /// How many tables were ever added.
    added: u64,
}

impl Replay {
    fn new() -> Self {
        Self {
            contents: Contents::new(),
            tables: HashMap::new(),
            starts: BTreeSet::new(),
            added: 0,
        }
    }

    fn apply(&mut self, change: Change) -> Result<(), Problem> {
        match change {
            Change::AddTable(table) => {
                self.added += 1;
                self.put(self.added, table)?;
            }
            Change::RemoveTable(owner) => {
                self.take(owner)?;
            }
            Change::ReplaceTable(owner, table) => {
                let (order, before) = self.take(owner)?;
                if (before.level, &before.start) != (table.level, &table.start) {
                    return Err("a table took the place of one that was somewhere else");
                }
                self.put(order, table)?;
            }
            Change::TableStart(owner, start) => {
                let (order, before) = self.take(owner)?;
                if start <= before.start {
                    return Err("the start of a table moved back");
                }
                self.put(order, TableInfo { start, ..before })?;
            }
            Change::WalStart(start) => self.contents.wal_start = start,
            Change::Saved(last_commit) => self.contents.last_commit = last_commit,
            Change::LargeValue(key, Some(info)) => {
                self.contents.large.insert(key, info);
            }
            Change::LargeValue(key, None) => {
                self.contents.large.remove(&key);
            }
        }
        Ok(())
    }

    /// In a level, no two tables start at the same point.
    fn put(&mut self, order: u64, table: TableInfo) -> Result<(), Problem> {
        let is_free = table.level == 0 || self.starts.insert((table.level, table.start.clone()));
        if is_free && self.tables.insert(table.owner(), (order, table)).is_none() {
            return Ok(());
        }
        Err("a table is listed twice")
    }

    fn take(&mut self, owner: OwnerId) -> Result<(u64, TableInfo), Problem> {
        let table = self.tables.remove(&owner);
        let (order, table) = table.ok_or("a changed table was never added")?;
        self.starts.remove(&(table.level, table.start.clone()));
        Ok((order, table))
    }

    fn finish(self) -> Contents {
        let mut tables: Vec<_> = self.tables.into_values().collect();
        tables.sort_unstable_by_key(|&(order, _)| order);
        Contents {
            tables: tables.into_iter().map(|(_, table)| table).collect(),
            ..self.contents
        }
    }
}

pub struct Manifest {
    disk: Arc<dyn Disk>,
    store_no: u32,
    log: Log,
    /// The size from which on a new file is worth it, whatever the list's own size.
    enough: u64,
    /// The size at which the next change starts a new file.
    limit: u64,
}

impl Manifest {
    /// Makes the manifest of a store without tables.
    pub fn create(disk: &dyn Disk, store_no: u32) -> io::Result<()> {
        Log::create(disk, &id(store_no), 1, Some(&Contents::new().encode()))?;
        Ok(())
    }

    /// Opens the manifest and gives what it says.
    pub fn open(
        disk: Arc<dyn Disk>,
        store_no: u32,
        enough: u64,
    ) -> Result<(Self, Contents), Error> {
        let (log, contents) = read(&*disk, store_no)?;
        let manifest = Self {
            disk,
            store_no,
            log,
            limit: limit(contents.encode().len(), enough),
            enough,
        };
        Ok((manifest, contents))
    }

    /// Saves these changes together. Afterwards either all of them are saved or none.
    pub fn change(&mut self, changes: &[Change]) -> Result<(), SaveError> {
        // Fails if an earlier flush did. Otherwise a new file would hide that.
        self.log.cut_tail()?;
        if self.log.size() >= self.limit {
            self.write_again()?;
        }
        self.log.save(|out| {
            for change in changes {
                write_change(out, change);
            }
        })
    }

    /// Replaces the file with a new one that has only the current list.
    fn write_again(&mut self) -> Result<(), SaveError> {
        let not_saved = |error| match error {
            Error::Io { error, .. } => SaveError::NotSaved(io::Error::new(error.kind(), error)),
            error => SaveError::NotSaved(io::Error::other(error)),
        };
        let (log, contents) = read(&*self.disk, self.store_no).map_err(not_saved)?;
        // Damage to the last change looks like a crash. But this file was written completely,
        // and a new one without that change would hide that something is missing.
        if (log.next_group(), log.size()) != (self.log.next_group(), self.log.size()) {
            let problem = "the last changes are damaged";
            return Err(not_saved(Error::damaged(MANIFEST, log.size(), problem)));
        }
        let contents = contents.encode();
        self.log = Log::create(&*self.disk, &id(self.store_no), 1, Some(&contents))
            .map_err(|error| self.log.not_replaced(error))?;
        self.limit = limit(contents.len(), self.enough);
        Ok(())
    }

    /// How many bytes the file has.
    pub const fn size(&self) -> u64 {
        self.log.size()
    }

    /// Whether every change is refused until the store is opened again.
    pub const fn is_stopped(&self) -> bool {
        self.log.is_stopped()
    }
}

fn read(disk: &dyn Disk, store_no: u32) -> Result<(Log, Contents), Error> {
    let mut replay = Replay::new();
    let mut is_empty = true;
    let (log, _) = Log::open(disk, &id(store_no), 1, true, |group| {
        let mut input = Input(group.entries);
        while !input.0.is_empty() {
            replay.apply(read_change(&mut input)?)?;
        }
        is_empty = false;
        Ok(())
    })?;
    // The first group is written before the file gets its name.
    if is_empty {
        return Err(Error::damaged(MANIFEST, 0, "the first change is damaged"));
    }
    Ok((log, replay.finish()))
}

fn id(store_no: u32) -> LogId {
    LogId {
        name: MANIFEST.to_owned(),
        kind: FileKind::Manifest,
        file_no: 0,
        store_no,
    }
}

/// Twice what the list needs, so that writing it again stays rare.
fn limit(list: usize, enough: u64) -> u64 {
    enough.max(2 * list as u64)
}

fn write_change(out: &mut Vec<u8>, change: &Change) {
    let start = out.len();
    let kind = match change {
        Change::AddTable(_) => ADD_TABLE,
        Change::RemoveTable(_) => REMOVE_TABLE,
        Change::WalStart(_) => WAL_START,
        Change::Saved(_) => SAVED,
        Change::TableStart(..) => TABLE_START,
        Change::LargeValue(_, Some(_)) => LARGE_VALUE,
        Change::LargeValue(_, None) => NO_LARGE_VALUE,
        Change::ReplaceTable(..) => REPLACE_TABLE,
    };
    out.extend_from_slice(&[kind, 0, 0, 0]);
    out.extend_from_slice(&[0; 4]); // The length is filled in below.
    match change {
        Change::AddTable(table) => write_table(out, table),
        Change::RemoveTable(owner) => out.extend_from_slice(&owner.0.to_le_bytes()),
        Change::ReplaceTable(owner, table) => {
            out.extend_from_slice(&owner.0.to_le_bytes());
            write_table(out, table);
        }
        Change::TableStart(owner, start) => {
            out.extend_from_slice(&owner.0.to_le_bytes());
            write_bound(out, start);
        }
        Change::WalStart(start) => {
            out.extend_from_slice(&start.file_no.to_le_bytes());
            out.extend_from_slice(&start.group_no.to_le_bytes());
        }
        Change::Saved(last_commit) => out.extend_from_slice(&last_commit.0.to_le_bytes()),
        Change::LargeValue(key, Some(info)) => write_large(out, *key, info),
        Change::LargeValue(key, None) => out.extend_from_slice(&key.0.to_le_bytes()),
    }
    let length = u32::try_from(out.len() - start - ENTRY_HEAD).expect("a change is short");
    out[start + 4..start + 8].copy_from_slice(&length.to_le_bytes());
}

fn read_change(input: &mut Input<'_>) -> Result<Change, Problem> {
    const SHORT: Problem = "a change is cut off";
    let [kind, reserved @ ..]: [u8; 4] = input.array().ok_or(SHORT)?;
    let length = input.u32().ok_or(SHORT)? as usize;
    let mut input = Input(input.take(length).ok_or(SHORT)?);
    let change = match (kind, reserved) {
        (ADD_TABLE, [0, 0, 0]) => Change::AddTable(read_table(&mut input)?),
        (REMOVE_TABLE, [0, 0, 0]) => Change::RemoveTable(OwnerId(input.u64().ok_or(SHORT)?)),
        (WAL_START, [0, 0, 0]) => Change::WalStart(WalStart {
            file_no: input.u64().ok_or(SHORT)?,
            group_no: input.u64().ok_or(SHORT)?,
        }),
        (SAVED, [0, 0, 0]) => Change::Saved(CommitNo(input.u64().ok_or(SHORT)?)),
        (TABLE_START, [0, 0, 0]) => {
            let owner = OwnerId(input.u64().ok_or(SHORT)?);
            Change::TableStart(owner, read_bound(&mut input)?)
        }
        (LARGE_VALUE, [0, 0, 0]) => {
            let (key, info) = read_large(&mut input)?;
            Change::LargeValue(key, Some(info))
        }
        (NO_LARGE_VALUE, [0, 0, 0]) => {
            let key = KeyId(u128::from_le_bytes(input.array().ok_or(SHORT)?));
            Change::LargeValue(key, None)
        }
        (REPLACE_TABLE, [0, 0, 0]) => {
            let owner = OwnerId(input.u64().ok_or(SHORT)?);
            Change::ReplaceTable(owner, read_table(&mut input)?)
        }
        _ => return Err("a change is of an unknown kind"),
    };
    if !input.0.is_empty() {
        return Err("a change is too long");
    }
    Ok(change)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clearing::Marks;
    use staticdb_files::PIECE;
    use staticdb_files::fake::{FakeDisk, Fault};
    use staticdb_files::testing::{SLOT_DATA, place_info};
    use staticdb_types::testing::{Random, odd_key};
    use staticdb_types::{ClearingNo, KeyHash};

    fn table(random: &mut Random) -> TableInfo {
        let slots: Vec<_> = (0..=random.below(3))
            .map(|_| {
                let first = random.below(1000).try_into().unwrap();
                (first, 1 + u32::try_from(random.below(9)).unwrap())
            })
            .collect();
        let count: u32 = slots.iter().map(|(_, count)| count).sum();
        // The last block has 32 bytes.
        let blocks = u64::from(count) * 16 - random.below(16) as u64;
        let size = (blocks - 1) * PIECE as u64 + 32;
        let objects = u32::try_from(random.below(1000)).unwrap();
        TableInfo {
            objects,
            deletes: objects / 3,
            first_commit: CommitNo(random.next()),
            marks: marks(random),
            level: u8::try_from(random.below(3)).unwrap(),
            start: bound(random),
            place: place_info(OwnerId(random.next()), size, &slots),
        }
    }

    fn marks(random: &mut Random) -> Marks {
        let mut numbers = [random.next(), random.next()].map(ClearingNo);
        numbers.sort_unstable();
        let [cleared, read] = numbers;
        Marks { cleared, read }
    }

    fn large(random: &mut Random) -> PlaceInfo {
        let count = 1 + u32::try_from(random.below(50)).unwrap();
        let first = u32::try_from(random.below(1000)).unwrap();
        let size = u64::from(count) * SLOT_DATA;
        place_info(OwnerId(random.next()), size - 1, &[(first, count)])
    }

    fn bound(random: &mut Random) -> Bound {
        let key = random.chance(30).then(|| odd_key(random.below(500)));
        Bound {
            hash: KeyHash(random.next()),
            key,
        }
    }

    fn open(disk: &FakeDisk) -> Result<(Manifest, Contents), Error> {
        Manifest::open(Arc::new(disk.clone()), 1, 300)
    }

    fn random_changes(contents: &Contents, random: &mut Random) -> Vec<Change> {
        let mut changes = vec![
            Change::AddTable(table(random)),
            Change::WalStart(WalStart {
                file_no: contents.wal_start.file_no + 1,
                group_no: random.next(),
            }),
            Change::Saved(CommitNo(contents.last_commit.0 + 5)),
        ];
        if contents.tables.len() > 3 {
            let old = &contents.tables[random.below(contents.tables.len())];
            changes.push(match random.below(4) {
                // Only its marks are new, or it is another one.
                0 => Change::ReplaceTable(
                    old.owner(),
                    TableInfo {
                        marks: marks(random),
                        ..old.clone()
                    },
                ),
                1 => Change::ReplaceTable(
                    old.owner(),
                    TableInfo {
                        level: old.level,
                        start: old.start.clone(),
                        ..table(random)
                    },
                ),
                _ => Change::RemoveTable(old.owner()),
            });
        }
        let key = KeyId(random.below(10) as u128);
        let is_large = random.chance(60);
        let info = is_large.then(|| large(random));
        changes.push(Change::LargeValue(key, info));
        if let Some(table) = contents.tables.first() {
            let mut start = bound(random);
            start.hash.0 = start.hash.0.saturating_add(table.start.hash.0);
            let tables = after(contents, &changes).tables;
            let is_there = tables.iter().any(|other| other.owner() == table.owner());
            if start > table.start && is_there {
                changes.push(Change::TableStart(table.owner(), start));
            }
        }
        changes
    }

    fn after(contents: &Contents, changes: &[Change]) -> Contents {
        let mut replay = replay(contents);
        for change in changes {
            replay.apply(change.clone()).unwrap();
        }
        replay.finish()
    }

    /// Goes on from here.
    fn replay(contents: &Contents) -> Replay {
        let mut replay = Replay::new();
        for table in &contents.tables {
            replay.apply(Change::AddTable(table.clone())).unwrap();
        }
        replay.contents = Contents {
            tables: Vec::new(),
            ..contents.clone()
        };
        replay
    }

    #[test]
    fn the_layout_matches_the_design() {
        let mut out = Vec::new();
        write_change(
            &mut out,
            &Change::AddTable(TableInfo {
                objects: 30,
                deletes: 5,
                first_commit: CommitNo(8),
                marks: Marks {
                    cleared: ClearingNo(9),
                    read: ClearingNo(10),
                },
                level: 2,
                start: Bound {
                    hash: KeyHash(6),
                    key: Some((*b"abc").into()),
                },
                // 40 blocks, the last one with 32 bytes.
                place: place_info(OwnerId(7), 159_152, &[(3, 2), (9, 1)]),
            }),
        );
        let mut expected = vec![1, 0, 0, 0, 79, 0, 0, 0, 30, 0, 0, 0, 5, 0, 0, 0];
        for number in [8_u64, 9, 10] {
            expected.extend_from_slice(&number.to_le_bytes());
        }
        expected.extend_from_slice(b"\x02\0\x03\0\x06\0\0\0\0\0\0\0abc");
        expected.extend_from_slice(&7_u64.to_le_bytes());
        expected.extend_from_slice(&159_152_u64.to_le_bytes());
        for number in [3_u32, 2, 9, 1] {
            expected.extend_from_slice(&number.to_le_bytes());
        }
        assert_eq!(out, expected);

        // The same with the number of another table in front.
        let table = read_change(&mut Input(&out)).unwrap();
        let Change::AddTable(table) = table else {
            panic!("it was one");
        };
        let mut out = Vec::new();
        write_change(&mut out, &Change::ReplaceTable(OwnerId(3), table));
        assert_eq!(out[..8], [14, 0, 0, 0, 87, 0, 0, 0]);
        assert_eq!(
            (&out[8..16], &out[16..]),
            (&3_u64.to_le_bytes()[..], &expected[8..])
        );

        let mut out = Vec::new();
        write_change(&mut out, &Change::TableStart(OwnerId(7), Bound::START));
        assert_eq!(out[..8], [5, 0, 0, 0, 18, 0, 0, 0]);
        assert_eq!((out[8], &out[9..]), (7, &[0; 17][..]));

        let info = place_info(OwnerId(7), 100_000, &[(3, 2)]);
        let mut out = Vec::new();
        write_change(&mut out, &Change::LargeValue(KeyId(5), Some(info)));
        assert_eq!(out[..8], [6, 0, 0, 0, 40, 0, 0, 0]);
        assert_eq!((out[8], &out[9..24]), (5, &[0; 15][..]));
        assert_eq!(out[24..32], 7_u64.to_le_bytes());
        assert_eq!(out[32..40], 100_000_u64.to_le_bytes());
        assert_eq!(out[40..], [3, 0, 0, 0, 2, 0, 0, 0]);
        let mut out = Vec::new();
        write_change(&mut out, &Change::LargeValue(KeyId(5), None));
        assert_eq!((&out[..8], out.len()), (&[7, 0, 0, 0, 16, 0, 0, 0][..], 24));

        let mut out = Vec::new();
        write_change(&mut out, &Change::Saved(CommitNo(9)));
        assert_eq!(out, [4, 0, 0, 0, 8, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0]);
    }

    /// Cuts the power at every step of many changes, some of which replace the file.
    #[test]
    fn power_cut_at_every_step() {
        // Gives what is certain, and what may be there instead.
        let work = |disk: &FakeDisk| -> Option<(Contents, Contents)> {
            Manifest::create(disk, 1).ok()?;
            let mut random = Random(3);
            let (mut manifest, mut now) = open(disk).ok()?;
            for _ in 0..30 {
                let changes = random_changes(&now, &mut random);
                let next = after(&now, &changes);
                if manifest.change(&changes).is_err() {
                    return Some((now, next));
                }
                now = next;
            }
            Some((now.clone(), now))
        };
        let disk = FakeDisk::new(1);
        work(&disk).unwrap();
        let steps = disk.steps();
        // Every change takes two steps, and a new file takes six more.
        assert!(steps > 100, "{steps}");
        let mut outcomes = [0; 2];
        for step in 1..=steps {
            let disk = FakeDisk::new(1);
            disk.plan(Fault::PowerCut(step));
            let Some((sure, maybe)) = work(&disk) else {
                continue; // It was not finished yet.
            };
            for seed in 0..20 {
                let disk = disk.after_power_cut(seed);
                let found = open(&disk).unwrap().1;
                assert!(found == sure || found == maybe, "step {step}, seed {seed}");
                outcomes[usize::from(found == maybe)] += 1;
            }
        }
        assert!(outcomes.iter().all(|&count| count > 100), "{outcomes:?}");
    }

    #[test]
    fn a_failed_change_can_be_tried_again() {
        for step in 1..=10 {
            let disk = FakeDisk::new(step);
            Manifest::create(&disk, 1).unwrap();
            let mut random = Random(step);
            let (mut manifest, mut before) = open(&disk).unwrap();
            while manifest.log.size() < manifest.limit {
                let changes = random_changes(&before, &mut random);
                manifest.change(&changes).unwrap();
                before = after(&before, &changes);
            }
            // The next one makes a new file first. It reads the old one, which writes and
            // flushes its last change again. Then come create, write, flush, rename, and a flush
            // of the file and of its folder.
            let changes = random_changes(&before, &mut random);
            disk.plan(Fault::Fail(step));
            let error = manifest.change(&changes).unwrap_err();
            let is_flush = [5, 7, 8, 10].contains(&step);
            assert_eq!(manifest.is_stopped(), is_flush, "step {step}: {error:?}");
            let again = manifest.change(&changes);
            if is_flush {
                assert!(matches!(again, Err(SaveError::Stopped)));
            } else {
                again.unwrap();
                let expected = after(&before, &changes);
                for seed in 0..20 {
                    let (_, contents) = open(&disk.after_power_cut(seed)).unwrap();
                    assert_eq!(contents, expected);
                }
            }
        }
    }

    /// The file is written again while its last change is damaged. The new one must not hide
    /// that.
    #[test]
    fn writing_it_again_does_not_hide_damage() {
        let disk = FakeDisk::new(1);
        Manifest::create(&disk, 1).unwrap();
        let mut random = Random(1);
        let (mut manifest, mut contents) = open(&disk).unwrap();
        let mut start = 0;
        while manifest.log.size() < manifest.limit {
            start = disk.read(MANIFEST).len();
            let changes = random_changes(&contents, &mut random);
            manifest.change(&changes).unwrap();
            contents = after(&contents, &changes);
        }
        let good = disk.read(MANIFEST);
        let changes = random_changes(&contents, &mut random);
        for at in start..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1;
            disk.overwrite(MANIFEST, &bad);
            let error = manifest.change(&changes).unwrap_err();
            assert!(matches!(error, SaveError::NotSaved { .. }), "{error:?}");
            assert_eq!(disk.read(MANIFEST).len(), good.len());
        }
        disk.overwrite(MANIFEST, &good);
        manifest.change(&changes).unwrap();
        assert_eq!(open(&disk).unwrap().1, after(&contents, &changes));
    }

    #[test]
    fn damage_is_noticed() {
        let disk = FakeDisk::new(1);
        assert!(matches!(open(&disk), Err(Error::Damaged { .. })));
        Manifest::create(&disk, 1).unwrap();
        let mut random = Random(5);
        // It is not written again here, so every change stays where it is.
        let manifest = Manifest::open(Arc::new(disk.clone()), 1, 1 << 20);
        let (mut manifest, new) = manifest.unwrap();
        let changes = random_changes(&new, &mut random);
        manifest.change(&changes).unwrap();
        let before = after(&new, &changes);
        let start = manifest.log.size();
        let changes = random_changes(&before, &mut random);
        manifest.change(&changes).unwrap();

        let bytes = disk.read(MANIFEST);
        for at in 0..bytes.len() {
            let mut bad = bytes.clone();
            bad[at] ^= 1;
            disk.overwrite(MANIFEST, &bad);
            match open(&disk) {
                // It looks like a crash. The store notices it if WAL files are missing.
                Ok((_, contents)) => {
                    assert!(at as u64 >= start);
                    assert_eq!(contents, before);
                }
                Err(Error::Damaged { .. }) => assert!((at as u64) < start),
                Err(error) => panic!("{error}"),
            }
        }
        // Not even one change is left.
        disk.overwrite(MANIFEST, &bytes[..60]);
        assert!(matches!(open(&disk), Err(Error::Damaged { .. })));
    }

    /// New tables are listed from oldest to newest, whatever happens to some of them.
    #[test]
    fn tables_stay_in_order() {
        let mut random = Random(2);
        let mut new = || TableInfo {
            level: 0,
            ..table(&mut random)
        };
        let mut tables: Vec<_> = (0..20).map(|_| new()).collect();
        let mut changes: Vec<_> = tables.iter().cloned().map(Change::AddTable).collect();
        let end = Bound {
            hash: KeyHash(u64::MAX),
            key: None,
        };
        let other = TableInfo {
            start: tables[5].start.clone(),
            ..new()
        };
        changes.extend([
            Change::TableStart(tables[7].owner(), end.clone()),
            Change::ReplaceTable(tables[5].owner(), other.clone()),
            Change::RemoveTable(tables[3].owner()),
        ]);
        tables[7].start = end;
        tables[5] = other;
        tables.remove(3);
        assert_eq!(after(&Contents::new(), &changes).tables, tables);
    }

    /// In a level, a start is free again once its table is gone or starts later. Two tables with
    /// the same start or owner number are damage, even if one of them is removed later.
    #[test]
    fn no_table_is_listed_twice() {
        let mut random = Random(1);
        let [first, second] = [(); 2].map(|()| TableInfo {
            level: 1,
            ..table(&mut random)
        });
        let same_start = TableInfo {
            start: first.start.clone(),
            ..second.clone()
        };
        let same_owner = TableInfo {
            place: first.place.clone(),
            ..second.clone()
        };
        let later = Bound {
            hash: KeyHash(first.start.hash.0 + 1),
            key: None,
        };
        let at_later = TableInfo {
            start: later.clone(),
            ..second.clone()
        };
        let add = Change::AddTable;
        let remove = |table: &TableInfo| Change::RemoveTable(table.owner());
        let move_first = Change::TableStart(first.owner(), later);
        for (changes, is_good) in [
            (vec![remove(&first), add(same_start.clone())], true),
            (vec![move_first.clone(), add(same_start.clone())], true),
            (vec![add(same_start), remove(&second)], false),
            (vec![add(same_owner), remove(&first)], false),
            (
                vec![move_first.clone(), add(at_later.clone()), remove(&second)],
                false,
            ),
            (vec![add(at_later), move_first, remove(&second)], false),
        ] {
            let disk = FakeDisk::new(1);
            Manifest::create(&disk, 1).unwrap();
            let (mut manifest, _) = open(&disk).unwrap();
            let changes = [&[add(first.clone())], &changes[..]].concat();
            manifest.change(&changes).unwrap();
            let result = open(&disk).map(drop);
            assert_eq!(result.is_ok(), is_good, "{changes:?}: {result:?}");
            assert!(is_good || matches!(result, Err(Error::Damaged { .. })));
        }
    }

    /// Changes with a good checksum can still be nonsense from another version.
    #[test]
    fn nonsense_is_an_error() {
        let mut random = Random(1);
        let good = TableInfo {
            level: 1,
            ..table(&mut random)
        };
        let contents = after(&Contents::new(), &[Change::AddTable(good.clone())]);
        let other = place_info(OwnerId(1), 32, &[(1, 1)]);
        let same_place = TableInfo {
            place: other.clone(),
            ..good.clone()
        };
        let new = TableInfo {
            level: 0,
            ..same_place.clone()
        };
        let mut two = replay(&contents);
        two.apply(Change::AddTable(new)).unwrap();
        let twice = Change::ReplaceTable(good.owner(), same_place.clone());
        assert!(two.apply(twice.clone()).is_err());
        assert!(replay(&contents).apply(twice).is_ok());
        for bad in [
            Change::AddTable(good.clone()),
            Change::AddTable(TableInfo {
                level: 2,
                ..good.clone()
            }),
            Change::AddTable(same_place),
            Change::RemoveTable(OwnerId(1)),
            Change::TableStart(OwnerId(1), good.start.clone()),
            Change::TableStart(good.owner(), good.start.clone()),
            Change::ReplaceTable(OwnerId(1), good.clone()),
            Change::ReplaceTable(
                good.owner(),
                TableInfo {
                    level: 2,
                    ..good.clone()
                },
            ),
            Change::ReplaceTable(
                good.owner(),
                TableInfo {
                    start: Bound {
                        hash: KeyHash(good.start.hash.0 ^ 1),
                        key: None,
                    },
                    ..good.clone()
                },
            ),
        ] {
            assert!(replay(&contents).apply(bad).is_err());
        }

        let bytes = contents.encode();
        for cut in 1..bytes.len() {
            let mut input = Input(&bytes[..cut]);
            let mut last = Ok(());
            while last.is_ok() && !input.0.is_empty() {
                last = read_change(&mut input).map(drop);
            }
            // The start of the WAL and the last commit.
            let is_whole = [24, 40].contains(&cut);
            assert_eq!(last.is_ok(), is_whole, "cut {cut}");
        }
        // The last block of a table always has 32 bytes.
        let wrong_size = TableInfo {
            place: place_info(OwnerId(1), 33, &[(1, 1)]),
            ..good.clone()
        };
        let more_deletes = TableInfo {
            deletes: good.objects + 1,
            ..good.clone()
        };
        let wrong_marks = TableInfo {
            marks: Marks {
                cleared: ClearingNo(2),
                read: ClearingNo(1),
            },
            ..good.clone()
        };
        let tables = [good, wrong_size, more_deletes, wrong_marks];
        for (table, is_good) in tables.into_iter().zip([true, false, false, false]) {
            let mut out = Vec::new();
            write_change(&mut out, &Change::AddTable(table));
            assert_eq!(read_change(&mut Input(&out)).is_ok(), is_good);
        }
        // The size of a large value does not fit to its slots.
        let mut out = Vec::new();
        let value = Some(other);
        write_change(&mut out, &Change::LargeValue(KeyId(1), value));
        assert!(read_change(&mut Input(&out)).is_ok());
        let size = out.len() - 16..out.len() - 8;
        out[size].copy_from_slice(&(SLOT_DATA + 1).to_le_bytes());
        assert!(read_change(&mut Input(&out)).is_err());
        assert!(read_change(&mut Input(&[15, 0, 0, 0, 0, 0, 0, 0])).is_err());
        assert!(read_change(&mut Input(&[3, 1, 0, 0, 0, 0, 0, 0])).is_err());
    }
}
