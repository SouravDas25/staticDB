//! What the manifest says about a sorted table.

use staticdb_files::{OwnerId, SLOT_BLOCKS, SlotRange, count_slots, read_ranges, write_ranges};
use staticdb_types::{Bound, CommitNo, Input, Problem, read_bound, write_bound};

/// What is known about a sorted table without reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    pub owner: OwnerId,
    pub blocks: u32,
    /// How many keys it has, deleted ones included.
    pub objects: u32,
    pub deletes: u32,
    /// The lowest commit number in the table.
    pub first_commit: CommitNo,
    /// It has nothing from ranges that were given away with this commit or before.
    pub clean: CommitNo,
    /// 1 is the deepest level. 0 is for new tables, which are not in a level yet.
    pub level: u8,
    /// Everything in the table before this no longer counts.
    pub start: Bound,
    pub ranges: Vec<SlotRange>,
}

/// Everything about it, for the manifest or a handover.
pub fn write_table(out: &mut Vec<u8>, table: &TableInfo) {
    out.extend_from_slice(&table.owner.0.to_le_bytes());
    for number in [table.blocks, table.objects, table.deletes] {
        out.extend_from_slice(&number.to_le_bytes());
    }
    out.extend_from_slice(&table.first_commit.0.to_le_bytes());
    out.extend_from_slice(&table.clean.0.to_le_bytes());
    out.extend_from_slice(&[table.level, 0]);
    write_bound(out, &table.start);
    write_ranges(out, &table.ranges);
}

/// Everything in the input is one table.
pub fn read_table(input: &mut Input<'_>) -> Result<TableInfo, Problem> {
    const SHORT: Problem = "a table is cut off";
    let owner = OwnerId(input.u64().ok_or(SHORT)?);
    let blocks = input.u32().ok_or(SHORT)?;
    let objects = input.u32().ok_or(SHORT)?;
    let deletes = input.u32().ok_or(SHORT)?;
    let first_commit = CommitNo(input.u64().ok_or(SHORT)?);
    let clean = CommitNo(input.u64().ok_or(SHORT)?);
    let [level, reserved] = input.array().ok_or(SHORT)?;
    let start = read_bound(input)?;
    let ranges = read_ranges(input)?;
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
        clean,
        level,
        start,
        ranges,
    })
}
