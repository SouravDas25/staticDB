//! What a commit says when keys move from one store to another.
//!
//! There are two ways. A range of any size moves with a joint commit of both stores, which has
//! [`Handover::Give`] and [`Handover::Take`]. Whole partitions move with notes that each store
//! saves alone, one after another:
//!
//! 1. The new store has a complete copy: [`Handover::Copied`]. Nobody can read it yet.
//! 2. The old store has given them away: [`Note::Given`]. This decides the move. The old store still
//!    reads them, but never changes them again.
//! 3. The copy belongs to the new store: [`Note::Owns`].
//! 4. The old store no longer needs its data: [`Note::Released`].
//!
//! If something goes wrong before the second step, the new store drops the copy: [`Note::Dropped`].

use std::sync::Arc;

use crate::clearing::Marks;
use crate::large::{read_large, write_large};
use crate::table::{Table, TableInfo, read_table, write_table};
use staticdb_files::{Place, PlaceInfo};
use staticdb_types::{
    Bound, ClearingNo, CommitNo, HashRange, Input, KeyHash, KeyId, Leaving, MoveNo, Moving,
    Problem, read_range, write_range,
};

const SHORT: Problem = "a handover is cut off";

/// The part of the old or the new store.
#[derive(Clone)]
pub enum Handover {
    Give(HashRange),
    Take(Arc<Taken>),
    Copied(Arc<Copied>),
    Note(Note),
}

/// What the new store gets. All of it is on its disk already.
pub struct Taken {
    pub range: HashRange,
    /// The objects in the range, unless there are none.
    pub table: Option<Arc<Table>>,
    pub large: Vec<(KeyId, KeyHash, Arc<Place>)>,
    /// It has nothing that was not needed at this number.
    pub cleared: ClearingNo,
}

/// A copy of partitions from another store. All of it is on the disk already. If it is dropped, its
/// room is free again.
pub struct Copied {
    pub moving: Moving,
    /// The objects, unless there are none. They have the commit numbers of the old store.
    pub table: Option<Arc<Table>>,
    pub large: Vec<(KeyId, KeyHash, Arc<Place>)>,
    /// It has nothing that was not needed at this number.
    pub cleared: ClearingNo,
}

/// A step of a move for which nothing else is needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    Given(Leaving),
    /// Also says up to which commit the old store can have used numbers for these keys. All commits
    /// from this one on have higher ones.
    Owns(MoveNo, CommitNo),
    Dropped(MoveNo),
    Released(MoveNo),
}

/// The same as [`Handover`], read back from the WAL.
#[derive(Debug, PartialEq, Eq)]
pub enum HandoverInfo {
    Give(HashRange),
    Take { range: HashRange, copy: CopyInfo },
    Copied(Moving, CopyInfo),
    Note(Note),
}

/// Where the objects are that came from another store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyInfo {
    pub table: Option<TableInfo>,
    pub large: Vec<(KeyId, KeyHash, PlaceInfo)>,
}

impl Copied {
    /// Everything that it has on the disk.
    pub fn places(&self) -> impl Iterator<Item = &Place> {
        let table = self.table.iter().map(|table| table.place());
        table.chain(self.large.iter().map(|(.., place)| &**place))
    }

    pub fn info(&self) -> CopyInfo {
        CopyInfo::new(self.table.as_deref(), &self.large, self.cleared)
    }
}

impl CopyInfo {
    fn new(
        table: Option<&Table>,
        large: &[(KeyId, KeyHash, Arc<Place>)],
        cleared: ClearingNo,
    ) -> Self {
        let large = large.iter();
        let large = large.map(|(key, hash, place)| (*key, *hash, place.info()));
        Self {
            // It gets its place among the others when the store owns it.
            table: table.map(|table| TableInfo {
                marks: Marks::cleared(cleared),
                ..table.info(0, Bound::START)
            }),
            large: large.collect(),
        }
    }

    /// Up to which number it has nothing that is not needed. Every large value has an object in the
    /// table that says so. Without a table, there is nothing at all.
    pub fn cleared(&self) -> ClearingNo {
        let table = self.table.as_ref();
        table.map_or(ClearingNo::MAX, |table| table.marks.cleared)
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        with_length(out, |out| {
            if let Some(table) = &self.table {
                write_table(out, table);
            }
        });
        for (key, hash, place) in &self.large {
            with_length(out, |out| write_large(out, *key, *hash, place));
        }
    }

    /// Reads what [`CopyInfo::write`] wrote. Everything in the input belongs to it.
    pub fn read(input: &mut Input<'_>) -> Result<Self, Problem> {
        let mut table = next(input)?;
        let table = match table.0 {
            [] => None,
            _ => Some(read_table(&mut table)?),
        };
        let mut large = Vec::new();
        while !input.0.is_empty() {
            large.push(read_large(&mut next(input)?)?);
        }
        Ok(Self { table, large })
    }

    /// Checks that all large values are where they belong.
    pub fn check(&self, is_inside: impl Fn(KeyHash) -> bool) -> Result<(), Problem> {
        match self.large.iter().all(|(_, hash, _)| is_inside(*hash)) {
            true => Ok(()),
            false => Err("a large value is outside of the range that it came with"),
        }
    }
}

