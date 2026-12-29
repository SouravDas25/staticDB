//! Sorted tables: objects in the page file that never change once they are written.
//!
//! The objects are one long row of bytes, cut into blocks. After them come the index,
//! the data types and the filter, and then one block that says how long each part is.

mod build;
mod cursor;
mod filter;
mod heads;
mod index;
mod info;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use crate::clearing::Marks;
use crate::stored::{Pointer, Stored};
use staticdb_files::{OwnerId, PIECE, PageFile, Place};
use staticdb_types::{
    Bound, CommitNo, DataType, Error, HashedKey, Input, MAX_KEY, Object, Problem,
};

pub use build::{Builder, UnflushedTable};
pub use cursor::Cursor;
pub use heads::Heads;
pub use info::{TableInfo, read_table, write_table};

use filter::Filter;
use index::Index;

/// A table is cut into blocks of this many bytes. Each is one piece of its place, so reading one
/// takes a single read of 4 KiB.
pub const BLOCK: usize = PIECE;
/// Each block of objects starts with the place of the first object that starts in it.
const START_SIZE: usize = 2;
/// No object starts in this block.
const NO_START: [u8; START_SIZE] = [0xFF; START_SIZE];
/// How many bytes of objects fit in a block.
const OBJECTS: usize = BLOCK - START_SIZE;

/// What an object is. The numbers are part of the format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Put = 1,
    Delete = 2,
    /// The value is only the place of the real one.
    PutLarge = 3,
}

/// How long the place of a large value is: its owner number and its size.
const POINTER: usize = 16;

const DAMAGED_OBJECT: Problem = "an object is damaged";

pub struct Table {
    place: Place,
    /// How many keys it has, deleted ones included.
    objects: u32,
    deletes: u32,
    /// The lowest commit number in the table.
    first_commit: CommitNo,
    /// Kept in memory while there is room for it.
    head: RwLock<Option<Arc<Head>>>,
    last_used: AtomicU64,
    /// A part of it could not be read back, so it has to stay as it is.
    is_damaged: AtomicBool,
}

/// Everything in a table except the objects.
pub struct Head {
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

/// What a table says about a key. It is `None` if the key was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub commit_no: CommitNo,
    pub stored: Option<Stored>,
}

/// What a table holds for a key, as it is on the disk.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub kind: Kind,
    pub data_type: &'a DataType,
    pub bytes: &'a [u8],
}

impl<'a> Entry<'a> {
    /// `place` is where the place of a large value is written to.
    pub fn new(stored: Option<&'a Stored>, place: &'a mut [u8; POINTER]) -> Self {
        let (kind, data_type, bytes) = match stored {
            None => (Kind::Delete, &DataType::Block, &[][..]),
            Some(Stored::Small(object)) => (Kind::Put, &object.data_type, &object.bytes[..]),
            Some(Stored::Large(pointer)) => {
                place[..8].copy_from_slice(&pointer.owner.0.to_le_bytes());
                place[8..].copy_from_slice(&pointer.size.to_le_bytes());
                (Kind::PutLarge, &pointer.data_type, &place[..])
            }
        };
        Self {
            kind,
            data_type,
            bytes,
        }
    }

    /// Which large value it stands for, if it does.
    pub fn large_value(&self) -> Option<OwnerId> {
        (self.kind == Kind::PutLarge).then(|| {
            let owner = Input(self.bytes).u64();
            OwnerId(owner.expect("the length was checked"))
        })
    }

    pub fn stored(&self) -> Option<Stored> {
        let data_type = self.data_type.clone();
        match self.kind {
            Kind::Delete => None,
            Kind::Put => Some(Stored::Small(Object {
                data_type,
                bytes: self.bytes.into(),
            })),
            Kind::PutLarge => {
                let mut input = Input(self.bytes);
                let mut number = || input.u64().expect("the length was checked");
                Some(Stored::Large(Pointer {
                    data_type,
                    owner: OwnerId(number()),
                    size: number(),
                }))
            }
        }
    }
}

impl Table {
    /// A table that is in the manifest, in the place that it has there.
    pub const fn new(info: &TableInfo, place: Place) -> Self {
        Self::with_place(place, info.objects, info.deletes, info.first_commit)
    }

    const fn with_place(place: Place, objects: u32, deletes: u32, first_commit: CommitNo) -> Self {
        Self {
            place,
            objects,
            deletes,
            first_commit,
            head: RwLock::new(None),
            last_used: AtomicU64::new(0),
            is_damaged: AtomicBool::new(false),
        }
    }

    /// What the manifest needs to know. The rest is up to the caller.
    pub fn info(&self, level: u8, start: Bound) -> TableInfo {
        TableInfo {
            objects: self.objects,
            deletes: self.deletes,
            first_commit: self.first_commit,
            marks: Marks::default(),
            level,
            start,
            place: self.place.info(),
        }
    }

    pub const fn owner(&self) -> OwnerId {
        self.place.owner()
    }

    /// Its size, in blocks of 4 KiB.
    pub fn blocks(&self) -> u32 {
        let blocks = self.place.size().div_ceil(BLOCK as u64);
        u32::try_from(blocks).expect("a place has fewer blocks")
    }

