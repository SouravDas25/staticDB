//! How data is cut into slots and blocks, and how it is written and read. The layout of a
//! block is described under "Page file" in the design document.

use std::io;

use super::{OwnerId, PAGES, Place, Writing};
use crate::disk::DiskFile;
use crate::slots::Slots;
use staticdb_types::{Error, Problem};

pub(super) const BLOCK: usize = 4096;
pub(super) const BLOCK_HEAD: usize = 16;
pub(super) const SLOT_BLOCKS: u32 = 16;
pub(super) const SLOT: usize = BLOCK * SLOT_BLOCKS as usize;

/// Data is checked in pieces of this many bytes, counted from the start of a place. Reading a
/// whole one costs as much as reading a single byte of it: one block of 4 KiB.
pub const PIECE: usize = BLOCK - BLOCK_HEAD;

/// The most slots that a place can have: 16 TiB. The number of a block has only 32 bits.
pub(super) const MOST_SLOTS: u64 = (u32::MAX / SLOT_BLOCKS) as u64;

/// How many blocks are written or read at once: 256 KiB.
const AT_ONCE: usize = 64;

/// How many bytes this many slots have.
pub(super) fn bytes(slots: u32) -> u64 {
    u64::from(slots) * SLOT as u64
}

/// How many slots this many bytes of data take.
pub(super) const fn slots_for(size: u64) -> u64 {
    size.div_ceil(PIECE as u64).div_ceil(SLOT_BLOCKS as u64)
}

/// Where a block of a place is in the file, and how many blocks follow it there without a gap,
/// itself included.
pub(super) fn locate(slots: &Slots, block: u32) -> Option<(u64, u32)> {
    let run = slots.find(block / SLOT_BLOCKS)?;
    let block = block % SLOT_BLOCKS;
    Some((
        bytes(run.first) + u64::from(block) * BLOCK as u64,
        run.count.saturating_mul(SLOT_BLOCKS) - block,
    ))
}

/// Makes a finished block. If there is too little data, it is filled up with zeros.
pub(super) fn write_block(out: &mut [u8; BLOCK], owner: OwnerId, number: u32, data: &[u8]) {
    out[4..8].copy_from_slice(&number.to_le_bytes());
    out[8..BLOCK_HEAD].copy_from_slice(&owner.0.to_le_bytes());
    let (filled, rest) = out[BLOCK_HEAD..].split_at_mut(data.len());
    filled.copy_from_slice(data);
    rest.fill(0);
    let checksum = crc32fast::hash(&out[4..]);
    out[..4].copy_from_slice(&checksum.to_le_bytes());
}

/// Gives the data of a block, if it is this one and undamaged.
pub(super) fn check_block(
    block: &[u8; BLOCK],
    owner: OwnerId,
    number: u32,
) -> Result<&[u8], Problem> {
    let (head, data) = block.split_at(BLOCK_HEAD);
    if head[..4] != crc32fast::hash(&block[4..]).to_le_bytes() {
        return Err("a block's checksum is wrong");
    }
    if head[4..8] != number.to_le_bytes() || head[8..] != owner.0.to_le_bytes() {
        return Err("a block is not the one that belongs here");
    }
    Ok(data)
}

pub(super) fn read_exact(
    file: &dyn DiskFile,
    buffer: &mut [u8],
    position: u64,
) -> Result<(), Error> {
    file.read_exact_at(buffer, position)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => {
                Error::damaged(PAGES, position, "the file ends too early")
            }
            _ => error.into(),
        })
}

/// Reads and writes what is in the page file. It has the only buffer that this takes, so
/// nothing is allocated for each read or write.
pub struct PageFile {
    file: Box<dyn DiskFile>,
    /// It always has its full size, which is [`AT_ONCE`] blocks.
    buffer: Box<[[u8; BLOCK]]>,
}

impl PageFile {
    pub(super) fn new(file: Box<dyn DiskFile>) -> Self {
        Self {
            file,
            buffer: vec![[0; BLOCK]; AT_ONCE].into_boxed_slice(),
        }
    }

    /// Writes the next bytes. All but the last ones have to be whole pieces, see [`PIECE`]. If
    /// it fails, the same bytes can be written again.
    ///
    /// # Panics
    ///
    /// If there was no room reserved for them, or if they come after the last ones.
    pub fn write(&mut self, writing: &mut Writing, bytes: &[u8]) -> io::Result<()> {
        let mut block = writing.next_block();
        for data in bytes.chunks(AT_ONCE * PIECE) {
            let mut finished = &mut self.buffer[..data.len().div_ceil(PIECE)];
            for ((number, out), data) in (block..).zip(&mut *finished).zip(data.chunks(PIECE)) {
                write_block(out, writing.owner(), number, data);
            }
            while !finished.is_empty() {
                let place = locate(writing.slots(), block);
                let (position, row) = place.expect("the room was reserved");
                let count = finished.len().min(row as usize);
                let (now, later) = finished.split_at_mut(count);
                self.file.write_all_at(now.as_flattened(), position)?;
                finished = later;
                block += u32::try_from(count).expect("there are few at once");
            }
        }
        writing.wrote(bytes.len());
        Ok(())
    }

    /// Reads `count` bytes from this one on, and passes them on. They come in order, cut where
    /// one piece ends and the next one starts, see [`PIECE`]. If something is damaged, those
    /// before it have been passed on.
    ///
    /// # Panics
    ///
    /// If the place ends before that.
    pub fn read(
        &mut self,
        place: &Place,
        from: u64,
        count: u64,
        mut use_piece: impl FnMut(&[u8]),
    ) -> Result<(), Error> {
        let end = from.checked_add(count).filter(|&end| end <= place.size());
        let end = end.expect("the place is large enough");
        if count == 0 {
            return Ok(());
        }
        let block = |bytes: u64| u32::try_from(bytes).expect("a place has fewer blocks");
        let mut next = block(from / PIECE as u64);
        let last = block((end - 1) / PIECE as u64);
        while next <= last {
            let (position, row) = locate(place.slots(), next).expect("a place has enough slots");
            let count = (last - next + 1).min(row) as usize;
            let blocks = &mut self.buffer[..count.min(AT_ONCE)];
            read_exact(&*self.file, blocks.as_flattened_mut(), position)?;
            for block in blocks {
                let start = u64::from(next) * PIECE as u64;
                let data = check_block(block, place.owner(), next)
                    .map_err(|problem| place.damaged(start, problem))?;
                // Only the first and the last piece can be cut.
                let inside = |at: u64| {
                    let at = at.saturating_sub(start).min(PIECE as u64);
                    usize::try_from(at).expect("it is inside a block")
                };
                use_piece(&data[inside(from)..inside(end)]);
                next += 1;
            }
        }
        Ok(())
    }

    /// The same, but adds the bytes to `out`. They are fewer than `most` only at the end of the
    /// place. Nothing is added unless all of them are undamaged.
    pub fn read_into(
        &mut self,
        place: &Place,
        from: u64,
        most: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let left = usize::try_from(place.size() - from);
        let count = left.unwrap_or(most).min(most);
        let before = out.len();
        out.reserve(count);
        let result = self.read(place, from, count as u64, |piece| {
            out.extend_from_slice(piece);
        });
        if result.is_err() {
            out.truncate(before);
        }
        result
    }
}
