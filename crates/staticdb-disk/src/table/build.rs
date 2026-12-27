//! Writes a new sorted table.

use std::collections::HashMap;
use std::io;

use super::filter::Filter;
use super::index::Index;
use super::{BLOCK, Entry, Head, Kind, NO_START, ObjectHead, START_SIZE, Table, write_labels};
use staticdb_files::{Flushed, PageFile, Pages, Room, Unflushed, WriteError, Writing};
use staticdb_types::{CommitNo, DataType, HashedKey, KeyHash};

/// How much is written at once: 64 blocks, or nearly 256 KiB.
const WRITE_SIZE: usize = 64 * BLOCK;

/// Takes objects in order and writes them to the page file. The table exists only once it
/// is finished and flushed. If it is dropped before that, its room is free again.
pub struct Builder<'a> {
    pages: &'a Pages,
    /// Opened when there is something to write.
    file: Option<PageFile>,
    writing: Writing,
    /// Blocks that are not written yet. The last one is being filled.
    waiting: Vec<u8>,
    /// Where that one starts in `waiting`.
    block_start: usize,
    /// Its number in the table.
    number: u32,

    /// Objects save the distance from this commit.
    first_commit: CommitNo,
    /// The lowest commit that was really added.
    lowest_commit: CommitNo,
    objects: u32,
    deletes: u32,
    objects_size: u64,
    last_hash: Option<KeyHash>,
    index: Index,
    labels: Vec<DataType>,
    label_numbers: HashMap<DataType, usize>,
    /// The hashes of all keys, if there will be a filter.
    keys: Option<Vec<u64>>,
    object_head: Vec<u8>,
}

/// A finished table that a power cut could still damage.
pub struct UnflushedTable {
    place: Unflushed,
    objects: u32,
    deletes: u32,
    first_commit: CommitNo,
}

impl UnflushedTable {
    /// Makes sure that these tables stay on the disk, with one flush for all of them.
    pub fn flush(tables: Vec<Self>, pages: &Pages) -> Result<Vec<Table>, WriteError> {
        if tables.is_empty() {
            return Ok(Vec::new());
        }
        let flushed = pages.flush()?;
        let tables = tables.into_iter().map(|table| table.after(&flushed));
        Ok(tables.collect())
    }

    /// The flush has to be one that started after the table was finished.
    pub fn after(self, flushed: &Flushed) -> Table {
        let place = self.place.after(flushed);
        Table::with_place(place, self.objects, self.deletes, self.first_commit)
    }
}

impl<'a> Builder<'a> {
    /// No commit number that will be added is below `first_commit`.
    pub fn new(pages: &'a Pages, first_commit: CommitNo, has_filter: bool) -> Self {
        Self {
            pages,
            file: None,
            writing: pages.start(),
            waiting: Vec::with_capacity(WRITE_SIZE),
            block_start: 0,
            number: 0,
            first_commit,
            lowest_commit: CommitNo(u64::MAX),
            objects: 0,
            deletes: 0,
            objects_size: 0,
            last_hash: None,
            index: Index::default(),
            labels: Vec::new(),
            label_numbers: HashMap::new(),
            keys: has_filter.then(Vec::new),
            object_head: Vec::new(),
        }
    }

    /// Adds the next object. They have to come in order, and each key only once.
    pub fn add(
        &mut self,
        key: &HashedKey<'_>,
        commit_no: CommitNo,
        entry: Entry<'_>,
    ) -> io::Result<()> {
        self.start_object(key)?;
        let head = ObjectHead {
            kind: entry.kind,
            data_type: self.label_number(entry.data_type),
            key_length: key.key.len(),
            commit_no,
            value_length: entry.bytes.len(),
        };
        let mut bytes = std::mem::take(&mut self.object_head);
        bytes.clear();
        head.write(&mut bytes, self.first_commit);
        self.put(&bytes)?;
        self.object_head = bytes;
        self.put(key.key.as_bytes())?;
        self.put(entry.bytes)?;
        self.last_hash = Some(key.hash);
        self.lowest_commit = self.lowest_commit.min(commit_no);
        self.objects += 1;
        self.deletes += u32::from(entry.kind == Kind::Delete);
        if let Some(keys) = &mut self.keys {
            keys.push(key.whole);
        }
        Ok(())
    }

