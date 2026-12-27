//! What a joint commit says when a range of hashes moves from one store to another.

use std::sync::Arc;

use crate::format::{Input, Problem};
use crate::large::{Large, LargeInfo};
use crate::manifest::{TableInfo, read_large, read_table, write_large, write_table};
use crate::ranges::HashRange;
use crate::shard::{Bound, KeyHash, KeyId};
use crate::table::Table;

const SHORT: Problem = "a handover is cut off";

/// The part of the old or the new store.
#[derive(Clone)]
pub(crate) enum Handover {
    Give(HashRange),
    Take(Arc<Taken>),
}

/// What the new store gets. All of it is on its disk already.
pub(crate) struct Taken {
    pub range: HashRange,
    /// The objects in the range, unless there are none.
    pub table: Option<Arc<Table>>,
    pub large: Vec<(KeyId, KeyHash, Arc<Large>)>,
}

/// The same, read back from the WAL.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HandoverInfo {
    Give(HashRange),
    Take {
        range: HashRange,
        table: Option<TableInfo>,
        large: Vec<(KeyId, KeyHash, LargeInfo)>,
    },
}

impl std::fmt::Debug for Handover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Give(range) => write!(f, "Give({range:?})"),
            Self::Take(taken) => write!(f, "Take({:?})", taken.range),
        }
    }
}

impl Handover {
    pub const GIVE: u8 = 4;
    pub const TAKE: u8 = 5;

    pub const fn kind(&self) -> u8 {
        match self {
            Self::Give(_) => Self::GIVE,
            Self::Take(_) => Self::TAKE,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let range = match self {
            Self::Give(range) => range,
            Self::Take(taken) => &taken.range,
        };
        write_range(&mut out, *range);
        if let Self::Take(taken) = self {
            with_length(&mut out, |out| {
                if let Some(table) = &taken.table {
                    // It gets its place when it is in the manifest.
                    write_table(out, &table.info(0, Bound::START));
                }
            });
            for (key, hash, large) in &taken.large {
                with_length(&mut out, |out| write_large(out, *key, *hash, &large.info()));
            }
        }
        out
    }
}

impl HandoverInfo {
    pub fn read(kind: u8, bytes: &[u8]) -> Result<Self, Problem> {
        let mut input = Input(bytes);
        let range = read_range(&mut input)?;
        if kind == Handover::GIVE {
            return match input.0 {
                [] => Ok(Self::Give(range)),
                _ => Err("a handover is too long"),
            };
        }
        let mut table = next(&mut input)?;
        let table = match table.0 {
            [] => None,
            _ => Some(read_table(&mut table)?),
        };
        let mut large = Vec::new();
        while !input.0.is_empty() {
            let value = read_large(&mut next(&mut input)?)?;
            if !range.contains(value.1) {
                return Err("a large value is outside of the range that it came with");
            }
            large.push(value);
        }
        Ok(Self::Take {
            range,
            table,
            large,
        })
    }
}

pub(crate) fn write_range(out: &mut Vec<u8>, range: HashRange) {
    out.extend_from_slice(&range.first.0.to_le_bytes());
    out.extend_from_slice(&range.last.0.to_le_bytes());
}

pub(crate) fn read_range(input: &mut Input<'_>) -> Result<HashRange, Problem> {
    let first = KeyHash(input.u64().ok_or(SHORT)?);
    let last = KeyHash(input.u64().ok_or(SHORT)?);
    match first <= last {
        true => Ok(HashRange { first, last }),
        false => Err("a range ends before it starts"),
    }
}

/// Writes how long the next field is, and then the field.
fn with_length(out: &mut Vec<u8>, write: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    write(out);
    let length = u32::try_from(out.len() - start - 4).expect("the list of slots is short");
    out[start..start + 4].copy_from_slice(&length.to_le_bytes());
}

fn next<'a>(input: &mut Input<'a>) -> Result<Input<'a>, Problem> {
    let length = input.u32().ok_or(SHORT)?;
    input.take(length as usize).map(Input).ok_or(SHORT)
}
