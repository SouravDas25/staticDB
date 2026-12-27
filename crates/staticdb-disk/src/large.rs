//! Values that are too large for sorted tables. Each one has slots of its own in the page
//! file, so it can be written while it arrives, and merging tables never copies it.
//!
//! The disk gets the data first. Only then does a commit say that it belongs to a key.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use staticdb_files::{
    BLOCK_DATA, OwnerId, PageFile, Pages, SLOT, SLOT_BLOCKS, SlotRange, Slots, WriteError,
    count_slots, read_ranges, write_block, write_ranges,
};
use staticdb_types::{Error, HashRange, Input, KeyHash, KeyId, Problem};

/// How many slots are taken at once for a value of unknown size: 1 MiB.
const TAKEN_SLOTS: u32 = 16;

/// A large value on the disk. Its slots are free again once nobody uses it any more.
#[derive(Debug)]
pub struct Large {
    owner: OwnerId,
    size: u64,
    slots: Slots,
}

/// What is known about a large value without reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LargeInfo {
    pub owner: OwnerId,
    pub size: u64,
    pub ranges: Vec<SlotRange>,
}

impl LargeInfo {
    pub fn new(owner: OwnerId, size: u64, ranges: Vec<SlotRange>) -> Result<Self, Problem> {
        if size == 0 || slots_for(size) != count_slots(&ranges) {
            return Err("a large value has the wrong number of slots");
        }
        Ok(Self {
            owner,
            size,
            ranges,
        })
    }
}

/// Everything about it, for the manifest or a handover.
pub fn write_large(out: &mut Vec<u8>, key: KeyId, hash: KeyHash, info: &LargeInfo) {
    out.extend_from_slice(&key.0.to_le_bytes());
    out.extend_from_slice(&hash.0.to_le_bytes());
    out.extend_from_slice(&info.owner.0.to_le_bytes());
    out.extend_from_slice(&info.size.to_le_bytes());
    write_ranges(out, &info.ranges);
}

/// Everything in the input is one large value.
pub fn read_large(input: &mut Input<'_>) -> Result<(KeyId, KeyHash, LargeInfo), Problem> {
    const SHORT: Problem = "a large value is cut off";
    let key = KeyId(u128::from_le_bytes(input.array().ok_or(SHORT)?));
    let hash = KeyHash(input.u64().ok_or(SHORT)?);
    let owner = OwnerId(input.u64().ok_or(SHORT)?);
    let size = input.u64().ok_or(SHORT)?;
    let info = LargeInfo::new(owner, size, read_ranges(input)?)?;
    Ok((key, hash, info))
}

/// How many slots a value of this size takes, unless it is far too large.
fn slots_for(size: u64) -> Option<u32> {
    let blocks = size.div_ceil(BLOCK_DATA as u64);
    u32::try_from(blocks.div_ceil(SLOT_BLOCKS.into())).ok()
}

impl Large {
    /// A value with the slots that are listed for it.
    pub const fn new(info: &LargeInfo, slots: Slots) -> Self {
        Self {
            owner: info.owner,
            size: info.size,
            slots,
        }
    }

    pub fn info(&self) -> LargeInfo {
        LargeInfo {
            owner: self.owner,
            size: self.size,
            ranges: self.slots.ranges().to_vec(),
        }
    }

    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    pub const fn size(&self) -> u64 {
        self.size
    }

    pub fn ranges(&self) -> &[SlotRange] {
        self.slots.ranges()
    }

    /// Whether it is in this page file.
    pub fn is_in(&self, pages: &Pages) -> bool {
        self.slots.are_from(pages.slots())
    }

    /// Adds up to `most` bytes to `out`, starting at this byte. It has to be the first one
    /// of a block. Nothing is added unless all of it is undamaged.
    pub fn read(
        &self,
        file: &mut PageFile,
        from: u64,
        most: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let start = out.len();
        let count = usize::try_from(self.size - from).unwrap_or(most).min(most);
        let block = |bytes: u64| u32::try_from(bytes / BLOCK_DATA as u64).expect("it has slots");
        let blocks = block(count as u64 + BLOCK_DATA as u64 - 1);
        out.reserve(blocks as usize * BLOCK_DATA);
        let add = |data: &[u8]| out.extend_from_slice(data);
        let result = file.read(self.owner, self.ranges(), block(from), blocks, add);
        // The last block is filled up with zeros.
        out.truncate(if result.is_ok() { start + count } else { start });
        result
    }
}

