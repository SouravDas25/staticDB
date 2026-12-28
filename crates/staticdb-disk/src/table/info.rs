//! What the manifest says about a sorted table.

use super::{BLOCK, FOOTER};
use crate::clearing::Marks;
use staticdb_files::{OwnerId, PlaceInfo};
use staticdb_types::{Bound, CommitNo, Input, Problem, read_bound, write_bound};

/// What is known about a sorted table without reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    /// How many keys it has, deleted ones included.
    pub objects: u32,
    pub deletes: u32,
    /// The lowest commit number in the table.
    pub first_commit: CommitNo,
    /// It has nothing from ranges that were given away with this commit or before.
    pub clean: CommitNo,
    /// What is known about objects that are not needed.
    pub marks: Marks,
    /// 1 is the deepest level. 0 is for new tables, which are not in a level yet.
    pub level: u8,
    /// Everything in the table before this no longer counts.
    pub start: Bound,
    pub place: PlaceInfo,
}

impl TableInfo {
    pub const fn owner(&self) -> OwnerId {
        self.place.owner()
    }
}

/// Everything about it, for the manifest or a handover.
pub fn write_table(out: &mut Vec<u8>, table: &TableInfo) {
    for number in [table.objects, table.deletes] {
        out.extend_from_slice(&number.to_le_bytes());
    }
    out.extend_from_slice(&table.first_commit.0.to_le_bytes());
    out.extend_from_slice(&table.clean.0.to_le_bytes());
    table.marks.write(out);
    out.extend_from_slice(&[table.level, 0]);
    write_bound(out, &table.start);
    table.place.write(out);
}

/// Everything in the input is one table.
pub fn read_table(input: &mut Input<'_>) -> Result<TableInfo, Problem> {
    const SHORT: Problem = "a table is cut off";
    let objects = input.u32().ok_or(SHORT)?;
    let deletes = input.u32().ok_or(SHORT)?;
    let first_commit = CommitNo(input.u64().ok_or(SHORT)?);
    let clean = CommitNo(input.u64().ok_or(SHORT)?);
    let marks = Marks::from_input(input)?;
    let [level, reserved] = input.array().ok_or(SHORT)?;
    let start = read_bound(input)?;
    let place = PlaceInfo::read(input)?;
    if place.size() % BLOCK as u64 != FOOTER as u64 {
        return Err("a table has an impossible size");
    }
    if deletes > objects || reserved != 0 {
        return Err("a table has impossible numbers");
    }
    Ok(TableInfo {
        objects,
        deletes,
        first_commit,
        clean,
        marks,
        level,
        start,
        place,
    })
}
