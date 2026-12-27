//! The page file: all data that is not in the WAL.
//!
//! It is one large file, and whoever uses it sees only places. A [`Place`] holds any number of
//! bytes. How they are spread over the file is known only here:
//!
//! - The file is cut into slots of 64 KiB. A place has one or more of them, wherever they are,
//!   and shares none with another place. That is what is taken and what becomes free again.
//! - Each slot has 16 blocks of 4 KiB, the unit in which an SSD works. Each block says whose it
//!   is and which one it is, and has a checksum. So a block that is damaged, in the wrong place
//!   or left over from an earlier owner is always noticed.
//!
//! What is new gets its place first and its data next. Only after a flush does it count:
//! [`Writing`] becomes [`Unflushed`], and that becomes a [`Place`].

mod blocks;
mod place;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::disk::{Disk, DiskFile, WriteError, create_complete, random};
use crate::groups::{FileHeader, FileKind};
use crate::slots::{SlotMap, Slots};
use staticdb_types::Error;

use blocks::{MOST_SLOTS, SLOT, bytes, read_exact, slots_for};

pub use blocks::{PIECE, PageFile};
pub use place::{Flushed, OwnerId, Place, PlaceInfo, Unflushed, Writing};

/// The name of the file.
pub const PAGES: &str = "pages.dat";
/// The most slots that the file grows by at once: 1 GiB.
const MOST_GROWTH: u32 = 1 << 14;
/// How many slots are taken at once if nobody knows how many will be needed: 1 MiB. What is
/// left over at the end is given back.
const AHEAD: u32 = 16;
/// With less room than this, only those that are needed right away are taken: 16 MiB. Others
/// may need the rest.
const PLENTY: u32 = 16 * AHEAD;

/// The page file. It is shared by all threads. Each has a [`PageFile`] of its own for reading
/// and writing.
pub struct Pages {
    disk: Arc<dyn Disk>,
    /// The file for changing its size.
    file: Mutex<Box<dyn DiskFile>>,
    /// The same file for flushing it, so that others can go on meanwhile.
    flusher: Mutex<Flusher>,
    slots: SlotMap,
    /// The first slot. It never becomes free.
    _header: Slots,
    /// The fewest slots that the file grows by at once.
    growth: u32,
    /// The most slots that the file may have.
    most_slots: AtomicU32,
    /// Where the next owner number comes from.
    next_owner: AtomicU64,
}

struct Flusher {
    file: Box<dyn DiskFile>,
    /// A flush failed. The next one could seem to work although data is missing, because
    /// the operating system reports each error only once.
    has_failed: bool,
}

/// How much is going to be written.
#[derive(Debug, Clone, Copy)]
pub enum Room {
    /// This many bytes. Exactly the room for them is taken.
    For(u64),
    /// This many bytes now, and nobody knows how many later. A bit more is taken ahead.
    AtLeast(u64),
}

impl Pages {
    /// Makes an empty page file. The first slot holds only the header.
    pub fn create(disk: &dyn Disk, store_no: u32) -> io::Result<()> {
        let mut first_slot = Vec::with_capacity(SLOT);
        first_slot.extend_from_slice(&header(store_no).encode());
        first_slot.resize(SLOT, 0);
        create_complete(disk, PAGES, &first_slot)?;
        Ok(())
    }

