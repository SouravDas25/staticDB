//! Places in the page file: what is being written, what is written, and what is certain to
//! stay.

use super::PAGES;
use super::blocks::{MOST_SLOTS, PIECE, locate, slots_for};
use crate::slots::Slots;
use staticdb_bitmap::Run;
use staticdb_types::{Error, Input, Problem};

/// The number of whatever has a place. None is ever used twice, so a block that is left over
/// from an earlier owner is noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OwnerId(pub u64);

/// Some bytes in the page file. They never change. When this is dropped, their room is free
/// again.
#[derive(Debug)]
pub struct Place {
    owner: OwnerId,
    size: u64,
    slots: Slots,
}

impl Place {
    pub(super) const fn new(info: &PlaceInfo, slots: Slots) -> Self {
        Self {
            owner: info.owner,
            size: info.size,
            slots,
        }
    }

    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// How many bytes there are.
    pub const fn size(&self) -> u64 {
        self.size
    }

    pub(super) const fn slots(&self) -> &Slots {
        &self.slots
    }

    /// Everything that is needed to find it again, see [`Pages::claim`](super::Pages::claim).
    pub fn info(&self) -> PlaceInfo {
        PlaceInfo {
            owner: self.owner,
            size: self.size,
            runs: self.slots.runs().collect(),
        }
    }

    /// How many bytes [`PlaceInfo::write`] would write for it.
    pub fn info_length(&self) -> usize {
        info_length(self.slots.runs().len())
    }

    /// The error for something wrong with this byte or the ones after it.
    pub fn damaged(&self, at: u64, problem: Problem) -> Error {
        Error::damaged(PAGES, self.position(at), problem)
    }

    /// Where the block with this byte is in the file.
    pub(super) fn position(&self, at: u64) -> u64 {
        let block = u32::try_from(at / PIECE as u64).unwrap_or(u32::MAX);
        locate(&self.slots, block).map_or(0, |(position, _)| position)
    }
}

/// Says where a place is. It is what the manifest and the WAL save, and does not keep the place
/// from being used for something else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceInfo {
    owner: OwnerId,
    size: u64,
    runs: Vec<Run>,
}

/// How many bytes an owner and a size take.
const INFO_HEAD: usize = 16;
/// How many bytes slots next to each other take.
const RUN: usize = 8;

const fn info_length(runs: usize) -> usize {
    INFO_HEAD + runs * RUN
}

impl PlaceInfo {
    /// How many bytes it takes if all slots are next to each other.
    pub const SHORTEST: usize = info_length(1);

    pub(super) fn new(owner: OwnerId, size: u64, runs: Vec<Run>) -> Result<Self, Problem> {
        let count = |sum: u64, run: &Run| sum + u64::from(run.count);
        if size == 0 || slots_for(size) != runs.iter().fold(0, count) {
            return Err("a place has the wrong number of slots");
        }
        if slots_for(size) > MOST_SLOTS {
            return Err("a place is too large");
        }
        Ok(Self { owner, size, runs })
    }

    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// How many bytes there are.
    pub const fn size(&self) -> u64 {
        self.size
    }

    pub(super) fn runs(&self) -> &[Run] {
        &self.runs
    }

    /// Writes it down.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.reserve(info_length(self.runs.len()));
        out.extend_from_slice(&self.owner.0.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        for run in &self.runs {
            out.extend_from_slice(&run.first.to_le_bytes());
            out.extend_from_slice(&run.count.to_le_bytes());
        }
    }

    /// Reads what [`PlaceInfo::write`] wrote. Everything in the input belongs to it.
    pub fn read(input: &mut Input<'_>) -> Result<Self, Problem> {
        const SHORT: Problem = "a place is cut off";
        let owner = OwnerId(input.u64().ok_or(SHORT)?);
        let size = input.u64().ok_or(SHORT)?;
        let mut runs = Vec::with_capacity(input.0.len() / RUN);
        while !input.0.is_empty() {
            runs.push(Run {
                first: input.u32().ok_or(SHORT)?,
                count: input.u32().ok_or(SHORT)?,
            });
        }
        Self::new(owner, size, runs)
    }
}

/// Something new that is being written. If it is dropped, its room is free again.
#[derive(Debug)]
pub struct Writing {
    owner: OwnerId,
    size: u64,
    slots: Slots,
}

impl Writing {
    pub(super) const fn new(owner: OwnerId, slots: Slots) -> Self {
        Self {
            owner,
            size: 0,
            slots,
        }
    }

    /// The number that the finished place will have.
    pub const fn owner(&self) -> OwnerId {
        self.owner
    }

    /// How many bytes are written.
    pub const fn size(&self) -> u64 {
        self.size
    }

    pub(super) const fn slots(&self) -> &Slots {
        &self.slots
    }

    pub(super) fn add(&mut self, slots: Slots) {
        self.slots.extend(slots);
    }

    /// The first block that is not written yet.
    pub(super) fn next_block(&self) -> u32 {
        assert!(self.size.is_multiple_of(PIECE as u64), "it has ended");
        u32::try_from(self.size / PIECE as u64).expect("a place has fewer blocks")
    }

    pub(super) fn wrote(&mut self, bytes: usize) {
        self.size += bytes as u64;
    }

    /// Gives back the room that was not needed. Everything is written, but a power cut could
    /// still damage it.
    ///
    /// # Panics
    ///
    /// If nothing was written.
    #[must_use]
    pub fn finish(mut self) -> Unflushed {
        assert!(self.size > 0, "a place has at least one byte");
        let count = u32::try_from(slots_for(self.size)).expect("it was written");
        self.slots.truncate(count);
        Unflushed(Place {
            owner: self.owner,
            size: self.size,
            slots: self.slots,
        })
    }
}

/// Something that is written, but not flushed. Nothing may refer to it yet.
#[derive(Debug)]
pub struct Unflushed(Place);

impl Unflushed {
    /// The number that the place will have.
    pub const fn owner(&self) -> OwnerId {
        self.0.owner
    }

    /// The place, which is certain to stay now. The flush has to be one that started after it
    /// was finished.
    #[must_use]
    pub fn after(self, _: &Flushed) -> Place {
        self.0
    }
}

/// Only [`Pages::flush`](super::Pages::flush) gives this. Others can get a copy, if one flush
/// is for all of them.
#[derive(Debug, Clone)]
pub struct Flushed(());

impl Flushed {
    pub(super) const fn new() -> Self {
        Self(())
    }
}
