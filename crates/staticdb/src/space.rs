//! How much space a store may take, and when it counts as full.
//!
//! The limit covers everything the store writes. Values are refused some way before it is
//! reached: deletes have to be written down as well, and merging needs room for new tables
//! before it can free the old ones.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::Error;

/// Sizes that tests make small.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reserve {
    /// Kept free for the WAL and the manifest. A thousandth of the limit is added, because
    /// the manifest lists every large value.
    pub logs: u64,
    /// Kept free for merging, and for saving memory tables, when the store is full.
    pub merging: u64,
    /// No store can have a lower limit.
    pub smallest_limit: u64,
}

impl Reserve {
    pub const NORMAL: Self = Self {
        logs: 512 << 20,
        merging: 1 << 30,
        smallest_limit: 4 << 30,
    };
}

/// How full a store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fill {
    /// There is enough room.
    Normal,
    /// It is time to make room, or to use another SSD.
    Warning,
    /// New values are refused. Reading and deleting still work.
    Full,
}

#[derive(Debug)]
pub(crate) struct Space {
    reserve: Reserve,
    limit: AtomicU64,
    /// What the store has now and what is free on the disk, together. Other programs can
    /// use the disk too.
    on_disk: AtomicU64,
    /// The sizes of all WAL files, and of the manifest.
    wal: AtomicU64,
    manifest: AtomicU64,
    /// How many bytes someone was refused since the last time that free space was looked for.
    wanted: AtomicU64,
}

impl Space {
    /// Fails if the limit is too low.
    pub fn new(limit: u64, reserve: Reserve) -> Result<Self, Error> {
        let space = Self {
            reserve,
            limit: AtomicU64::new(0),
            on_disk: AtomicU64::new(u64::MAX),
            wal: AtomicU64::new(0),
            manifest: AtomicU64::new(0),
            wanted: AtomicU64::new(0),
        };
        space.set_limit(limit)?;
        Ok(space)
    }

    pub fn limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    pub fn set_limit(&self, limit: u64) -> Result<(), Error> {
        if limit < self.reserve.smallest_limit {
            return Err(Error::Invalid("a store needs a limit of at least 4 GiB"));
        }
        self.limit.store(limit, Ordering::Relaxed);
        Ok(())
    }

    /// Notes how much is free on the disk, now that the page file has this size.
    pub fn set_free(&self, pages: u64, free: u64) {
        let on_disk = pages.saturating_add(self.logs()).saturating_add(free);
        self.on_disk.store(on_disk, Ordering::Relaxed);
    }

    /// The size of the WAL and the manifest together.
    pub fn logs(&self) -> u64 {
        self.wal.load(Ordering::Relaxed) + self.manifest.load(Ordering::Relaxed)
    }

