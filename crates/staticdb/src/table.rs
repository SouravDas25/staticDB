//! Sorted tables: objects in the page file that never change once they are written.
//!
//! The objects are one long row of bytes, cut into blocks. After them come the index,
//! the data types and the filter, and then one block that says how long each part is.

mod build;
mod filter;
mod heads;
mod index;
#[cfg(test)]
mod tests;

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock};

use crate::error::Error;
use crate::format::{Input, MAX_KEY, Problem};
use crate::manifest::TableInfo;
use crate::object::{CommitNo, DataType, Object};
use crate::pages::{BLOCK_DATA, OwnerId, PAGES, Reader};
use crate::shard::HashedKey;
use crate::slots::Slots;

pub(crate) use build::Builder;
pub(crate) use heads::Heads;

use filter::Filter;
use index::Index;

/// Each block of objects starts with the place of the first object that starts in it.
const START_SIZE: usize = 2;
/// No object starts in this block.
const NO_START: [u8; START_SIZE] = [0xFF; START_SIZE];
/// How many bytes of objects fit in a block.
const PIECE: usize = BLOCK_DATA - START_SIZE;

const PUT: u64 = 1;
const DELETE: u64 = 2;

const DAMAGED_OBJECT: Problem = "an object is damaged";

pub(crate) struct Table {
    owner: OwnerId,
    blocks: u32,
    slots: Slots,
    /// Kept in memory while there is room for it.
    head: RwLock<Option<Arc<Head>>>,
    last_used: AtomicU64,
}

/// Everything in a table except the objects.
struct Head {
    /// How many blocks hold objects. They come first.
    object_blocks: u32,
    /// How many bytes the objects take.
    objects_size: u64,
    /// The lowest commit number in the table. Objects save the distance from it.
    first_commit: CommitNo,
    index: Index,
    labels: Vec<DataType>,
    filter: Filter,
}

/// What a table says about a key. The object is `None` if the key was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    pub commit_no: CommitNo,
    pub object: Option<Object>,
}

impl Table {
    pub const fn new(owner: OwnerId, blocks: u32, slots: Slots) -> Self {
        Self {
            owner,
            blocks,
            slots,
            head: RwLock::new(None),
            last_used: AtomicU64::new(0),
        }
    }

    pub fn info(&self) -> TableInfo {
        TableInfo {
            owner: self.owner,
            blocks: self.blocks,
            ranges: self.slots.ranges().to_vec(),
        }
    }

    /// Looks for a key, or gives `None` if this table knows nothing about it.
    pub fn get(
        self: &Arc<Self>,
        key: &HashedKey<'_>,
        heads: &Heads,
        reader: &mut Reader,
    ) -> Result<Option<Found>, Error> {
        let head = heads.get(self, reader)?;
        if !head.filter.may_contain(key.whole) {
            return Ok(None);
        }
        let Some(block) = head.index.find(key.hash, key.key) else {
            return Ok(None);
        };
        Objects::from_block(self, &head, reader, block)?.find(key.key)
    }

    /// Whether the part of the table that is in memory already rules this key out.
    pub fn rules_out(&self, key: &HashedKey<'_>) -> bool {
        heads::loaded(self).is_some_and(|head| !head.filter.may_contain(key.whole))
    }

    /// Everything in the table, in order.
    #[cfg(test)]
    pub fn scan(
        self: &Arc<Self>,
        heads: &Heads,
        reader: &mut Reader,
    ) -> Result<Vec<(String, Found)>, Error> {
        let head = heads.get(self, reader)?;
        let mut objects = Objects::from_block(self, &head, reader, 0)?;
        let mut all = Vec::new();
        while objects.at < usize::try_from(head.objects_size).unwrap() {
            let next = objects.next_head()?;
            objects.need(next.key_length)?;
            let key = objects.bytes[objects.at..objects.at + next.key_length].to_vec();
            objects.at += next.key_length;
            all.push((String::from_utf8(key).unwrap(), objects.found(&next)?));
        }
        Ok(all)
    }

    fn damaged(&self, block: u32, problem: Problem) -> Error {
        Error::damaged(
            PAGES,
            crate::pages::position(self.slots.ranges(), block),
            problem,
        )
    }
}

impl Head {
    const FOOTER: usize = 36;

    fn write_footer(&self, index: usize, labels: usize, filter: usize) -> [u8; Self::FOOTER] {
        let mut out = [0; Self::FOOTER];
        // 0 to 4: flags. They are 0 for now, kept for compression.
        out[4..8].copy_from_slice(&self.object_blocks.to_le_bytes());
        out[8..16].copy_from_slice(&self.objects_size.to_le_bytes());
        out[16..24].copy_from_slice(&self.first_commit.0.to_le_bytes());
        for (at, length) in [(24, index), (28, labels), (32, filter)] {
            let length = u32::try_from(length).expect("a table is far below 4 GiB");
            out[at..at + 4].copy_from_slice(&length.to_le_bytes());
        }
        out
    }

