//! Everything of StaticDB that touches files: the disk itself, the page file, and files that grow
//! by one checked group at a time.
//!
//! It knows nothing about keys or commits. How the page file is divided cannot be seen from
//! outside, only places in it. With the feature `testing`, there is also a disk in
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
    Disk, DiskFile, Lock, RealDisk, Stopped, WriteError, create_complete, delete_unfinished,
    is_stopped, random, stopped,
};
pub use groups::{FileHeader, FileKind, GROUP_HEAD, Group, HEADER, Marker, write_group};
pub use log::{Log, LogId, SaveError};
#[cfg(any(test, feature = "testing"))]
pub use pages::testing;
pub use pages::{
    Flushed, OwnerId, PAGES, PIECE, PageFile, Pages, Place, PlaceInfo, Room, Unflushed, Writing,
    room_for,
};
