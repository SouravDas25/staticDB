//! Everything of StaticDB that touches files: the disk itself, the page file with its slots, and
//! files that grow by one checked group at a time.
//!
//! It knows nothing about keys or commits. With the feature `testing`, there is also a disk in
//! memory that can fail or lose power at any step. This crate can change at any time.

#![allow(
    missing_docs,
    reason = "only other crates of StaticDB use it, and most names say enough"
)]

mod disk;
mod groups;
mod log;
mod pages;
mod slots;

#[cfg(any(test, feature = "testing"))]
pub use disk::fake;
pub use disk::{
    Disk, DiskFile, Lock, RealDisk, WriteError, create_complete, delete_unfinished, random,
};
pub use groups::{FileHeader, FileKind, GROUP_HEAD, Group, HEADER, Marker, write_group};
pub use log::{Log, LogId, SaveError};
pub use pages::{
    BLOCK, BLOCK_DATA, OwnerId, PAGES, PageFile, Pages, SLOT, SLOT_BLOCKS, position, write_block,
};
pub use slots::{RANGE, SlotMap, SlotRange, Slots, count_slots, read_ranges, write_ranges};
