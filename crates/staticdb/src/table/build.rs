//! Writes a new sorted table.

use std::collections::HashMap;
use std::io;

use super::filter::Filter;
use super::index::Index;
use super::{DELETE, Head, NO_START, ObjectHead, PUT, START_SIZE, Table, write_labels};
use crate::disk::{WriteError, random};
use crate::object::{CommitNo, DataType, Object};
use crate::pages::{BLOCK, BLOCK_DATA, OwnerId, Pages, SLOT_BLOCKS, write_block};
use crate::shard::{HashedKey, KeyHash};
use crate::slots::Slots;

/// How many slots are taken at once: 1 MiB. What is left over at the end is given back.
const TAKEN_SLOTS: u32 = 16;
/// How much is written at once.
const WRITE_SIZE: usize = 4 * SLOT_BLOCKS as usize * BLOCK;

/// Takes objects in order and writes them to free slots. The table exists only once it
/// is finished. If it is dropped before that, its slots are free again.
pub(crate) struct Builder<'a> {
    pages: &'a Pages,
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

    first_commit: CommitNo,
    objects_size: u64,
    last_hash: Option<KeyHash>,
    index: Index,
    labels: Vec<DataType>,
    label_numbers: HashMap<DataType, usize>,
    /// The hashes of all keys, for the filter.
    keys: Vec<u64>,
    object_head: Vec<u8>,
}

impl<'a> Builder<'a> {
    /// `first_commit` is the lowest commit number that will be added.
    pub fn new(pages: &'a Pages, first_commit: CommitNo) -> io::Result<Self> {
        Ok(Self {
            pages,
            owner: OwnerId(u64::from_le_bytes(random()?)),
            slots: pages.slots().none(),
            written: 0,
            waiting: Vec::with_capacity(WRITE_SIZE),
            block: Vec::with_capacity(BLOCK_DATA),
            number: 0,
            first_commit,
            objects_size: 0,
            last_hash: None,
            index: Index::default(),
            labels: Vec::new(),
            label_numbers: HashMap::new(),
            keys: Vec::new(),
            object_head: Vec::new(),
        })
    }

    /// Adds the next object. `None` marks a deleted key. They have to come in order, and
    /// each key only once.
    pub fn add(
        &mut self,
        key: &HashedKey<'_>,
        commit_no: CommitNo,
        object: Option<&Object>,
    ) -> io::Result<()> {
        self.start_object(key)?;
        let head = ObjectHead {
            kind: if object.is_some() { PUT } else { DELETE },
            data_type: object.map_or(0, |object| self.label_number(&object.data_type)),
            key_length: key.key.len(),
            commit_no,
            value_length: object.map_or(0, |object| object.bytes.len()),
        };
        let mut bytes = std::mem::take(&mut self.object_head);
        bytes.clear();
        head.write(&mut bytes, self.first_commit);
        self.put(&bytes)?;
        self.object_head = bytes;
        self.put(key.key.as_bytes())?;
        self.put(object.map_or(&[], |object| &object.bytes[..]))?;
        self.last_hash = Some(key.hash);
        self.keys.push(key.whole);
        Ok(())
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
        while self.slots.count() < self.number.div_ceil(SLOT_BLOCKS) {
            self.slots.extend(self.pages.take(TAKEN_SLOTS)?);
        }
        self.pages.write(&self.slots, self.written, &self.waiting)?;
        self.waiting.clear();
        self.written = self.number;
        Ok(())
    }

    /// Writes the rest and flushes it, so a table that exists is always safely on disk.
    pub fn finish(mut self) -> Result<Table, WriteError> {
        self.write_rest().map_err(WriteError::Write)?;
        self.pages.flush()?;
        self.slots.truncate(self.number.div_ceil(SLOT_BLOCKS));
        Ok(Table::new(self.owner, self.number, self.slots))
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
            filter: Filter::new(&self.keys),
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
