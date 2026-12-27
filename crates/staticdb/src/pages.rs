//! The page file: all data that is not in the WAL, in blocks of 4 KiB.
//!
//! Every block says whose it is and which one it is, and has a checksum. A block that
//! is damaged, in the wrong place or left over from an earlier owner is always noticed.

use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::disk::{Disk, DiskFile, WriteError, create_complete, random};
use crate::error::Error;
use crate::format::{FileHeader, FileKind};
use crate::slots::{SlotMap, SlotRange, Slots};

pub(crate) const PAGES: &str = "pages.dat";
pub(crate) const BLOCK: usize = 4096;
const BLOCK_HEAD: usize = 16;
/// How much data fits in a block.
pub(crate) const BLOCK_DATA: usize = BLOCK - BLOCK_HEAD;
pub(crate) const SLOT_BLOCKS: u32 = 16;
pub(crate) const SLOT: usize = BLOCK * SLOT_BLOCKS as usize;
/// The most slots that the file grows by at once: 1 GiB.
const MOST_GROWTH: u32 = 1 << 14;
/// The most that is read at once.
const PIECE_BLOCKS: u32 = 4 * SLOT_BLOCKS;

/// The number of a sorted table or a large value. None is ever used twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct OwnerId(pub u64);

pub(crate) struct Pages {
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

impl Pages {
    /// Makes an empty page file. The first slot holds only the header.
    pub fn create(disk: &dyn Disk, store_no: u32) -> io::Result<()> {
        let mut first_slot = header(store_no).encode().to_vec();
        first_slot.resize(SLOT, 0);
        create_complete(disk, PAGES, &first_slot)?;
        Ok(())
    }

