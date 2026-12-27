//! The list of a store's sorted tables, and where reading the WAL starts.
//!
//! Each group is one complete change of the list. When the file gets long, a new one
//! with only the current list replaces it.

use std::sync::Arc;

use crate::disk::Disk;
use crate::error::Error;
use crate::format::{FileKind, Input, Problem};
use crate::log::{Log, LogId, SaveError};
use crate::object::CommitNo;
use crate::pages::{OwnerId, SLOT_BLOCKS};
use crate::shard::{ONLY_SHARD, ShardId};
use crate::slots::SlotRange;
use crate::wal::WalStart;

pub(crate) const MANIFEST: &str = "MANIFEST";

const ENTRY_HEAD: usize = 8;
const ADD_TABLE: u8 = 1;
const REMOVE_TABLE: u8 = 2;
const WAL_START: u8 = 3;
const SHARD: u8 = 4;

/// Where a sorted table is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableInfo {
    pub owner: OwnerId,
    pub blocks: u32,
    pub ranges: Vec<SlotRange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// A new table. Its commits are newer than those in all tables before it.
    AddTable(TableInfo),
    RemoveTable(OwnerId),
    /// Everything before this is in sorted tables.
    WalStart(WalStart),
    /// The last commit of this shard that is in sorted tables.
    Shard(ShardId, CommitNo),
}

/// What the manifest says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Contents {
    pub wal_start: WalStart,
    pub last_commit: CommitNo,
    /// Oldest first.
    pub tables: Vec<TableInfo>,
}

impl Contents {
    const NEW: Self = Self {
        wal_start: WalStart::FIRST,
        last_commit: CommitNo(0),
        tables: Vec::new(),
    };

    fn apply(&mut self, change: Change) -> Result<(), Problem> {
        match change {
            Change::AddTable(table) => {
                if self.tables.iter().any(|old| old.owner == table.owner) {
                    return Err("a table is listed twice");
                }
                self.tables.push(table);
            }
            Change::RemoveTable(owner) => {
                let at = self.tables.iter().position(|table| table.owner == owner);
                self.tables
                    .remove(at.ok_or("a removed table was never added")?);
            }
            Change::WalStart(start) => self.wal_start = start,
            Change::Shard(ONLY_SHARD, last_commit) => self.last_commit = last_commit,
            Change::Shard(..) => return Err("a shard is unknown"),
        }
        Ok(())
    }

    /// The changes that turn an empty list into this one, ready to be written.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_change(&mut out, &Change::WalStart(self.wal_start));
        write_change(&mut out, &Change::Shard(ONLY_SHARD, self.last_commit));
        for table in &self.tables {
            write_change(&mut out, &Change::AddTable(table.clone()));
        }
        out
    }
}

pub(crate) struct Manifest {
    disk: Arc<dyn Disk>,
    store_no: u32,
    log: Log,
    contents: Contents,
    /// The size from which on a new file is worth it, whatever the list's own size.
    enough: u64,
    /// The size at which the next change starts a new file.
    limit: u64,
}

impl Manifest {
    /// Makes the manifest of a store without tables.
    pub fn create(disk: &dyn Disk, store_no: u32) -> std::io::Result<()> {
        Log::create(disk, &id(store_no), 1, Some(&Contents::NEW.encode()))?;
        Ok(())
    }