    #[cfg(any(test, feature = "testing"))]
    pub const fn place(&self) -> &Place {
        &self.place
    }

    /// How many keys it has, deleted ones included.
    pub const fn objects(&self) -> u32 {
        self.objects
    }

    pub const fn deletes(&self) -> u32 {
        self.deletes
    }

    pub fn is_damaged(&self) -> bool {
        self.is_damaged.load(Ordering::Relaxed)
    }

    /// The lowest commit number in the table.
    pub const fn first_commit(&self) -> CommitNo {
        self.first_commit
    }

    /// About how many blocks there are between these places.
    pub fn blocks_in(
        self: &Arc<Self>,
        start: &Bound,
        end: Option<&Bound>,
        file: &mut PageFile,
    ) -> Result<u32, Error> {
        let head = self.head(file)?;
        let block = |bound: &Bound| {
            let key = bound.key.as_deref().unwrap_or_default();
            head.index.find(bound.hash, key).unwrap_or(0)
        };
        let end = end.map_or(head.object_blocks, |end| block(end) + 1);
        Ok(end.saturating_sub(block(start)))
    }

    /// The head for something else than a lookup. It is not kept in memory, because tables
    /// that are read from front to back are often removed right after.
    fn head(self: &Arc<Self>, file: &mut PageFile) -> Result<Arc<Head>, Error> {
        if let Some(head) = heads::loaded(self) {
            return Ok(head);
        }
        let head = Head::read(self, file);
        head.map(Arc::new)
            .inspect_err(|error| self.mark_damaged(error))
    }

    /// Notes that something in it could not be read back.
    fn mark_damaged(&self, error: &Error) {
        if matches!(error, Error::Damaged { .. }) {
            self.is_damaged.store(true, Ordering::Relaxed);
        }
    }

    /// Looks for a key, or gives `None` if this table knows nothing about it.
    pub fn get(
        self: &Arc<Self>,
        key: &HashedKey<'_>,
        heads: &Heads,
        file: &mut PageFile,
    ) -> Result<Option<Found>, Error> {
        let head = heads.get(self, file)?;
        if !head.filter.may_contain(key.whole) {
            return Ok(None);
        }
        let Some(block) = head.index.find(key.hash, key.key) else {
            return Ok(None);
        };
        Objects::from_block(Arc::clone(self), head, file, block, 1)?.find(key.key, file)
    }

    /// Whether the part of the table that is in memory already rules this key out.
    pub fn rules_out(&self, key: &HashedKey<'_>) -> bool {
        heads::loaded(self).is_some_and(|head| !head.filter.may_contain(key.whole))
    }

    fn damaged(&self, block: u32, problem: Problem) -> Error {
        self.place.damaged(start_of(block), problem)
    }
}

/// Where a block starts in its table.
fn start_of(block: u32) -> u64 {
    u64::from(block) * BLOCK as u64
}

/// How long the last block of a table is. The others are full.
const FOOTER: usize = 36;