    fn read(table: &Table, reader: &mut Reader) -> Result<Self, Error> {
        let ranges = table.slots.ranges();
        let last = table.blocks - 1;
        let mut footer = Vec::new();
        reader.read(table.owner, ranges, last, 1, |data| {
            footer.extend_from_slice(&data[..Self::FOOTER]);
        })?;
        let mut input = Input(&footer);
        let mut number = || input.u32().expect("the footer is long enough");
        let [flags, object_blocks] = [number(), number()];
        let mut long = || u64::from(number()) | u64::from(number()) << 32;
        let [objects_size, first_commit] = [long(), long()];
        let lengths = [number(), number(), number()].map(|length| length as usize);

        if flags != 0 {
            return Err(table.damaged(last, "a table was written by a newer version"));
        }
        let size: usize = lengths.iter().sum();
        let blocks = size.div_ceil(BLOCK_DATA) as u64;
        if u64::from(object_blocks) + blocks != u64::from(last)
            || objects_size.div_ceil(PIECE as u64) != u64::from(object_blocks)
        {
            return Err(table.damaged(last, "the parts of a table have the wrong size"));
        }

        let mut bytes = Vec::with_capacity(size.next_multiple_of(BLOCK_DATA));
        let count = last - object_blocks;
        reader.read(table.owner, ranges, object_blocks, count, |data| {
            bytes.extend_from_slice(data);
        })?;
        let mut input = Input(&bytes);
        let [index, labels, filter] =
            lengths.map(|length| Input(input.take(length).expect("there are enough blocks")));
        let damaged = |problem| table.damaged(object_blocks, problem);
        Ok(Self {
            object_blocks,
            objects_size,
            first_commit: CommitNo(first_commit),
            index: read_whole(index, |input| Index::read(input, object_blocks)).map_err(damaged)?,
            labels: read_whole(labels, read_labels).map_err(damaged)?,
            filter: Filter(filter.0.into()),
        })
    }

    /// About how many bytes of memory it takes.
    fn memory(&self) -> usize {
        let labels = self.labels.iter().map(|label| label.as_str().len());
        size_of::<Self>()
            + self.index.memory()
            + self.filter.0.len()
            + self.labels.capacity() * size_of::<DataType>()
            + labels.sum::<usize>()
    }
}

fn read_whole<T>(
    mut input: Input<'_>,
    read: impl FnOnce(&mut Input<'_>) -> Result<T, Problem>,
) -> Result<T, Problem> {
    let result = read(&mut input)?;
    if input.0.is_empty() {
        Ok(result)
    } else {
        Err("a part of a table is too long")
    }
}

fn write_labels(out: &mut Vec<u8>, labels: &[DataType]) {
    for label in labels {
        let label = label.as_str();
        out.push(u8::try_from(label.len()).expect("labels are checked when they are made"));
        out.extend_from_slice(label.as_bytes());
    }
}

fn read_labels(input: &mut Input<'_>) -> Result<Vec<DataType>, Problem> {
    let mut labels = Vec::new();
    while let Some([length]) = input.array() {
        let label = input
            .take(length.into())
            .and_then(|label| str::from_utf8(label).ok())
            .and_then(|label| DataType::label(label).ok())
            .ok_or("a table's data types are damaged")?;
        labels.push(label);
    }
    labels.shrink_to_fit();
    Ok(labels)
}

/// Reads objects one after another, and loads blocks as they are needed.
struct Objects<'a> {
    table: &'a Table,
    head: &'a Head,
    reader: &'a mut Reader,
    first_block: u32,
    next_block: u32,
    /// The bytes of the objects in the blocks from `first_block` to `next_block`.
    bytes: Vec<u8>,
    /// Where the next object starts in `bytes`.
    at: usize,
}

/// The numbers in front of an object.
struct ObjectHead {
    kind: u64,
    /// 0 is `block`, 1 the first label of the table.
    data_type: usize,
    key_length: usize,
    commit_no: CommitNo,
    value_length: usize,
}

impl ObjectHead {
    fn write(&self, out: &mut Vec<u8>, first_commit: CommitNo) {
        use crate::format::write_short;
        write_short(out, (self.data_type as u64) << 2 | self.kind);
        write_short(out, self.key_length as u64);
        write_short(out, self.commit_no.0 - first_commit.0);
        if self.kind == PUT {
            write_short(out, self.value_length as u64);
        }
    }

