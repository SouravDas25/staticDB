//! How a database is opened.

use std::path::PathBuf;

use crate::placement::{ByRoom, Placement};

/// A folder for a part of the database. Several of them are only useful on different volumes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Folder {
    /// Where it is. It is made if it does not exist.
    pub path: PathBuf,
    /// How many bytes the store in it may take, at least 4 GB. It covers everything that the
    /// store writes. Without a limit, it is 80% of the disk. New values are refused some
    /// way before the limit is reached, usually at 90% of it.
    ///
    /// When the database is made, each folder gets a share of the data that fits its limit. That
    /// share stays the same, also if the limit is another one later.
    pub limit: Option<u64>,
}

impl Folder {
    /// A folder that may take 80% of its disk.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            limit: None,
        }
    }

    /// A folder that may take this many bytes.
    pub fn with_limit(path: impl Into<PathBuf>, limit: u64) -> Self {
        Self {
            path: path.into(),
            limit: Some(limit),
        }
    }
}

/// How a database is opened. All sizes are numbers of bytes, and 1 GB is 1,024 MB.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    /// The largest value that is accepted, 1 GB by default. Larger ones that are there
    /// already can still be read.
    pub largest_value: u64,
    /// How much memory the buffers for all uploads and all downloads of large values can take
    /// together, 256 MB by default. Each of them uses two buffers. If too few are free, new ones
    /// wait until others have ended.
    ///
    /// There are always at least two buffers, even if they take more than this. A buffer is made
    /// when it is needed for the first time, and is kept until the database is closed. A task that
    /// uploads what it downloads at the same time needs four. If all buffers belong to such tasks
    /// that have only two yet, they wait for each other for ever.
    pub stream_memory: usize,
    /// How large each of these buffers is, 255 KB by default. That is also how much is read or
    /// written at once. It is rounded down to a multiple of 4,080 bytes. If it is less than
    /// 255 KB, it counts as 255 KB, and if it is more than half of
    /// [`stream_memory`](Self::stream_memory), as that half.
    pub stream_buffer: usize,
    /// How much memory each folder can take to keep objects that are saved already, so that reading
    /// them again does not need the disk. It is 256 MB by default. The ones that are not read go
    /// first. It covers objects of up to 256 KB with their keys, and about 170 bytes more for each.
    /// With 0, none are kept. The newest changes are always in memory and do not count. They take
    /// up to about 256 MB more for each folder.
    pub cache_memory: usize,
    /// Open the database although some of its folders are missing. Everything that only they
    /// could tell gives [`Error::Unavailable`](crate::Error::Unavailable). Until all of them are
    /// back, no collection can be created or deleted. If one was being deleted when the program
    /// ended, it can only be read until then.
    pub without_missing: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            largest_value: 1 << 30,
            stream_memory: 256 << 20,
            stream_buffer: staticdb_disk::Settings::NORMAL.most_small,
            cache_memory: staticdb_disk::Settings::NORMAL.cache,
            without_missing: false,
        }
    }
}

/// What tests make small.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    pub disk: staticdb_disk::Settings,
    pub placement: &'static dyn Placement,
}

impl Settings {
    pub const NORMAL: Self = Self {
        disk: staticdb_disk::Settings::NORMAL,
        placement: &ByRoom,
    };
}
