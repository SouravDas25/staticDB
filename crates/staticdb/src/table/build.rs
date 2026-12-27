//! Writes a new sorted table.

use std::collections::HashMap;
use std::io;

use super::filter::Filter;
use super::index::Index;
use super::{Entry, Head, Kind, NO_START, ObjectHead, START_SIZE, Table, write_labels};
use crate::disk::WriteError;
use crate::large::Flushed;
use crate::manifest::TableInfo;
use crate::object::{CommitNo, DataType};
use crate::pages::{BLOCK, BLOCK_DATA, OwnerId, PageFile, Pages, SLOT_BLOCKS, write_block};
use crate::shard::{Bound, HashedKey, KeyHash};
use crate::slots::Slots;

/// How many slots are taken at once: 1 MiB. What is left over at the end is given back.
const TAKEN_SLOTS: u32 = 16;
/// With fewer slots left than this, only those that are needed right away are taken: 16 MiB.
const PLENTY: u32 = 16 * TAKEN_SLOTS;
/// How much is written at once.
const WRITE_SIZE: usize = 4 * SLOT_BLOCKS as usize * BLOCK;

/// Takes objects in order and writes them to free slots. The table exists only once it
/// is finished and flushed. If it is dropped before that, its slots are free again.
pub(crate) struct Builder<'a> {
    pages: &'a Pages,
    /// Opened when there is something to write.
    file: Option<PageFile>,
    owner: OwnerId,
    slots: Slots,
    /// How many blocks are written.
    written: u32,
    /// Finished blocks that are not written yet.
    waiting: Vec<u8>,
    /// The data of the block that is being filled.
    block: Vec<u8>,
    /// Its number.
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
pub(crate) struct Unflushed(Table);

impl Unflushed {
    /// Makes sure that these tables stay on the disk, with one flush for all of them.
    pub fn flush(tables: Vec<Self>, pages: &Pages) -> Result<Vec<Table>, WriteError> {
        if !tables.is_empty() {
            pages.flush()?;
        }
        Ok(tables.into_iter().map(|Self(table)| table).collect())
    }

    /// The flush has to be one that started after the table was finished.
    pub fn after(self, _: &Flushed) -> Table {
        self.0
    }
}

impl<'a> Builder<'a> {
    /// No commit number that will be added is below `first_commit`.
    pub fn new(pages: &'a Pages, first_commit: CommitNo, has_filter: bool) -> Self {
        Self {
            pages,
            file: None,
            owner: pages.new_owner(),
            slots: pages.slots().none(),
            written: 0,
            waiting: Vec::new(),
            block: Vec::with_capacity(BLOCK_DATA),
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

    /// Notes where the object starts, if it is the first one in its block.
    fn start_object(&mut self, key: &HashedKey<'_>) -> io::Result<()> {
        if self.block.len() == BLOCK_DATA {
            self.finish_block()?;
        }
        if self.block.is_empty() {
            self.block.extend_from_slice(&NO_START);
        }
        if self.block[..START_SIZE] == NO_START {
            let start = u16::try_from(self.block.len() - START_SIZE).expect("a block is short");
            self.block[..START_SIZE].copy_from_slice(&start.to_le_bytes());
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
            if self.block.len() == BLOCK_DATA {
                self.finish_block()?;
                self.block.extend_from_slice(&NO_START);
            }
            let room = BLOCK_DATA - self.block.len();
            let (now, later) = bytes.split_at(bytes.len().min(room));
            self.block.extend_from_slice(now);
            bytes = later;
        }
        Ok(())
    }

    fn finish_block(&mut self) -> io::Result<()> {
        write_block(&mut self.waiting, self.owner, self.number, &self.block);
        self.block.clear();
        self.number += 1;
        if self.waiting.len() >= WRITE_SIZE {
            self.write_waiting()?;
        }
        Ok(())
    }

    fn write_waiting(&mut self) -> io::Result<()> {
        let missing = (self.number.div_ceil(SLOT_BLOCKS)).saturating_sub(self.slots.count());
        if missing > 0 {
            // In a nearly full store, others may need the rest.
            let has_enough = self.pages.room() >= PLENTY;
            let count = if has_enough { TAKEN_SLOTS } else { 0 };
            self.slots.extend(self.pages.take(missing.max(count))?);
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(self.pages.open_file()?),
        };
        file.write(&self.slots, self.written, &self.waiting)?;
        self.waiting.clear();
        self.written = self.number;
        Ok(())
    }

    /// Writes the rest. There has to be at least one object.
    pub fn finish(mut self) -> io::Result<Unflushed> {
        self.write_rest()?;
        self.slots.truncate(self.number.div_ceil(SLOT_BLOCKS));
        let info = TableInfo {
            owner: self.owner,
            blocks: self.number,
            objects: self.objects,
            deletes: self.deletes,
            first_commit: self.lowest_commit,
            clean: CommitNo(0),
            level: 0,
            start: Bound::START,
            ranges: Vec::new(),
        };
        Ok(Unflushed(Table::new(&info, self.slots)))
    }

    fn write_rest(&mut self) -> io::Result<()> {
        if !self.block.is_empty() {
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
        for data in parts.chunks(BLOCK_DATA) {
            self.block.extend_from_slice(data);
            self.finish_block()?;
        }
        let footer = head.write_footer(index, labels, filter);
        self.block.extend_from_slice(&footer);
        self.finish_block()?;
        self.write_waiting()
    }
}