/// A large value that is still arriving. If it is dropped, its slots are free again.
#[derive(Debug)]
pub struct Uploading {
    owner: OwnerId,
    slots: Slots,
    /// How many blocks are written.
    blocks: u32,
    size: u64,
}

impl Uploading {
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// How many bytes of slots a value of this size takes at the start.
    pub fn first_size(size: Option<u64>) -> u64 {
        let first = u64::from(TAKEN_SLOTS) * SLOT as u64;
        size.map_or(first, |size| size.next_multiple_of(SLOT as u64))
    }

    /// Takes the slots for a value of this size, or the first ones if it is not known.
    pub fn start(pages: &Pages, size: Option<u64>) -> io::Result<Self> {
        let count = size.map_or(Some(TAKEN_SLOTS), slots_for);
        let count = count.ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(Self {
            owner: pages.new_owner(),
            slots: pages.take(count)?,
            blocks: 0,
            size: 0,
        })
    }

    /// How many more slots this many bytes need.
    pub fn missing_slots(&self, bytes: usize) -> u32 {
        let needed = slots_for(self.size + bytes as u64).unwrap_or(u32::MAX);
        let missing = needed.saturating_sub(self.slots.count());
        missing.next_multiple_of(TAKEN_SLOTS)
    }

    /// Takes the slots that this many bytes more need.
    pub fn reserve(&mut self, pages: &Pages, bytes: usize) -> io::Result<()> {
        let missing = self.missing_slots(bytes);
        if missing > 0 {
            self.slots.extend(pages.take(missing)?);
        }
        Ok(())
    }

    /// Writes the next bytes. Only the last ones may end in the middle of a block. The slots
    /// for them have to be reserved.
    pub fn write(&mut self, file: &mut PageFile, bytes: &[u8]) -> io::Result<()> {
        assert!(self.size.is_multiple_of(BLOCK_DATA as u64), "it has ended");
        let mut blocks =
            Vec::with_capacity(bytes.len().div_ceil(BLOCK_DATA) * staticdb_files::BLOCK);
        let mut number = self.blocks;
        for data in bytes.chunks(BLOCK_DATA) {
            write_block(&mut blocks, self.owner, number, data);
            number += 1;
        }
        file.write(&self.slots, self.blocks, &blocks)?;
        self.blocks = number;
        self.size += bytes.len() as u64;
        Ok(())
    }

    /// Gives back the slots that were not needed. The value is complete, but a power cut
    /// could still damage it.
    pub fn finish(mut self) -> UnflushedValue {
        let count = slots_for(self.size).expect("it was written");
        self.slots.truncate(count);
        UnflushedValue(Large {
            owner: self.owner,
            size: self.size,
            slots: self.slots,
        })
    }
}

/// A complete value. The page file has to be flushed before a commit can use it.
#[derive(Debug)]
pub struct UnflushedValue(Large);

impl UnflushedValue {
    /// The flush has to be one that started after the value was finished.
    pub fn after(self, _: &Flushed) -> Arc<Large> {
        Arc::new(self.0)
    }
}

/// Only given to those who have flushed the page file.
#[derive(Debug, Clone)]
pub struct Flushed(());

impl Flushed {
    pub fn new(pages: &Pages) -> Result<Self, WriteError> {
        pages.flush().map(|()| Self(()))
    }
}

/// The large value of every key that has one, with the hash of the key.
#[derive(Debug, Default)]
pub struct LargeValues(HashMap<KeyId, (KeyHash, Arc<Large>)>);

impl LargeValues {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Sets the value of a key, or that it has none, and gives the one from before.
    pub fn set(
        &mut self,
        key: KeyId,
        hash: KeyHash,
        value: Option<Arc<Large>>,
    ) -> Option<Arc<Large>> {
        let before = match value {
            Some(value) => self.0.insert(key, (hash, value)),
            None => self.0.remove(&key),
        };
        before.map(|(_, value)| value)
    }

    /// The value of this key, unless it has been replaced since.
    pub fn get(&self, key: KeyId, owner: OwnerId) -> Option<Arc<Large>> {
        let (_, value) = self.0.get(&key)?;
        (value.owner == owner).then(|| Arc::clone(value))
    }

    /// The keys in this range that have a large value.
    pub fn in_range(&self, range: HashRange) -> Vec<(KeyId, KeyHash)> {
        let all = self.0.iter();
        let inside = all.filter(|(_, (hash, _))| range.contains(*hash));
        inside.map(|(key, (hash, _))| (*key, *hash)).collect()
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Large>> {
        self.0.values().map(|(_, value)| value)
    }
}