    pub fn open(disk: Arc<dyn Disk>, store_no: u32, enough: u64) -> Result<Self, Error> {
        let mut contents = Contents::NEW;
        let mut is_empty = true;
        let (log, _) = Log::open(&*disk, &id(store_no), 1, true, |group| {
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
        Ok(Self {
            disk,
            store_no,
            log,
            limit: limit(&contents, enough),
            contents,
            enough,
        })
    }

    pub const fn contents(&self) -> &Contents {
        &self.contents
    }

    /// Saves these changes together. Afterwards either all of them are saved or none.
    pub fn change(&mut self, changes: Vec<Change>) -> Result<(), SaveError> {
        // Fails if an earlier flush did. Otherwise a new file would hide that.
        self.log.cut_tail()?;
        if self.log.size() >= self.limit {
            let contents = self.contents.encode();
            self.log = Log::create(&*self.disk, &id(self.store_no), 1, Some(&contents))
                .map_err(|error| self.log.not_replaced(error))?;
            self.limit = limit(&self.contents, self.enough);
        }
        let mut entries = Vec::new();
        let mut contents = self.contents.clone();
        for change in changes {
            write_change(&mut entries, &change);
            contents.apply(change).expect("the change fits the list");
        }
        self.log.save(|out| out.extend_from_slice(&entries))?;
        self.contents = contents;
        Ok(())
    }

    /// Whether every change is refused until the store is opened again.
    pub const fn is_stopped(&self) -> bool {
        self.log.is_stopped()
    }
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
fn limit(contents: &Contents, enough: u64) -> u64 {
    enough.max(2 * contents.encode().len() as u64)
}

fn write_change(out: &mut Vec<u8>, change: &Change) {
    let start = out.len();
    let kind = match change {
        Change::AddTable(_) => ADD_TABLE,
        Change::RemoveTable(_) => REMOVE_TABLE,
        Change::WalStart(_) => WAL_START,
        Change::Shard(..) => SHARD,
    };
    out.extend_from_slice(&[kind, 0, 0, 0]);
    out.extend_from_slice(&[0; 4]); // The length is filled in below.
    match change {
        Change::AddTable(table) => {
            out.extend_from_slice(&table.owner.0.to_le_bytes());
            out.extend_from_slice(&table.blocks.to_le_bytes());
            for range in &table.ranges {
                out.extend_from_slice(&range.first.to_le_bytes());
                out.extend_from_slice(&range.count.to_le_bytes());
            }
        }
        Change::RemoveTable(owner) => out.extend_from_slice(&owner.0.to_le_bytes()),
        Change::WalStart(start) => {
            out.extend_from_slice(&start.file_no.to_le_bytes());
            out.extend_from_slice(&start.group_no.to_le_bytes());
        }
        Change::Shard(shard, last_commit) => {
            out.extend_from_slice(&shard.0.to_le_bytes());
            out.extend_from_slice(&last_commit.0.to_le_bytes());
        }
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
        (SHARD, [0, 0, 0]) => Change::Shard(
            ShardId(input.u64().ok_or(SHORT)?),
            CommitNo(input.u64().ok_or(SHORT)?),
        ),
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
    let mut ranges = Vec::new();
    let mut slots: u32 = 0;
    while !input.0.is_empty() {
        let range = SlotRange {
            first: input.u32().ok_or(SHORT)?,
            count: input.u32().ok_or(SHORT)?,
        };
        slots = slots
            .checked_add(range.count)
            .ok_or("a table has too many slots")?;
        ranges.push(range);
    }
    if blocks == 0 || slots != blocks.div_ceil(SLOT_BLOCKS) {
        return Err("a table has the wrong number of slots");
    }
    Ok(TableInfo {
        owner,
        blocks,
        ranges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::fake::{FakeDisk, Fault, Random};

    fn table(random: &mut Random) -> TableInfo {
        let ranges: Vec<_> = (0..=random.below(3))
            .map(|_| SlotRange {
                first: random.below(1000).try_into().unwrap(),
                count: 1 + u32::try_from(random.below(9)).unwrap(),
            })
            .collect();
        let slots: u32 = ranges.iter().map(|range| range.count).sum();
        TableInfo {
            owner: OwnerId(random.next()),
            blocks: slots * SLOT_BLOCKS - u32::try_from(random.below(16)).unwrap(),
            ranges,
        }
    }

    fn open(disk: &FakeDisk) -> Result<Manifest, Error> {
        Manifest::open(Arc::new(disk.clone()), 1, 300)
    }

    fn random_changes(manifest: &Manifest, random: &mut Random) -> Vec<Change> {
        let contents = manifest.contents();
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
                ranges: vec![
                    SlotRange { first: 3, count: 2 },
                    SlotRange { first: 9, count: 1 },
                ],
            }),
        );
        let mut expected = vec![1, 0, 0, 0, 28, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0];
        for number in [40_u32, 3, 2, 9, 1] {
            expected.extend_from_slice(&number.to_le_bytes());
        }
        assert_eq!(out, expected);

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
            let mut manifest = open(disk).ok()?;
            for _ in 0..30 {
                let before = manifest.contents().clone();
                let changes = random_changes(&manifest, &mut random);
                let next = after(&before, &changes);
                if manifest.change(changes).is_err() {
                    return Some((before, next));
                }
                assert_eq!(manifest.contents(), &next);
            }
            Some((manifest.contents().clone(), manifest.contents().clone()))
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
                let found = open(&disk).unwrap().contents().clone();
                assert!(found == sure || found == maybe, "step {step}, seed {seed}");
                outcomes[usize::from(found == maybe)] += 1;
            }
        }
        assert!(outcomes.iter().all(|&count| count > 100), "{outcomes:?}");
    }

    #[test]
    fn a_failed_change_can_be_tried_again() {
        for step in 1..=7 {
            let disk = FakeDisk::new(step);
            Manifest::create(&disk, 1).unwrap();
            let mut random = Random(step);
            let mut manifest = open(&disk).unwrap();
            while manifest.log.size() < manifest.limit {
                let changes = random_changes(&manifest, &mut random);
                manifest.change(changes).unwrap();
            }
            // The next one makes a new file first: create, write, flush, rename, flush.
            let before = manifest.contents().clone();
            let changes = random_changes(&manifest, &mut random);
            disk.plan(Fault::Fail(step));
            let error = manifest.change(changes.clone()).unwrap_err();
            let is_flush = [3, 5, 7].contains(&step);
            assert_eq!(manifest.is_stopped(), is_flush, "step {step}: {error:?}");
            assert_eq!(manifest.contents(), &before);
            let again = manifest.change(changes.clone());
            if is_flush {
                assert!(matches!(again, Err(SaveError::Stopped)));
            } else {
                again.unwrap();
                let expected = after(&before, &changes);
                for seed in 0..20 {
                    let manifest = open(&disk.after_power_cut(seed)).unwrap();
                    assert_eq!(manifest.contents(), &expected);
                }
            }
        }
    }

    #[test]
    fn damage_is_noticed() {
        let disk = FakeDisk::new(1);
        assert!(matches!(open(&disk), Err(Error::Damaged { .. })));
        Manifest::create(&disk, 1).unwrap();
        let mut random = Random(5);
        let mut manifest = open(&disk).unwrap();
        let changes = random_changes(&manifest, &mut random);
        manifest.change(changes).unwrap();
        let before = manifest.contents().clone();
        let start = manifest.log.size();
        let changes = random_changes(&manifest, &mut random);
        manifest.change(changes).unwrap();

        let bytes = disk.read(MANIFEST);
        for at in 0..bytes.len() {
            let mut bad = bytes.clone();
            bad[at] ^= 1;
            disk.overwrite(MANIFEST, &bad);
            match open(&disk) {
                // It looks like a crash. The store notices it if WAL files are missing.
                Ok(manifest) => {
                    assert!(at as u64 >= start);
                    assert_eq!(manifest.contents(), &before);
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
        let good = table(&mut random);
        let mut contents = Contents::NEW;
        contents.apply(Change::AddTable(good.clone())).unwrap();
        for bad in [
            Change::AddTable(good.clone()),
            Change::RemoveTable(OwnerId(1)),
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
        let mut bad = good;
        bad.blocks += SLOT_BLOCKS;
        let mut out = Vec::new();
        write_change(&mut out, &Change::AddTable(bad));
        assert!(read_change(&mut Input(&out)).is_err());
        assert!(read_change(&mut Input(&[9, 0, 0, 0, 0, 0, 0, 0])).is_err());
        assert!(read_change(&mut Input(&[3, 1, 0, 0, 0, 0, 0, 0])).is_err());
    }
}