    /// How many blocks the objects take so far.
    pub const fn blocks(&self) -> u32 {
        self.number
    }

    /// The hash of the last key that was added.
    pub const fn last_hash(&self) -> Option<KeyHash> {
        self.last_hash
    }

    /// How many bytes still fit in the block that is being filled.
    const fn room(&self) -> usize {
        BLOCK - (self.waiting.len() - self.block_start)
    }

    /// Notes where the object starts, if it is the first one in its block.
    fn start_object(&mut self, key: &HashedKey<'_>) -> io::Result<()> {
        if self.room() == 0 {
            self.finish_block()?;
        }
        if self.room() == BLOCK {
            self.waiting.extend_from_slice(&NO_START);
        }
        let start = u16::try_from(BLOCK - self.room() - START_SIZE).expect("a block is short");
        let first = &mut self.waiting[self.block_start..][..START_SIZE];
        if first == NO_START {
            first.copy_from_slice(&start.to_le_bytes());
            let has_same_hash = self.last_hash == Some(key.hash);
            self.index
                .add(self.number, key.hash, has_same_hash.then_some(key.key));
        }
        Ok(())
    }

    fn label_number(&mut self, data_type: &DataType) -> usize {
        if *data_type == DataType::Block {
            return 0;
        }
        if let Some(&number) = self.label_numbers.get(data_type) {
            return number;
        }
        self.labels.push(data_type.clone());
        self.label_numbers
            .insert(data_type.clone(), self.labels.len());
        self.labels.len()
    }

    /// Adds bytes of an object to the blocks.
    fn put(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        self.objects_size += bytes.len() as u64;
        while !bytes.is_empty() {
            if self.room() == 0 {
                self.finish_block()?;
                self.waiting.extend_from_slice(&NO_START);
            }
            let (now, later) = bytes.split_at(bytes.len().min(self.room()));
            self.waiting.extend_from_slice(now);
            bytes = later;
        }
        Ok(())
    }

    /// Fills up the block with zeros, and starts the next one.
    fn finish_block(&mut self) -> io::Result<()> {
        self.block_start += BLOCK;
        self.waiting.resize(self.block_start, 0);
        self.number += 1;
        if self.waiting.len() >= WRITE_SIZE {
            self.write_waiting()?;
        }
        Ok(())
    }

    fn write_waiting(&mut self) -> io::Result<()> {
        let room = Room::AtLeast(self.waiting.len() as u64);
        self.pages.reserve(&mut self.writing, room)?;
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(self.pages.open_file()?),
        };
        file.write(&mut self.writing, &self.waiting)?;
        self.waiting.clear();
        self.block_start = 0;
        Ok(())
    }

    /// Writes the rest. There has to be at least one object.
    pub fn finish(mut self) -> io::Result<UnflushedTable> {
        self.write_rest()?;
        Ok(UnflushedTable {
            place: self.writing.finish(),
            objects: self.objects,
            deletes: self.deletes,
            first_commit: self.lowest_commit,
        })
    }

    fn write_rest(&mut self) -> io::Result<()> {
        if self.room() < BLOCK {
            self.finish_block()?;
        }
        let head = Head {
            object_blocks: self.number,
            objects_size: self.objects_size,
            first_commit: self.first_commit,
            index: std::mem::take(&mut self.index),
            labels: std::mem::take(&mut self.labels),
            filter: Filter::new(self.keys.as_deref().unwrap_or_default()),
        };
        let mut parts = Vec::new();
        head.index.write(&mut parts);
        let index = parts.len();
        write_labels(&mut parts, &head.labels);
        let labels = parts.len() - index;
        parts.extend_from_slice(&head.filter.0);
        let filter = parts.len() - index - labels;
        for data in parts.chunks(BLOCK) {
            self.waiting.extend_from_slice(data);
            self.finish_block()?;
        }
        // The last block is as long as this.
        let footer = head.write_footer(index, labels, filter);
        self.waiting.extend_from_slice(&footer);
        self.write_waiting()
    }
}
