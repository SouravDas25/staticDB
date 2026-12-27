//! The list of a store's sorted tables and large values, and where reading the WAL starts.
//!
//! Each group is one complete change of the list. When the file gets long, a new one
//! with only the current list replaces it. The list itself is not kept in memory.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use crate::disk::Disk;
use crate::error::Error;
use crate::format::{FileKind, Input, Problem, write_ranges};
use crate::large::LargeInfo;
use crate::log::{Log, LogId, SaveError};
use crate::object::CommitNo;
use crate::pages::{OwnerId, SLOT_BLOCKS};
use crate::shard::{Bound, KeyHash, KeyId, ONLY_SHARD, ShardId};
use crate::slots::{SlotRange, count_slots};
use crate::wal::WalStart;

pub(crate) const MANIFEST: &str = "MANIFEST";

const ENTRY_HEAD: usize = 8;
const ADD_TABLE: u8 = 1;
const REMOVE_TABLE: u8 = 2;
const WAL_START: u8 = 3;
const SHARD: u8 = 4;
const TABLE_START: u8 = 5;
const LARGE_VALUE: u8 = 6;
const NO_LARGE_VALUE: u8 = 7;

/// What is known about a sorted table without reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableInfo {
    pub owner: OwnerId,
    pub blocks: u32,
    /// How many keys it has, deleted ones included.
    pub objects: u32,
    pub deletes: u32,
    /// The lowest commit number in the table.
    pub first_commit: CommitNo,
    /// 1 is the deepest level. 0 is for new tables, which are not in a level yet.
    pub level: u8,
    /// Everything in the table before this no longer counts.
    pub start: Bound,
    pub ranges: Vec<SlotRange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// If the table is not in a level, its commits are newer than those in all others.
    AddTable(TableInfo),
    RemoveTable(OwnerId),
    /// From now on, a table counts only from this point on.
    TableStart(OwnerId, Bound),
    /// Everything before this is in sorted tables.
    WalStart(WalStart),
    /// The last commit of this shard that is in sorted tables.
    Shard(ShardId, CommitNo),
    /// The large value of this key, or that it no longer has one.
    LargeValue(KeyId, Option<LargeInfo>),
}

/// What the manifest says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Contents {
    pub wal_start: WalStart,
    pub last_commit: CommitNo,
    /// Those that are not in a level are in order, oldest first.
    pub tables: Vec<TableInfo>,
    pub large: HashMap<KeyId, LargeInfo>,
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

    fn apply(&mut self, change: Change) -> Result<(), Problem> {
        match change {
            Change::AddTable(table) => {
                let has_same_place = |old: &TableInfo| {
                    table.level > 0 && old.level == table.level && old.start == table.start
                };
                let mut tables = self.tables.iter();
                if tables.any(|old| old.owner == table.owner || has_same_place(old)) {
                    return Err("a table is listed twice");
                }
                self.tables.push(table);
            }
            Change::RemoveTable(owner) => {
                let at = self.position(owner)?;
                self.tables.remove(at);
            }
            Change::TableStart(owner, start) => {
                let at = self.position(owner)?;
                if start <= self.tables[at].start {
                    return Err("the start of a table moved back");
                }
                self.tables[at].start = start;
            }
            Change::WalStart(start) => self.wal_start = start,
            Change::Shard(ONLY_SHARD, last_commit) => self.last_commit = last_commit,
            Change::Shard(..) => return Err("a shard is unknown"),
            Change::LargeValue(key, Some(info)) => {
                self.large.insert(key, info);
            }
            Change::LargeValue(key, None) => {
                self.large.remove(&key);
            }
        }
        Ok(())
    }

    fn position(&self, owner: OwnerId) -> Result<usize, Problem> {
        let mut tables = self.tables.iter();
        tables
            .position(|table| table.owner == owner)
            .ok_or("a changed table was never added")
    }

    /// The changes that turn an empty list into this one, ready to be written.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_change(&mut out, &Change::WalStart(self.wal_start));
        write_change(&mut out, &Change::Shard(ONLY_SHARD, self.last_commit));
        for table in &self.tables {
            write_change(&mut out, &Change::AddTable(table.clone()));
        }
        for (key, info) in &self.large {
            write_change(&mut out, &Change::LargeValue(*key, Some(info.clone())));
        }
        out
    }
}

