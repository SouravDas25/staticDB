//! The write-ahead log. A commit counts as saved once it is flushed here.
//!
//! The WAL is a row of files. Each one holds the commits of one memory table. Once that
//! table is saved as a sorted table, the file is deleted.

use std::io;
use std::sync::Arc;

use crate::disk::Disk;
use crate::error::Error;
use crate::format::{Entry, FileKind, HEADER, write_commits, write_settled};
use crate::joint::{JointHead, Settled};
use crate::log::{Log, LogId, SaveError};
use crate::object::{Changes, CommitNo};

pub(crate) const FOLDER: &str = "wal";
const FIRST_FILE: u64 = 1;

/// What was found in the write-ahead log when the store was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Recovery {
    /// How many commits were read back. Older ones are already in sorted tables.
    pub commits: u64,
    /// How many bytes at the end were ignored, because a crash cut their commit off.
    /// That commit was never confirmed.
    pub ignored_bytes: u64,
}

/// The start of a WAL file, and of the first group in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WalStart {
    pub file_no: u64,
    pub group_no: u64,
}

impl WalStart {
    pub const FIRST: Self = Self {
        file_no: FIRST_FILE,
        group_no: 1,
    };
}

/// What reading the WAL gives, in order.
pub(crate) enum Replay {
    /// Everything before this is in earlier files. Also gives the size of the file before
    /// this one, if that was read too.
    File(WalStart, u64),
    Entry(Entry),
}

pub(crate) struct Wal {
    disk: Arc<dyn Disk>,
    store_no: u32,
    /// The last file. Only this one is written to.
    log: Log,
    file_no: u64,
}

impl Wal {
    /// Checks that there are no commits yet, so that a new store can be made here.
    pub fn check_unused(disk: &dyn Disk) -> Result<(), Error> {
        disk.create_folder(FOLDER)?;
        for file_no in file_numbers(disk)? {
            let name = file_name(file_no);
            if file_no != FIRST_FILE || disk.open(&name)?.size()? > HEADER as u64 {
                let problem = "there are commits, but the STORE file is missing";
                return Err(Error::damaged(&name, 0, problem));
            }
        }
        Ok(())
    }

    /// Makes the first file.
    pub fn create(disk: &dyn Disk, store_no: u32) -> io::Result<()> {
        let start = WalStart::FIRST;
        Log::create(disk, &id(start.file_no, store_no), start.group_no, None)?;
        Ok(())
    }

    /// Reads every commit back from `start` on, oldest first, and gets ready to add more.
    pub fn open(
        disk: Arc<dyn Disk>,
        store_no: u32,
        start: WalStart,
        mut apply: impl FnMut(Replay) -> Result<(), &'static str>,
    ) -> Result<(Self, Recovery), Error> {
        // A killed program can leave names that are visible but not yet safe.
        disk.flush_names(FOLDER)?;

        let last_no = file_numbers(&*disk)?.last().copied().unwrap_or_default();
        let last_no = last_no.max(start.file_no);
        let mut recovery = Recovery::default();
        let mut group_no = start.group_no;
        let mut last: Option<Log> = None;
        for file_no in start.file_no..=last_no {
            let start = WalStart { file_no, group_no };
            let id = id(file_no, store_no);
            let before = last.as_ref().map_or(0, Log::size);
            apply(Replay::File(start, before))
                .map_err(|problem| Error::damaged(&id.name, 0, problem))?;
            let is_last = file_no == last_no;
            let (log, ignored_bytes) = Log::open(&*disk, &id, group_no, is_last, |group| {
                for entry in group.entries()? {
                    recovery.commits += u64::from(matches!(entry, Entry::Commit(_)));
                    apply(Replay::Entry(entry))?;
                }
                Ok(())
            })?;
            group_no = log.next_group();
            recovery.ignored_bytes = ignored_bytes;
            last = Some(log);
        }
        let wal = Self {
            disk,
            store_no,
            log: last.expect("there is at least one file"),
            file_no: last_no,
        };
        Ok((wal, recovery))
    }

    /// Saves these commits as one group, with one flush, together with what is known about
    /// joint commits from before. Afterwards either all of it is saved or nothing.
    pub fn save<'a>(
        &mut self,
        settled: Option<&Settled>,
        commits: impl IntoIterator<Item = (CommitNo, Option<&'a JointHead>, &'a Changes)>,
    ) -> Result<(), SaveError> {
        self.log.save(|out| {
            if let Some(settled) = settled {
                write_settled(out, settled);
            }
            write_commits(out, commits);
        })
    }

    /// Starts a new file for everything that is saved from now on.
    pub fn start_file(&mut self) -> Result<WalStart, SaveError> {
        self.log.cut_tail()?;
        let start = WalStart {
            file_no: self.file_no + 1,
            group_no: self.log.next_group(),
        };
        let id = id(start.file_no, self.store_no);
        self.log = Log::create(&*self.disk, &id, start.group_no, None)
            .map_err(|error| self.log.not_replaced(error))?;
        self.file_no = start.file_no;
        Ok(start)
    }

    /// The number of the file that is written to.
    pub const fn file_no(&self) -> u64 {
        self.file_no
    }

    /// The size of the file that is written to.
    pub const fn size(&self) -> u64 {
        self.log.size()
    }

    /// Whether [`Wal::save`] refuses everything until the store is opened again.
    pub const fn is_stopped(&self) -> bool {
        self.log.is_stopped()
    }
}

/// Deletes the files that come before this one.
pub(crate) fn delete_before(disk: &dyn Disk, first: WalStart) -> io::Result<()> {
    for file_no in file_numbers(disk)? {
        if file_no < first.file_no {
            disk.remove(&file_name(file_no))?;
        }
    }
    Ok(())
}

fn id(file_no: u64, store_no: u32) -> LogId {
    LogId {
        name: file_name(file_no),
        kind: FileKind::Wal,
        file_no,
        store_no,
    }
}

fn file_name(file_no: u64) -> String {
    format!("{FOLDER}/{file_no:06}.wal")
}

fn file_number(name: &str) -> Option<u64> {
    name.strip_suffix(".wal")?.parse().ok()
}

/// The numbers of the WAL files, oldest first.
fn file_numbers(disk: &dyn Disk) -> io::Result<Vec<u64>> {
    let names = disk.list(FOLDER)?;
    let mut numbers: Vec<_> = names.iter().filter_map(|name| file_number(name)).collect();
    numbers.sort_unstable();
    Ok(numbers)
}