impl Head {
    fn write_footer(&self, index: usize, labels: usize, filter: usize) -> [u8; FOOTER] {
        let mut out = [0; FOOTER];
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

    fn read(table: &Table, file: &mut PageFile) -> Result<Self, Error> {
        let last = table.blocks() - 1;
        let mut footer = Vec::with_capacity(FOOTER);
        file.read_into(&table.place, start_of(last), FOOTER, &mut footer)?;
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
        let blocks = size.div_ceil(BLOCK) as u64;
        if u64::from(object_blocks) + blocks != u64::from(last)
            || objects_size.div_ceil(OBJECTS as u64) != u64::from(object_blocks)
        {
            return Err(table.damaged(last, "the parts of a table have the wrong size"));
        }

        let mut bytes = Vec::with_capacity(size);
        file.read_into(&table.place, start_of(object_blocks), size, &mut bytes)?;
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
struct Objects {
    table: Arc<Table>,
    head: Arc<Head>,
    first_block: u32,
    next_block: u32,
    /// How many blocks are loaded at once.
    ahead: u32,
    /// The bytes of the objects in the blocks from `first_block` to `next_block`.
    bytes: Vec<u8>,
    /// Where the next object starts in `bytes`.
    at: usize,
}

/// The numbers in front of an object.
struct ObjectHead {
    kind: Kind,
    /// 0 is `block`, 1 the first label of the table.
    data_type: usize,
    key_length: usize,
    commit_no: CommitNo,
    value_length: usize,
}

impl ObjectHead {
    fn write(&self, out: &mut Vec<u8>, first_commit: CommitNo) {
        use staticdb_types::write_short;
        write_short(out, (self.data_type as u64) << 2 | self.kind as u64);
        write_short(out, self.key_length as u64);
        write_short(out, self.commit_no.0 - first_commit.0);
        if self.kind == Kind::Put {
            write_short(out, self.value_length as u64);
        }
    }

    /// Gives `None` if more bytes are needed.
    fn read(input: &mut Input<'_>, head: &Head) -> Option<Result<Self, Problem>> {
        let first = input.short()?;
        let key_length = input.short()?;
        let commit_no = head.first_commit.0.checked_add(input.short()?);
        let (kind, value_length) = match first & 3 {
            1 => (Kind::Put, input.short()?),
            2 => (Kind::Delete, 0),
            3 => (Kind::PutLarge, POINTER as u64),
            _ => return Some(Err(DAMAGED_OBJECT)),
        };
        let data_type = usize::try_from(first >> 2).unwrap_or(usize::MAX);
        let is_good = match kind {
            Kind::Delete => data_type == 0,
            _ => data_type <= head.labels.len() && value_length <= head.objects_size,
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

impl Objects {
    /// Starts with the first object that starts in this block.
    fn from_block(
        table: Arc<Table>,
        head: Arc<Head>,
        file: &mut PageFile,
        block: u32,
        ahead: u32,
    ) -> Result<Self, Error> {
        let mut objects = Self {
            table,
            head,
            first_block: block,
            next_block: block,
            ahead,
            bytes: Vec::new(),
            at: 0,
        };
        let start = u16::from_le_bytes(objects.load(file, 1)?);
        objects.at = start.into();
        if objects.at >= objects.bytes.len() {
            return Err(objects.table.damaged(block, "no object starts in a block"));
        }
        Ok(objects)
    }

    /// Loads at least this many blocks more, and gives the start of the first one.
    fn load(&mut self, file: &mut PageFile, count: u32) -> Result<[u8; START_SIZE], Error> {
        let left = self.head.object_blocks - self.next_block;
        if count > left {
            return Err(self.damaged(DAMAGED_OBJECT));
        }
        let count = count.max(self.ahead).min(left);
        let mut start = None;
        self.bytes.reserve(count as usize * OBJECTS);
        let length = u64::from(count) * BLOCK as u64;
        file.read(
            &self.table.place,
            start_of(self.next_block),
            length,
            |data| {
                let (place, objects) = data.split_at(START_SIZE);
                start = start.or_else(|| place.try_into().ok());
                self.bytes.extend_from_slice(objects);
            },
        )?;
        self.next_block += count;
        if self.next_block == self.head.object_blocks {
            // The rest of the last block is filled up with zeros.
            let filler = u64::from(self.next_block) * OBJECTS as u64 - self.head.objects_size;
            let filler = usize::try_from(filler).expect("it is less than a block");
            self.bytes.truncate(self.bytes.len() - filler);
        }
        Ok(start.expect("at least one block was read"))
    }

    /// Makes sure that this many bytes after `at` are loaded.
    fn need(&mut self, file: &mut PageFile, count: usize) -> Result<(), Error> {
        let missing = (self.at + count).saturating_sub(self.bytes.len());
        if missing > 0 {
            let blocks = u32::try_from(missing.div_ceil(OBJECTS)).unwrap_or(u32::MAX);
            self.load(file, blocks)?;
            if self.at + count > self.bytes.len() {
                return Err(self.damaged(DAMAGED_OBJECT));
            }
        }
        Ok(())
    }

    /// Reads the numbers in front of the next object, and moves on to its key.
    fn next_head(&mut self, file: &mut PageFile) -> Result<ObjectHead, Error> {
        loop {
            // The object before can be longer than what is loaded.
            if let Some(bytes) = self.bytes.get(self.at..) {
                let mut input = Input(bytes);
                if let Some(next) = ObjectHead::read(&mut input, &self.head) {
                    let next = next.map_err(|problem| self.damaged(problem))?;
                    self.at = self.bytes.len() - input.0.len();
                    return Ok(next);
                }
            }
            self.load(file, 1)?;
        }
    }

    /// What this object holds. `start` is where its value starts.
    fn entry(&self, head: &ObjectHead, start: usize) -> Entry<'_> {
        Entry {
            kind: head.kind,
            data_type: match head.data_type.checked_sub(1) {
                None => &DataType::Block,
                Some(label) => &self.head.labels[label],
            },
            bytes: &self.bytes[start..start + head.value_length],
        }
    }

    /// Looks for a key among the objects that start in the first block.
    fn find(mut self, key: &[u8], file: &mut PageFile) -> Result<Option<Found>, Error> {
        let end = self.bytes.len();
        while self.at < end {
            let next = self.next_head(file)?;
            if next.key_length == key.len() {
                self.need(file, key.len())?;
                if self.bytes[self.at..self.at + key.len()] == *key {
                    self.at += key.len();
                    self.need(file, next.value_length)?;
                    return Ok(Some(Found {
                        commit_no: next.commit_no,
                        stored: self.entry(&next, self.at).stored(),
                    }));
                }
            }
            self.at += next.key_length + next.value_length;
        }
        Ok(None)
    }

    /// The error for something wrong at `at`.
    fn damaged(&self, problem: Problem) -> Error {
        let block = self.first_block as usize + self.at / OBJECTS;
        let block = u32::try_from(block).unwrap_or(u32::MAX);
        self.table
            .damaged(block.min(self.head.object_blocks - 1), problem)
    }
}