pub(crate) struct Manifest {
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
            Error::Io(error) => SaveError::NotSaved(io::Error::new(error.kind(), error)),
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
    let mut contents = Contents::new();
    let mut is_empty = true;
    let (log, _) = Log::open(disk, &id(store_no), 1, true, |group| {
        let mut input = Input(group.entries);
        while !input.0.is_empty() {
            contents.apply(read_change(&mut input)?)?;
        }
        is_empty = false;
        Ok(())
    })?;
    // The first group is written before the file gets its name.
    if is_empty {
        return Err(Error::damaged(MANIFEST, 0, "the first change is damaged"));
    }
    Ok((log, contents))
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
        Change::Shard(..) => SHARD,
        Change::TableStart(..) => TABLE_START,
        Change::LargeValue(_, Some(_)) => LARGE_VALUE,
        Change::LargeValue(_, None) => NO_LARGE_VALUE,
    };
    out.extend_from_slice(&[kind, 0, 0, 0]);
    out.extend_from_slice(&[0; 4]); // The length is filled in below.
    match change {
        Change::AddTable(table) => {
            out.extend_from_slice(&table.owner.0.to_le_bytes());
            for number in [table.blocks, table.objects, table.deletes] {
                out.extend_from_slice(&number.to_le_bytes());
            }
            out.extend_from_slice(&table.first_commit.0.to_le_bytes());
            out.extend_from_slice(&[table.level, 0]);
            write_bound(out, &table.start);
            write_ranges(out, &table.ranges);
        }
        Change::RemoveTable(owner) => out.extend_from_slice(&owner.0.to_le_bytes()),
        Change::TableStart(owner, start) => {
            out.extend_from_slice(&owner.0.to_le_bytes());
            write_bound(out, start);
        }
        Change::WalStart(start) => {
            out.extend_from_slice(&start.file_no.to_le_bytes());
            out.extend_from_slice(&start.group_no.to_le_bytes());
        }
        Change::Shard(shard, last_commit) => {
            out.extend_from_slice(&shard.0.to_le_bytes());
            out.extend_from_slice(&last_commit.0.to_le_bytes());
        }
        Change::LargeValue(key, info) => {
            out.extend_from_slice(&key.0.to_le_bytes());
            if let Some(info) = info {
                out.extend_from_slice(&info.owner.0.to_le_bytes());
                out.extend_from_slice(&info.size.to_le_bytes());
                write_ranges(out, &info.ranges);
            }
        }
    }
    let length = u32::try_from(out.len() - start - ENTRY_HEAD).expect("a change is short");
    out[start + 4..start + 8].copy_from_slice(&length.to_le_bytes());
}

/// A key is never empty, so a length of 0 means that there is none.
fn write_bound(out: &mut Vec<u8>, bound: &Bound) {
    let key = bound.key.as_deref().unwrap_or_default();
    let length = u16::try_from(key.len()).expect("keys are checked when they are set");
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&bound.hash.0.to_le_bytes());
    out.extend_from_slice(key.as_bytes());
}

fn read_bound(input: &mut Input<'_>) -> Result<Bound, Problem> {
    const SHORT: Problem = "the start of a table is cut off";
    let length = u16::from_le_bytes(input.array().ok_or(SHORT)?);
    let hash = KeyHash(input.u64().ok_or(SHORT)?);
    let key = str::from_utf8(input.take(length.into()).ok_or(SHORT)?);
    let key = key.map_err(|_| "a key is not UTF-8")?;
    Ok(Bound {
        hash,
        key: (!key.is_empty()).then(|| key.into()),
    })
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
        (SHARD, [0, 0, 0]) => Change::Shard(
            ShardId(input.u64().ok_or(SHORT)?),
            CommitNo(input.u64().ok_or(SHORT)?),
        ),
        (TABLE_START, [0, 0, 0]) => {
            let owner = OwnerId(input.u64().ok_or(SHORT)?);
            Change::TableStart(owner, read_bound(&mut input)?)
        }
        (LARGE_VALUE | NO_LARGE_VALUE, [0, 0, 0]) => {
            let key = KeyId(u128::from_le_bytes(input.array().ok_or(SHORT)?));
            let mut info = None;
            if kind == LARGE_VALUE {
                let owner = OwnerId(input.u64().ok_or(SHORT)?);
                let size = input.u64().ok_or(SHORT)?;
                info = Some(LargeInfo::new(owner, size, input.ranges()?)?);
            }
            Change::LargeValue(key, info)
        }
        _ => return Err("a change is of an unknown kind"),
    };
    if !input.0.is_empty() {
        return Err("a change is too long");
    }
    Ok(change)
}