impl std::fmt::Debug for Handover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Give(range) => write!(f, "Give({range:?})"),
            Self::Take(taken) => write!(f, "Take({:?})", taken.range),
            Self::Copied(copied) => write!(f, "Copied({:?})", copied.moving),
            Self::Note(note) => note.fmt(f),
        }
    }
}

const GIVE: u8 = 4;
const TAKE: u8 = 5;
const COPIED: u8 = 6;
const GIVEN: u8 = 7;
const OWNS: u8 = 8;
const DROPPED: u8 = 9;
const RELEASED: u8 = 10;

impl Handover {
    pub const fn kind(&self) -> u8 {
        match self {
            Self::Give(_) => GIVE,
            Self::Take(_) => TAKE,
            Self::Copied(_) => COPIED,
            Self::Note(Note::Given(_)) => GIVEN,
            Self::Note(Note::Owns(..)) => OWNS,
            Self::Note(Note::Dropped(_)) => DROPPED,
            Self::Note(Note::Released(_)) => RELEASED,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Give(range) => write_range(&mut out, *range),
            Self::Take(taken) => {
                write_range(&mut out, taken.range);
                CopyInfo::new(taken.table.as_deref(), &taken.large, taken.cleared).write(&mut out);
            }
            Self::Copied(copied) => {
                copied.moving.write(&mut out);
                copied.info().write(&mut out);
            }
            Self::Note(note) => note.write(&mut out),
        }
        out
    }

    /// Whether it is the part of a store in a joint commit. All others are saved alone.
    pub const fn is_joint(&self) -> bool {
        is_joint(self.kind())
    }

    /// See [`next_commit`].
    pub const fn note(&self) -> Option<&Note> {
        match self {
            Self::Note(note) => Some(note),
            _ => None,
        }
    }

    /// If it brings objects from another store: up to which number they have nothing that is not
    /// needed.
    pub fn cleared(&self) -> Option<ClearingNo> {
        match self {
            Self::Take(taken) => Some(taken.cleared),
            Self::Copied(copied) => Some(copied.cleared),
            Self::Give(_) | Self::Note(_) => None,
        }
    }
}

const fn is_joint(kind: u8) -> bool {
    matches!(kind, GIVE | TAKE)
}

impl Note {
    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Given(leaving) => leaving.write(out),
            Self::Owns(number, last) => {
                number.write(out);
                out.extend_from_slice(&last.0.to_le_bytes());
            }
            Self::Dropped(number) | Self::Released(number) => number.write(out),
        }
    }
}

/// The number of the commit that comes after this one, and says this about a move. They have no
/// gaps, except where a store takes over partitions whose keys have used higher numbers before.
pub fn next_commit(last: CommitNo, note: Option<&Note>) -> CommitNo {
    let last = match note {
        Some(Note::Owns(_, other)) => last.max(*other),
        _ => last,
    };
    CommitNo(last.0 + 1)
}

impl HandoverInfo {
    /// Whether changes of this kind are read with [`HandoverInfo::read`].
    pub fn has_kind(kind: u8) -> bool {
        (GIVE..=RELEASED).contains(&kind)
    }

    pub fn read(kind: u8, bytes: &[u8], is_part: bool) -> Result<Self, Problem> {
        if is_joint(kind) != is_part {
            return Err("a handover is in the wrong place");
        }
        let mut input = Input(bytes);
        let handover = match kind {
            GIVE => Self::Give(read_range(&mut input)?),
            TAKE => {
                let range = read_range(&mut input)?;
                let copy = CopyInfo::read(&mut input)?;
                copy.check(|hash| range.contains(hash))?;
                Self::Take { range, copy }
            }
            COPIED => {
                let moving = Moving::read(&mut input)?;
                let copy = CopyInfo::read(&mut input)?;
                copy.check(|hash| moving.ranges.contains(hash))?;
                Self::Copied(moving, copy)
            }
            GIVEN => Self::Note(Note::Given(Leaving::read(&mut input)?)),
            OWNS => {
                let number = MoveNo::read(&mut input)?;
                let last = CommitNo(input.u64().ok_or(SHORT)?);
                Self::Note(Note::Owns(number, last))
            }
            DROPPED => Self::Note(Note::Dropped(MoveNo::read(&mut input)?)),
            RELEASED => Self::Note(Note::Released(MoveNo::read(&mut input)?)),
            _ => return Err("a handover is of an unknown kind"),
        };
        match input.0 {
            [] => Ok(handover),
            _ => Err("a handover is too long"),
        }
    }

    /// See [`next_commit`].
    pub const fn note(&self) -> Option<&Note> {
        match self {
            Self::Note(note) => Some(note),
            _ => None,
        }
    }
}

/// Writes how long the next field is, and then the field.
fn with_length(out: &mut Vec<u8>, write: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    write(out);
    let length = u32::try_from(out.len() - start - 4).expect("a place is described in few bytes");
    out[start..start + 4].copy_from_slice(&length.to_le_bytes());
}

fn next<'a>(input: &mut Input<'a>) -> Result<Input<'a>, Problem> {
    let length = input.u32().ok_or(SHORT)?;
    input.take(length as usize).map(Input).ok_or(SHORT)
}
