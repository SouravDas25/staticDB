//! For tests that look into the page file, or damage it.

use super::blocks::{self, BLOCK_HEAD};
use super::{OwnerId, Pages, Place, PlaceInfo};
use staticdb_bitmap::Run;

/// How much of the file is read and checked at once.
pub const BLOCK: usize = blocks::BLOCK;
/// How much of the file is taken and freed at once.
pub const SLOT: u64 = blocks::SLOT as u64;
/// How much data fits in a slot.
pub const SLOT_DATA: u64 = blocks::SLOT_BLOCKS as u64 * super::PIECE as u64;

/// How many slots of the file are in use, without the first one.
pub fn slots_in_use(pages: &Pages) -> u64 {
    pages.sizes().1 / SLOT - 1
}

/// How many slots a place of this size has.
#[must_use]
pub const fn slots_for(size: u64) -> u64 {
    blocks::slots_for(size)
}

/// A place in these slots, given as first number and count.
///
/// # Panics
///
/// If the size does not fit.
#[must_use]
pub fn place_info(owner: OwnerId, size: u64, slots: &[(u32, u32)]) -> PlaceInfo {
    let runs = slots.iter().map(|&(first, count)| Run { first, count });
    PlaceInfo::new(owner, size, runs.collect()).unwrap()
}

/// Where in the file the block with this byte of the place is.
pub fn position(place: &Place, at: u64) -> u64 {
    place.position(at)
}

/// A block with other data, but a good checksum, in the place of the one with this byte.
#[must_use]
pub fn forged_block(place: &Place, at: u64, data: &[u8]) -> [u8; BLOCK] {
    let mut out = [0; BLOCK];
    let number = u32::try_from(at / super::PIECE as u64).unwrap();
    blocks::write_block(&mut out, place.owner(), number, data);
    out
}

/// The data in a block of the file.
#[must_use]
pub fn data_of(block: &[u8]) -> &[u8] {
    &block[BLOCK_HEAD..]
}