fn read_table(input: &mut Input<'_>) -> Result<TableInfo, Problem> {
    const SHORT: Problem = "a table is cut off";
    let owner = OwnerId(input.u64().ok_or(SHORT)?);
    let blocks = input.u32().ok_or(SHORT)?;
    let objects = input.u32().ok_or(SHORT)?;
    let deletes = input.u32().ok_or(SHORT)?;
    let first_commit = CommitNo(input.u64().ok_or(SHORT)?);
    let [level, reserved] = input.array().ok_or(SHORT)?;
    let start = read_bound(input)?;
    let ranges = input.ranges()?;
    if blocks == 0 || count_slots(&ranges) != Some(blocks.div_ceil(SLOT_BLOCKS)) {
        return Err("a table has the wrong number of slots");
    }
    if deletes > objects || reserved != 0 {
        return Err("a table has impossible numbers");
    }
    Ok(TableInfo {
        owner,
        blocks,
        objects,
        deletes,
        first_commit,
        level,
        start,
        ranges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::fake::{FakeDisk, Fault, Random};
    use crate::pages::BLOCK_DATA;

    fn table(random: &mut Random) -> TableInfo {
        let ranges: Vec<_> = (0..=random.below(3))
            .map(|_| SlotRange {
                first: random.below(1000).try_into().unwrap(),
                count: 1 + u32::try_from(random.below(9)).unwrap(),
            })
            .collect();
        let slots: u32 = ranges.iter().map(|range| range.count).sum();
        let objects = u32::try_from(random.below(1000)).unwrap();
        TableInfo {
            owner: OwnerId(random.next()),
            blocks: slots * SLOT_BLOCKS - u32::try_from(random.below(16)).unwrap(),
            objects,
            deletes: objects / 3,
            first_commit: CommitNo(random.next()),
            level: u8::try_from(random.below(3)).unwrap(),
            start: bound(random),
            ranges,
        }
    }

    fn large(random: &mut Random) -> LargeInfo {
        let count = 1 + u32::try_from(random.below(50)).unwrap();
        let first = u32::try_from(random.below(1000)).unwrap();
        let size = u64::from(count * SLOT_BLOCKS) * BLOCK_DATA as u64;
        let ranges = vec![SlotRange { first, count }];
        LargeInfo::new(OwnerId(random.next()), size - 1, ranges).unwrap()
    }

    fn bound(random: &mut Random) -> Bound {
        let key = random.chance(30).then(|| "k".repeat(1 + random.below(20)));
        Bound {
            hash: KeyHash(random.next()),
            key: key.map(Into::into),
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
            Change::Shard(ONLY_SHARD, CommitNo(contents.last_commit.0 + 5)),
        ];
        if contents.tables.len() > 3 {
            let old = &contents.tables[random.below(contents.tables.len())];
            changes.push(Change::RemoveTable(old.owner));
        }
        let key = KeyId(random.below(10) as u128);
        let is_large = random.chance(60);
        let info = is_large.then(|| large(random));
        changes.push(Change::LargeValue(key, info));
        if let Some(table) = contents.tables.first() {
            let mut start = bound(random);
            start.hash.0 = start.hash.0.saturating_add(table.start.hash.0);
            if start > table.start && !changes.contains(&Change::RemoveTable(table.owner)) {
                changes.push(Change::TableStart(table.owner, start));
            }
        }
        changes
    }

    fn after(contents: &Contents, changes: &[Change]) -> Contents {
        let mut contents = contents.clone();
        for change in changes {
            contents.apply(change.clone()).unwrap();
        }
        contents
    }

    #[test]
    fn the_layout_matches_the_design() {
        let mut out = Vec::new();
        write_change(
            &mut out,
            &Change::AddTable(TableInfo {
                owner: OwnerId(7),
                blocks: 40,
                objects: 30,
                deletes: 5,
                first_commit: CommitNo(8),
                level: 2,
                start: Bound {
                    hash: KeyHash(6),
                    key: Some("abc".into()),
                },
                ranges: vec![
                    SlotRange { first: 3, count: 2 },
                    SlotRange { first: 9, count: 1 },
                ],
            }),
        );
        let mut expected = vec![1, 0, 0, 0, 59, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0];
        for number in [40_u32, 30, 5] {
            expected.extend_from_slice(&number.to_le_bytes());
        }
        expected.extend_from_slice(&8_u64.to_le_bytes());
        expected.extend_from_slice(b"\x02\0\x03\0\x06\0\0\0\0\0\0\0abc");
        for number in [3_u32, 2, 9, 1] {
            expected.extend_from_slice(&number.to_le_bytes());
        }
        assert_eq!(out, expected);

        let mut out = Vec::new();
        write_change(&mut out, &Change::TableStart(OwnerId(7), Bound::START));
        assert_eq!(out[..8], [5, 0, 0, 0, 18, 0, 0, 0]);
        assert_eq!((out[8], &out[9..]), (7, &[0; 17][..]));

        let info = LargeInfo {
            owner: OwnerId(7),
            size: 100_000,
            ranges: vec![SlotRange { first: 3, count: 2 }],
        };
        let mut out = Vec::new();
        write_change(&mut out, &Change::LargeValue(KeyId(5), Some(info)));
        assert_eq!(out[..8], [6, 0, 0, 0, 40, 0, 0, 0]);
        assert_eq!((out[8], &out[9..24]), (5, &[0; 15][..]));
        assert_eq!(
            (out[24], out[32..40].to_vec()),
            (7, 100_000_u64.to_le_bytes().to_vec())
        );
        assert_eq!(out[40..], [3, 0, 0, 0, 2, 0, 0, 0]);
        let mut out = Vec::new();
        write_change(&mut out, &Change::LargeValue(KeyId(5), None));
        assert_eq!((&out[..8], out.len()), (&[7, 0, 0, 0, 16, 0, 0, 0][..], 24));

        let mut out = Vec::new();
        write_change(&mut out, &Change::Shard(ShardId(1), CommitNo(9)));
        assert_eq!(out[..8], [4, 0, 0, 0, 16, 0, 0, 0]);
        assert_eq!((out[8], out[16], out.len()), (1, 9, 24));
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
        // Every change takes two steps, and a new file takes five more.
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
        for step in 1..=9 {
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
            // flushes its last change again. Then come create, write, flush, rename, flush.
            let changes = random_changes(&before, &mut random);
            disk.plan(Fault::Fail(step));
            let error = manifest.change(&changes).unwrap_err();
            let is_flush = [5, 7, 9].contains(&step);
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
            assert!(matches!(error, SaveError::NotSaved(_)), "{error:?}");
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

    /// Changes with a good checksum can still be nonsense from another version.
    #[test]
    fn nonsense_is_an_error() {
        let mut random = Random(1);
        let good = TableInfo {
            level: 1,
            ..table(&mut random)
        };
        let mut contents = Contents::new();
        contents.apply(Change::AddTable(good.clone())).unwrap();
        let same_place = TableInfo {
            owner: OwnerId(1),
            ..good.clone()
        };
        let new = TableInfo {
            level: 0,
            ..same_place.clone()
        };
        assert!(contents.clone().apply(Change::AddTable(new)).is_ok());
        for bad in [
            Change::AddTable(good.clone()),
            Change::AddTable(same_place),
            Change::RemoveTable(OwnerId(1)),
            Change::TableStart(OwnerId(1), good.start.clone()),
            Change::TableStart(good.owner, good.start.clone()),
            Change::Shard(ShardId(2), CommitNo(1)),
        ] {
            assert!(contents.clone().apply(bad).is_err());
        }

        let bytes = contents.encode();
        for cut in 1..bytes.len() {
            let mut input = Input(&bytes[..cut]);
            let mut last = Ok(());
            while last.is_ok() && !input.0.is_empty() {
                last = read_change(&mut input).map(drop);
            }
            let is_whole = [24, 48].contains(&cut);
            assert_eq!(last.is_ok(), is_whole, "cut {cut}");
        }
        let mut more_blocks = good.clone();
        more_blocks.blocks += SLOT_BLOCKS;
        let mut more_deletes = good;
        more_deletes.deletes = more_deletes.objects + 1;
        for bad in [more_blocks, more_deletes] {
            let mut out = Vec::new();
            write_change(&mut out, &Change::AddTable(bad));
            assert!(read_change(&mut Input(&out)).is_err());
        }
        let mut bad = large(&mut random);
        bad.size += u64::from(SLOT_BLOCKS) * BLOCK_DATA as u64;
        let mut out = Vec::new();
        write_change(&mut out, &Change::LargeValue(KeyId(1), Some(bad)));
        assert!(read_change(&mut Input(&out)).is_err());
        assert!(read_change(&mut Input(&[9, 0, 0, 0, 0, 0, 0, 0])).is_err());
        assert!(read_change(&mut Input(&[3, 1, 0, 0, 0, 0, 0, 0])).is_err());
    }
}
