//! How a database is opened.

use std::path::PathBuf;
use std::time::Duration;

/// A folder for a part of the database. Several of them are only useful on different SSDs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Folder {
    /// Where it is. It is made if it does not exist.
    pub path: PathBuf,
    /// How many bytes the store in it may take, at least 4 GiB. It covers everything that the
    /// store writes. Without a limit, it is 80% of the disk. New values are refused some
    /// way before the limit is reached, usually at 90% of it.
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

/// How a database is opened.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    /// The largest value that is accepted, 1 GiB by default. Larger ones that are there
    /// already can still be read.
    pub largest_value: u64,
    /// How much memory all uploads, and all downloads of large values, can take together,
    /// 256 MiB by default. Each one takes half a MiB. If there is too little, new ones wait.
    pub stream_memory: usize,
    /// How much memory each folder can take to keep objects that are saved already, so that reading
    /// them again does not need the disk. It is 256 MiB by default. The ones that are not read go
    /// first. It covers objects of up to 256 KiB with their keys, and about 170 bytes more for each.
    /// With 0, none are kept. The newest changes are always in memory and do not count. They take
    /// up to about 256 MiB more for each folder.
    pub cache_memory: usize,
    /// Open the database although some of its folders are missing. Everything that only they
    /// could tell gives [`Error::Unavailable`](crate::Error::Unavailable).
    pub without_missing: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            largest_value: 1 << 30,
            stream_memory: 256 << 20,
            cache_memory: staticdb_disk::Settings::NORMAL.cache,
            without_missing: false,
        }
    }
}

/// What tests make small.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    pub disk: staticdb_disk::Settings,
    pub moving: Pace,
}

impl Settings {
    pub const NORMAL: Self = Self {
        disk: staticdb_disk::Settings::NORMAL,
        moving: Pace::NORMAL,
    };
}

/// How data moves between stores.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pace {
    /// About how many bytes one step moves, without large values. Meanwhile, commits to these
    /// keys wait.
    pub step: u64,
    /// One step takes no more large values once it has this many bytes of them.
    pub large_step: u64,
    /// How often the mover looks whether something has to move.
    pub check: Duration,
}

impl Pace {
    pub const NORMAL: Self = Self {
        step: 64 << 20,
        large_step: 1 << 30,
        check: Duration::from_secs(5),
    };
}