    /// Opens the page file. Everything in it counts as free until it is claimed. The file grows
    /// by at least this many bytes at once.
    pub fn open(disk: Arc<dyn Disk>, store_no: u32, growth: u64) -> Result<Self, Error> {
        let file = disk.open(PAGES).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Error::damaged(PAGES, 0, "the file is missing"),
            _ => error.into(),
        })?;
        let mut first_slot = vec![0; SLOT];
        read_exact(&*file, &mut first_slot, 0)?;
        FileHeader::read(&first_slot, FileKind::Pages, 0, store_no)
            .map_err(|problem| Error::damaged(PAGES, 0, problem))?;

        // A crash while the file was growing can leave part of a slot at the end.
        let total = u32::try_from(file.size()? / SLOT as u64)
            .map_err(|_| Error::damaged(PAGES, 0, "the file is too large"))?;
        let slots = SlotMap::new(total);
        Ok(Self {
            file: Mutex::new(file),
            flusher: Mutex::new(Flusher {
                file: disk.open(PAGES)?,
                has_failed: false,
            }),
            _header: slots.take(1).expect("the first slot was just read"),
            slots,
            growth: u32::try_from(growth / SLOT as u64)
                .unwrap_or(MOST_GROWTH)
                .clamp(1, MOST_GROWTH),
            most_slots: AtomicU32::new(u32::MAX),
            next_owner: AtomicU64::new(u64::from_le_bytes(random(&*disk)?)),
            disk,
        })
    }

    fn file(&self) -> MutexGuard<'_, Box<dyn DiskFile>> {
        self.file.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A number that no owner ever had before. It starts at random each time the file is
    /// opened, and is never the same twice until it is closed.
    fn new_owner(&self) -> OwnerId {
        let number = self.next_owner.fetch_add(1, Ordering::Relaxed);
        // Different numbers stay different (`SplitMix64`), but no longer look alike.
        let mut x = number.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        OwnerId(x ^ (x >> 31))
    }

    /// Finds a place again that was written before. Gives `None` if somebody else has a part of
    /// it, or if the file is too short for it.
    pub fn claim(&self, info: &PlaceInfo) -> Option<Place> {
        Some(Place::new(info, self.slots.claim(info.runs())?))
    }

    /// Starts to write something new. It has no room yet.
    pub fn start(&self) -> Writing {
        Writing::new(self.new_owner(), self.slots.none())
    }

    /// How many bytes of the file [`Pages::reserve`] would take for this.
    pub fn missing(&self, writing: &Writing, room: Room) -> u64 {
        self.missing_slots(writing, room)
            .saturating_mul(SLOT as u64)
    }

    fn missing_slots(&self, writing: &Writing, room: Room) -> u64 {
        let (Room::For(bytes) | Room::AtLeast(bytes)) = room;
        let needed = slots_for(writing.size().saturating_add(bytes));
        let missing = needed.saturating_sub(writing.slots().count().into());
        match room {
            Room::AtLeast(_) if self.free_slots() >= PLENTY => {
                missing.next_multiple_of(AHEAD.into())
            }
            _ => missing,
        }
    }

    /// Takes the room for this. If it fails, nothing has changed.
    pub fn reserve(&self, writing: &mut Writing, room: Room) -> io::Result<()> {
        let missing = self.missing_slots(writing, room);
        if missing + u64::from(writing.slots().count()) > MOST_SLOTS {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let missing = u32::try_from(missing).expect("there are fewer slots");
        if missing > 0 {
            writing.add(self.take(missing)?);
        }
        Ok(())
    }

    /// Whether this place is in this file.
    pub fn has(&self, place: &Place) -> bool {
        place.slots().are_from(&self.slots)
    }

    /// The file may get as long as this, but not longer.
    pub fn set_limit(&self, bytes: u64) {
        let slots = u32::try_from(bytes / SLOT as u64).unwrap_or(u32::MAX);
        self.most_slots.store(slots, Ordering::Relaxed);
    }

    /// How long the file may get. See [`Pages::set_limit`].
    pub fn limit(&self) -> u64 {
        bytes(self.most_slots.load(Ordering::Relaxed))
    }

    /// How many bytes the file has, and how many of them are in use. That includes the first
    /// slot, and what is left over in the last slot of each place.
    pub fn sizes(&self) -> (u64, u64) {
        let (total, free) = self.slots.counts();
        (bytes(total), bytes(total - free))
    }

    /// How many bytes could still be taken.
    pub fn room(&self) -> u64 {
        bytes(self.free_slots())
    }

    /// The same, in slots.
    fn free_slots(&self) -> u32 {
        let (total, free) = self.slots.counts();
        let most = self.most_slots.load(Ordering::Relaxed);
        most.max(total) - (total - free)
    }

    /// Gives out no more room. After a failure, nobody knows what the disk says is in use, so
    /// nothing in the file may be written to again.
    pub fn close(&self) {
        self.slots.close();
    }

    /// Takes free slots, and makes the file longer if there are too few.
    fn take(&self, count: u32) -> io::Result<Slots> {
        loop {
            if let Some(slots) = self.slots.take(count) {
                return Ok(slots);
            }
            if self.slots.is_closed() {
                return Err(io::Error::other("an earlier flush failed"));
            }
            let file = self.file();
            // Another thread may have made it longer in the meantime.
            if let Some(slots) = self.slots.take(count) {
                return Ok(slots);
            }
            let (total, free) = self.slots.counts();
            // It doubles at first, so that small stores stay small.
            let growth = total.clamp(self.growth, MOST_GROWTH).max(count);
            let most = self.most_slots.load(Ordering::Relaxed);
            let missing = count.saturating_sub(free);
            if missing > most.saturating_sub(total) {
                let problem = "the store has reached its size limit";
                return Err(io::Error::new(io::ErrorKind::StorageFull, problem));
            }
            // If there is less room than that, take only what is needed.
            let sizes = [growth.min(most.saturating_sub(total)), missing];
            let mut result = Ok(());
            for growth in sizes {
                result = file.set_size(bytes(total + growth));
                if result.is_ok() {
                    self.slots.grow(total + growth);
                    break;
                }
            }
            result?;
        }
    }

    /// Gives the end of the file back to the disk, if it is free and there is still enough
    /// free space without it. Gives `false` if not.
    pub fn shrink(&self) -> io::Result<bool> {
        let file = self.file();
        let (total, free) = self.slots.counts();
        let cut = (total / 4).clamp(self.growth, MOST_GROWTH);
        // Merging would soon take the last free slots again.
        if total <= cut || free < 2 * cut || !self.slots.shrink(total - cut) {
            return Ok(false);
        }
        let result = file.set_size(bytes(total - cut));
        if result.is_err() {
            self.slots.grow(total);
        }
        result.map(|()| true)
    }

    /// Opens the file once more, for reading and writing. Each thread has its own, because
    /// Windows does only one thing at a time through each open file.
    pub fn open_file(&self) -> io::Result<PageFile> {
        Ok(PageFile::new(self.disk.open(PAGES)?))
    }

    /// Makes everything written so far survive a power cut. After a failure, it never works
    /// again.
    pub fn flush(&self) -> Result<Flushed, WriteError> {
        let flusher = self.flusher.lock();
        let mut flusher = flusher.unwrap_or_else(PoisonError::into_inner);
        if flusher.has_failed {
            let error = io::Error::other("an earlier flush failed");
            return Err(WriteError::Flush(error));
        }
        match flusher.file.flush() {
            Ok(()) => Ok(Flushed::new()),
            Err(error) => {
                flusher.has_failed = true;
                Err(WriteError::Flush(error))
            }
        }
    }
}

/// How many bytes of the file a place of this size takes.
#[must_use]
pub const fn room_for(size: u64) -> u64 {
    slots_for(size).saturating_mul(SLOT as u64)
}

const fn header(store_no: u32) -> FileHeader {
    FileHeader {
        kind: FileKind::Pages,
        file_no: 0,
        marker: [0; 8],
        store_no,
    }
}