    pub fn wal_grew(&self, bytes: u64) {
        self.wal.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn wal_shrank(&self, bytes: u64) {
        self.wal.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub fn set_manifest(&self, bytes: u64) {
        self.manifest.store(bytes, Ordering::Relaxed);
    }

    fn reserved_for_logs(&self) -> u64 {
        self.reserve.logs + self.limit() / 1000
    }

    /// The most that the page file may take.
    pub fn most_pages(&self) -> u64 {
        self.limit().saturating_sub(self.reserved_for_logs())
    }

    /// The same after the limit was lowered, if this much of the file is in use. Without some
    /// room, not even deletes could be saved.
    pub fn most_pages_after_lowering(&self, used: u64) -> u64 {
        self.most_pages().max(used + self.reserve.merging)
    }

    /// Whether the limit must have been lowered since this much was written. Otherwise, less
    /// of what is kept free for merging would be in use.
    pub fn was_lowered(&self, used: u64) -> bool {
        used > self.most_pages().saturating_sub(self.reserve.merging / 4)
    }

    /// Notes that something of this size did not fit.
    pub fn want(&self, bytes: u64) {
        self.wanted.fetch_max(bytes, Ordering::Relaxed);
    }

    /// See [`Space::want`]. It is 0 if nothing was refused.
    pub fn wanted(&self) -> u64 {
        self.wanted.load(Ordering::Relaxed)
    }

    /// There is nothing left that could be freed for this. If something larger was refused
    /// since, it stays.
    pub fn give_up(&self, wanted: u64) {
        let order = Ordering::Relaxed;
        let _ = self.wanted.compare_exchange(wanted, 0, order, order);
    }

    /// Whether the store is full, or has too little room for what was refused last.
    pub fn is_tight(&self, used: u64) -> bool {
        self.free(used) < self.wanted().max(1)
    }

    /// From how many bytes on the store is full: 90% of the limit, or less if that would
    /// not leave enough for the logs and for merging.
    fn full(&self) -> u64 {
        let limit = self.limit();
        let on_disk = self.on_disk.load(Ordering::Relaxed);
        let reserve = self.reserved_for_logs() + self.reserve.merging;
        let left = limit.min(on_disk).saturating_sub(reserve);
        left.min(limit / 10 * 9)
    }

    /// How much more can be written when this much is used.
    pub fn free(&self, used: u64) -> u64 {
        self.full().saturating_sub(used)
    }

    pub fn fill(&self, used: u64) -> Fill {
        let full = self.full();
        match used {
            _ if used >= full => Fill::Full,
            // 80% of the limit, if the store is full at 90%.
            _ if used >= full / 9 * 8 => Fill::Warning,
            _ => Fill::Normal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn a_large_store_is_full_at_90_percent() {
        let space = Space::new(100 * GIB, Reserve::NORMAL).unwrap();
        let fill = |percent| space.fill(GIB * percent);
        assert_eq!([fill(0), fill(79)], [Fill::Normal; 2]);
        assert_eq!([fill(81), fill(89)], [Fill::Warning; 2]);
        assert_eq!([fill(91), fill(200)], [Fill::Full; 2]);
        assert!((GIB - 100..=GIB).contains(&space.free(89 * GIB)));
        assert_eq!(space.free(91 * GIB), 0);
        let most = space.most_pages();
        assert!(most > 99 * GIB && most < 100 * GIB);

        space.set_limit(50 * GIB).unwrap();
        assert!(space.set_limit(4 * GIB - 1).is_err());
        assert_eq!(space.fill(46 * GIB), Fill::Full);
        // Now more is in use than the limit allows. Merging can still go on.
        assert!(space.was_lowered(90 * GIB) && !space.was_lowered(48 * GIB));
        assert_eq!(space.most_pages_after_lowering(90 * GIB), 91 * GIB);
        assert_eq!(
            space.most_pages_after_lowering(48 * GIB),
            space.most_pages()
        );
    }

    #[test]
    fn a_small_store_keeps_enough_for_merging() {
        let space = Space::new(4 * GIB, Reserve::NORMAL).unwrap();
        assert_eq!(space.fill(5 * GIB / 2), Fill::Full);
        assert_eq!(space.fill(2 * GIB), Fill::Normal);
        let left = space.most_pages() - 5 * GIB / 2;
        assert!((GIB - (10 << 20)..=GIB).contains(&left), "{left}");
    }

    #[test]
    fn what_was_refused_is_remembered() {
        let space = Space::new(100 * GIB, Reserve::NORMAL).unwrap();
        assert!(!space.is_tight(89 * GIB));
        space.want(2 * GIB);
        space.want(GIB);
        assert!(space.is_tight(89 * GIB) && !space.is_tight(87 * GIB));
        space.give_up(GIB);
        assert_eq!(space.wanted(), 2 * GIB);
        space.give_up(2 * GIB);
        assert!(!space.is_tight(89 * GIB) && space.is_tight(90 * GIB));
    }

    #[test]
    fn other_programs_can_fill_the_disk() {
        let space = Space::new(100 * GIB, Reserve::NORMAL).unwrap();
        space.set_free(30 * GIB, 60 * GIB);
        assert_eq!(space.fill(30 * GIB), Fill::Normal);
        // Free slots in the page file still count as room.
        space.set_free(30 * GIB, 0);
        assert_eq!(space.fill(20 * GIB), Fill::Normal);
        assert_eq!(space.fill(29 * GIB), Fill::Full);
    }
}