    /// Opens the page file. All slots count as free until they are claimed.
    pub fn open(disk: Arc<dyn Disk>, store_no: u32, growth: u32) -> Result<Self, Error> {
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
            growth,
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
    pub fn new_owner(&self) -> OwnerId {
        let number = self.next_owner.fetch_add(1, Ordering::Relaxed);
        // Different numbers stay different (`SplitMix64`), but no longer look alike.
        let mut x = number.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        OwnerId(x ^ (x >> 31))
    }

    /// Which slots are free.
    pub const fn slots(&self) -> &SlotMap {
        &self.slots
    }

    /// The file may get as long as this, but not longer.
    pub fn set_limit(&self, bytes: u64) {
        let slots = u32::try_from(bytes / SLOT as u64).unwrap_or(u32::MAX);
        self.most_slots.store(slots, Ordering::Relaxed);
    }

    /// How long the file may get. See [`Pages::set_limit`].
    pub fn limit(&self) -> u64 {
        u64::from(self.most_slots.load(Ordering::Relaxed)) * SLOT as u64
    }

    /// How many bytes the file has, and how many of them are in slots that are in use.
    pub fn sizes(&self) -> (u64, u64) {
        let (total, used) = self.slots.usage();
        let bytes = |slots: u32| u64::from(slots) * SLOT as u64;
        (bytes(total), bytes(used))
    }

    /// How many slots could still be taken.
    pub fn room(&self) -> u32 {
        let (total, used) = self.slots.usage();
        let most = self.most_slots.load(Ordering::Relaxed);
        most.max(total) - used
    }

    /// Takes free slots, and makes the file longer if there are too few.
    pub fn take(&self, count: u32) -> io::Result<Slots> {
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
            let total = self.slots.total();
            // It doubles at first, so that small stores stay small.
            let growth = total.clamp(self.growth, MOST_GROWTH).max(count);
            let most = self.most_slots.load(Ordering::Relaxed);
            let missing = count.saturating_sub(self.slots.free());
            if missing > most.saturating_sub(total) {
                let problem = "the store has reached its size limit";
                return Err(io::Error::new(io::ErrorKind::StorageFull, problem));
            }
            // If there is less room than that, take only what is needed.
            let sizes = [growth.min(most.saturating_sub(total)), missing];
            let mut result = Ok(());
            for growth in sizes {
                result = file.set_size(u64::from(total + growth) * SLOT as u64);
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
        let total = self.slots.total();
        let cut = (total / 4).clamp(self.growth, MOST_GROWTH);
        // Merging would soon take the last free slots again.
        if total <= cut || self.slots.free() < 2 * cut || !self.slots.shrink(total - cut) {
            return Ok(false);
        }
        let result = file.set_size(u64::from(total - cut) * SLOT as u64);
        if result.is_err() {
            self.slots.grow(total);
        }
        result.map(|()| true)
    }

    /// Opens the file once more, for reading and writing blocks. Each thread has its own,
    /// because Windows does only one thing at a time through each open file.
    pub fn open_file(&self) -> io::Result<PageFile> {
        Ok(PageFile {
            file: self.disk.open(PAGES)?,
            buffer: Vec::new(),
        })
    }

    /// Makes everything written so far survive a power cut.
    pub fn flush(&self) -> Result<(), WriteError> {
        let flusher = self.flusher.lock();
        let mut flusher = flusher.unwrap_or_else(PoisonError::into_inner);
        if flusher.has_failed {
            let error = io::Error::other("an earlier flush failed");
            return Err(WriteError::Flush(error));
        }
        flusher.file.flush().map_err(|error| {
            flusher.has_failed = true;
            WriteError::Flush(error)
        })
    }
}

const fn header(store_no: u32) -> FileHeader {
    FileHeader {
        kind: FileKind::Pages,
        file_no: 0,
        marker: [0; 8],
        store_no,
    }
}

/// Where a block is in the file, and how many blocks follow it there without a gap,
/// itself included.
fn locate(ranges: &[SlotRange], block: u32) -> Option<(u64, u32)> {
    let mut slot = block / SLOT_BLOCKS;
    for range in ranges {
        if slot < range.count {
            let block = block % SLOT_BLOCKS;
            let position = u64::from(range.first + slot) * SLOT as u64;
            return Some((
                position + u64::from(block) * BLOCK as u64,
                (range.count - slot).saturating_mul(SLOT_BLOCKS) - block,
            ));
        }
        slot -= range.count;
    }
    None
}

/// Where a block is in the file, for error messages.
pub(crate) fn position(ranges: &[SlotRange], block: u32) -> u64 {
    locate(ranges, block).map_or(0, |(position, _)| position)
}

/// Adds one finished block to `out`. If there is too little data, it is filled up with
/// zeros.
pub(crate) fn write_block(out: &mut Vec<u8>, owner: OwnerId, number: u32, data: &[u8]) {
    assert!(data.len() <= BLOCK_DATA);
    let start = out.len();
    out.extend_from_slice(&[0; 4]); // The checksum is filled in below.
    out.extend_from_slice(&number.to_le_bytes());
    out.extend_from_slice(&owner.0.to_le_bytes());
    out.extend_from_slice(data);
    out.resize(start + BLOCK, 0);
    let checksum = crc32fast::hash(&out[start + 4..]);
    out[start..start + 4].copy_from_slice(&checksum.to_le_bytes());
}

/// Reads and writes the blocks of the page file.
pub(crate) struct PageFile {
    file: Box<dyn DiskFile>,
    buffer: Vec<u8>,
}

impl PageFile {
    /// Writes finished blocks. The first one is block `first` of the owner.
    pub fn write(&self, slots: &Slots, mut first: u32, mut blocks: &[u8]) -> io::Result<()> {
        while !blocks.is_empty() {
            let (position, row) = locate(slots.ranges(), first).expect("there are enough slots");
            let (now, later) = blocks.split_at(blocks.len().min(row as usize * BLOCK));
            self.file.write_all_at(now, position)?;
            blocks = later;
            first += row;
        }
        Ok(())
    }

    /// Reads `count` blocks of an owner, from block `first` on, and passes on the data
    /// of each.
    pub fn read(
        &mut self,
        owner: OwnerId,
        ranges: &[SlotRange],
        mut first: u32,
        mut count: u32,
        mut use_data: impl FnMut(&[u8]),
    ) -> Result<(), Error> {
        while count > 0 {
            let (position, row) = locate(ranges, first).expect("the owner has enough slots");
            let now = count.min(row).min(PIECE_BLOCKS);
            self.buffer.resize(now as usize * BLOCK, 0);
            read_exact(&*self.file, &mut self.buffer, position)?;
            for (at, block) in (0..).zip(self.buffer.as_chunks::<BLOCK>().0) {
                let data = check_block(block, owner, first + at).map_err(|problem| {
                    Error::damaged(PAGES, position + u64::from(at) * BLOCK as u64, problem)
                })?;
                use_data(data);
            }
            first += now;
            count -= now;
        }
        Ok(())
    }
}

fn check_block(block: &[u8], owner: OwnerId, number: u32) -> Result<&[u8], &'static str> {
    let (head, data) = block.split_at(BLOCK_HEAD);
    if head[..4] != crc32fast::hash(&block[4..]).to_le_bytes() {
        return Err("a block's checksum is wrong");
    }
    if head[4..8] != number.to_le_bytes() || head[8..] != owner.0.to_le_bytes() {
        return Err("a block is not the one that belongs here");
    }
    Ok(data)
}

fn read_exact(file: &dyn DiskFile, buffer: &mut [u8], position: u64) -> Result<(), Error> {
    file.read_exact_at(buffer, position)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => {
                Error::damaged(PAGES, position, "the file ends too early")
            }
            _ => error.into(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::fake::{FakeDisk, Fault};

    const OWNER: OwnerId = OwnerId(77);

    fn blocks(owner: OwnerId, first: u32, count: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for number in first..first + count {
            write_block(&mut out, owner, number, &number.to_le_bytes());
        }
        out
    }

    fn open(disk: &FakeDisk) -> Result<Pages, Error> {
        Pages::open(Arc::new(disk.clone()), 1, 2)
    }

    #[test]
    fn the_layout_matches_the_design() {
        let mut out = b"before".to_vec();
        write_block(&mut out, OWNER, 5, b"data");
        let block = &out[6..];
        assert_eq!(block.len(), 4096);
        assert_eq!(block[..4], crc32fast::hash(&block[4..]).to_le_bytes());
        assert_eq!(block[4..8], 5_u32.to_le_bytes());
        assert_eq!(block[8..16], 77_u64.to_le_bytes());
        assert_eq!(block[16..20], *b"data");
        assert!(block[20..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn blocks_come_back_from_scattered_slots() {
        let disk = FakeDisk::new(1);
        Pages::create(&disk, 1).unwrap();
        let pages = open(&disk).unwrap();
        // Leave holes of one slot between other owners.
        let mut others = Vec::new();
        let mut slots = pages.take(1).unwrap();
        for _ in 0..3 {
            others.push(pages.take(1).unwrap());
            slots.extend(pages.take(1).unwrap());
        }
        slots.extend(pages.take(3).unwrap());
        assert_eq!(slots.ranges().len(), 4);
        let count = 7 * SLOT_BLOCKS - 3;
        let bytes = blocks(OWNER, 0, count);
        let (start, rest) = bytes.split_at(20 * BLOCK);
        let mut file = pages.open_file().unwrap();
        file.write(&slots, 0, start).unwrap();
        file.write(&slots, 20, rest).unwrap();

        for (first, wanted) in [(0, count), (0, 1), (15, 2), (16, 1), (40, 60), (count, 0)] {
            let mut next = first;
            let check = |data: &[u8]| {
                assert_eq!(data.len(), BLOCK_DATA);
                assert_eq!(data[..4], next.to_le_bytes());
                next += 1;
            };
            file.read(OWNER, slots.ranges(), first, wanted, check)
                .unwrap();
            assert_eq!(next, first + wanted);
        }
        // This block was never written.
        let result = file.read(OWNER, slots.ranges(), count, 1, |_| panic!());
        assert!(matches!(result, Err(Error::Damaged { .. })));
    }

    #[test]
    fn wrong_blocks_are_noticed() {
        let disk = FakeDisk::new(1);
        Pages::create(&disk, 1).unwrap();
        let pages = open(&disk).unwrap();
        let slots = pages.take(1).unwrap();
        let good = blocks(OWNER, 0, 2);
        let read = |bytes: &[u8]| {
            let mut file = pages.open_file().unwrap();
            file.write(&slots, 0, bytes).unwrap();
            file.read(OWNER, slots.ranges(), 0, 2, |_| ())
        };
        assert!(read(&good).is_ok());
        let start = u64::from(slots.ranges()[0].first) * SLOT as u64;
        let expect_damage = |bytes: &[u8], block: u64| match read(bytes) {
            Err(Error::Damaged { file, position, .. }) => {
                assert_eq!((&*file, position), (PAGES, start + block * BLOCK as u64));
            }
            result => panic!("{result:?}"),
        };
        for at in (0..good.len()).step_by(7) {
            let mut bad = good.clone();
            bad[at] ^= 4;
            expect_damage(&bad, (at / BLOCK) as u64);
        }
        // Undamaged blocks, but in the wrong place or from someone else.
        let swapped = [&good[BLOCK..], &good[..BLOCK]].concat();
        expect_damage(&swapped, 0);
        expect_damage(&blocks(OwnerId(78), 0, 2), 0);
    }

    #[test]
    fn the_file_grows_only_when_it_has_to() {
        let disk = FakeDisk::new(1);
        Pages::create(&disk, 1).unwrap();
        let pages = open(&disk).unwrap();
        let sizes = |pages: &Pages| (pages.slots().total(), pages.slots().free());
        assert_eq!(sizes(&pages), (1, 0));
        let one = pages.take(1).unwrap();
        assert_eq!(sizes(&pages), (3, 1));
        let ten = pages.take(10).unwrap();
        assert_eq!(sizes(&pages), (13, 1));
        drop(one);
        // It is long enough already.
        let two = pages.take(2).unwrap();
        assert_eq!(sizes(&pages), (13, 0));
        let _more = pages.take(1).unwrap();
        assert_eq!(sizes(&pages), (26, 12));
        drop((ten, two));

        // A failure changes nothing, and it can be tried again.
        disk.plan(Fault::Broken(1));
        assert!(pages.take(100).is_err());
        assert_eq!(sizes(&pages), (26, 24));
        disk.plan(Fault::None);
        assert_eq!(pages.take(100).unwrap().count(), 100);
        assert_eq!(sizes(&pages), (126, 124));
        let size = || disk.read(PAGES).len() / SLOT;
        assert_eq!(size(), 126);

        // If there is no room for that much, it takes only what it needs.
        let all = pages.take(124).unwrap();
        disk.set_capacity(disk.used() + 10 * SLOT);
        assert_eq!(pages.take(10).unwrap().count(), 10);
        assert_eq!((sizes(&pages), size()), ((136, 10), 136));
        assert!(pages.take(11).is_err());
        disk.set_capacity(usize::MAX / 2);
        // The same with the store's own limit.
        pages.set_limit(150 * SLOT as u64 + 5);
        assert_eq!(pages.room(), 24);
        assert_eq!(pages.take(24).unwrap().count(), 24);
        let error = pages.take(25).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!((sizes(&pages), size()), ((150, 24), 150));
        drop(all);
    }

    #[test]
    fn free_space_at_the_end_is_given_back() {
        let disk = FakeDisk::new(1);
        Pages::create(&disk, 1).unwrap();
        let pages = open(&disk).unwrap();
        let sizes = |pages: &Pages| (pages.slots().total(), pages.slots().free());
        let low = pages.take(9).unwrap();
        let high = pages.take(90).unwrap();
        assert_eq!(sizes(&pages), (100, 0));
        assert!(!pages.shrink().unwrap());

        // The last slot is in use, so nothing can be cut off.
        let middle = [pages.take(1).unwrap(), pages.take(98).unwrap()];
        let last = pages.take(1).unwrap();
        drop((high, middle));
        assert_eq!(sizes(&pages), (200, 189));
        assert!(!pages.shrink().unwrap());
        drop(last);
        while pages.shrink().unwrap() {}
        // It keeps some free slots, because they are soon needed again.
        assert_eq!(sizes(&pages), (16, 6));
        assert_eq!(disk.read(PAGES).len(), 16 * SLOT);
        assert_eq!(pages.take(6).unwrap().ranges()[0].first, 10);
        assert_eq!(low.count(), 9);

        // If it fails, the slots are still there.
        let more = pages.take(80).unwrap();
        drop(more);
        let before = sizes(&pages);
        disk.plan(Fault::Broken(1));
        assert!(pages.shrink().is_err());
        assert_eq!(sizes(&pages), before);
    }

    #[test]
    fn the_header_is_checked() {
        let disk = FakeDisk::new(1);
        assert!(matches!(open(&disk), Err(Error::Damaged { .. })));
        Pages::create(&disk, 1).unwrap();
        let bytes = disk.read(PAGES);
        assert_eq!(bytes.len(), SLOT);
        assert!(open(&disk).is_ok());
        for bad in [&bytes[..100], &bytes[..0], &[7; SLOT]] {
            disk.overwrite(PAGES, bad);
            assert!(matches!(open(&disk), Err(Error::Damaged { .. })));
        }
        // Half a slot at the end is not used.
        disk.overwrite(PAGES, &[&bytes[..], &[1; 100]].concat());
        assert_eq!(open(&disk).unwrap().slots().total(), 1);
    }
}