    /// Gives `None` if more bytes are needed.
    fn read(input: &mut Input<'_>, head: &Head) -> Option<Result<Self, Problem>> {
        let first = input.short()?;
        let key_length = input.short()?;
        let commit_no = head.first_commit.0.checked_add(input.short()?);
        let kind = first & 3;
        let value_length = if kind == PUT { input.short()? } else { 0 };
        let data_type = usize::try_from(first >> 2).unwrap_or(usize::MAX);
        let is_good = match kind {
            PUT => data_type <= head.labels.len() && value_length <= head.objects_size,
            DELETE => data_type == 0,
            _ => false,
        };
        let (true, Some(commit_no), 1..) = (is_good, commit_no, key_length) else {
            return Some(Err(DAMAGED_OBJECT));
        };
        if key_length > MAX_KEY as u64 {
            return Some(Err(DAMAGED_OBJECT));
        }
        Some(Ok(Self {
            kind,
            data_type,
            key_length: usize::try_from(key_length).ok()?,
            commit_no: CommitNo(commit_no),
            value_length: usize::try_from(value_length).ok()?,
        }))
    }
}

impl<'a> Objects<'a> {
    /// Starts with the first object that starts in this block.
    fn from_block(
        table: &'a Table,
        head: &'a Head,
        reader: &'a mut Reader,
        block: u32,
    ) -> Result<Self, Error> {
        let mut objects = Self {
            table,
            head,
            reader,
            first_block: block,
            next_block: block,
            bytes: Vec::new(),
            at: 0,
        };
        let start = u16::from_le_bytes(objects.load(1)?);
        objects.at = start.into();
        if objects.at >= objects.bytes.len() {
            return Err(table.damaged(block, "no object starts in a block"));
        }
        Ok(objects)
    }

    /// Loads more blocks, and gives the start of the first one.
    fn load(&mut self, count: u32) -> Result<[u8; START_SIZE], Error> {
        let (first, end) = (self.next_block, self.next_block.saturating_add(count));
        if end > self.head.object_blocks {
            return Err(self.damaged(DAMAGED_OBJECT));
        }
        let mut start = None;
        let ranges = self.table.slots.ranges();
        self.bytes.reserve(count as usize * PIECE);
        self.reader
            .read(self.table.owner, ranges, first, count, |data| {
                let (place, objects) = data.split_at(START_SIZE);
                start = start.or_else(|| place.try_into().ok());
                self.bytes.extend_from_slice(objects);
            })?;
        self.next_block = end;
        if end == self.head.object_blocks {
            // The rest of the last block is filled up with zeros.
            let filler = u64::from(end) * PIECE as u64 - self.head.objects_size;
            let filler = usize::try_from(filler).expect("it is less than a block");
            self.bytes.truncate(self.bytes.len() - filler);
        }
        Ok(start.expect("at least one block was read"))
    }

    /// Makes sure that this many bytes after `at` are loaded.
    fn need(&mut self, count: usize) -> Result<(), Error> {
        let missing = (self.at + count).saturating_sub(self.bytes.len());
        if missing > 0 {
            let blocks = u32::try_from(missing.div_ceil(PIECE)).unwrap_or(u32::MAX);
            self.load(blocks)?;
            if self.at + count > self.bytes.len() {
                return Err(self.damaged(DAMAGED_OBJECT));
            }
        }
        Ok(())
    }

    /// Reads the numbers in front of the next object, and moves on to its key.
    fn next_head(&mut self) -> Result<ObjectHead, Error> {
        loop {
            // The object before can be longer than what is loaded.
            if let Some(bytes) = self.bytes.get(self.at..) {
                let mut input = Input(bytes);
                if let Some(next) = ObjectHead::read(&mut input, self.head) {
                    let next = next.map_err(|problem| self.damaged(problem))?;
                    self.at = self.bytes.len() - input.0.len();
                    return Ok(next);
                }
            }
            self.load(1)?;
        }
    }

    /// Reads the value of this object. `at` has to be behind its key.
    fn found(&mut self, head: &ObjectHead) -> Result<Found, Error> {
        self.need(head.value_length)?;
        let bytes = &self.bytes[self.at..self.at + head.value_length];
        let object = (head.kind == PUT).then(|| Object {
            data_type: match head.data_type.checked_sub(1) {
                None => DataType::Block,
                Some(label) => self.head.labels[label].clone(),
            },
            bytes: bytes.into(),
        });
        self.at += head.value_length;
        Ok(Found {
            commit_no: head.commit_no,
            object,
        })
    }

    /// Looks for a key among the objects that start in the first block.
    fn find(mut self, key: &str) -> Result<Option<Found>, Error> {
        let end = self.bytes.len();
        while self.at < end {
            let next = self.next_head()?;
            if next.key_length == key.len() {
                self.need(key.len())?;
                if self.bytes[self.at..self.at + key.len()] == *key.as_bytes() {
                    self.at += key.len();
                    return self.found(&next).map(Some);
                }
            }
            self.at += next.key_length + next.value_length;
        }
        Ok(None)
    }

    /// The error for something wrong at `at`.
    fn damaged(&self, problem: Problem) -> Error {
        let block = self.first_block as usize + self.at / PIECE;
        let block = u32::try_from(block).unwrap_or(u32::MAX);
        self.table
            .damaged(block.min(self.head.object_blocks - 1), problem)
    }
}
