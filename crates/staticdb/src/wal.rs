//! The write-ahead log. A commit counts as saved once it is flushed here.
//!
//! The WAL is a row of files that hold groups of commits. A group is written only
//! after the one before it was flushed, so after a crash only the last group can be
//! incomplete. Anything else that is wrong is damage.

use std::io;
use std::sync::Arc;

use crate::disk::{Disk, DiskFile};
use crate::error::Error;
use crate::format::{
    Commit, FileHeader, FileKind, Group, HEADER, Marker, find_later_group, write_group,
};
use crate::object::{Changes, CommitNo};
use crate::shard::ShardId;

pub(crate) const FOLDER: &str = "wal";
/// A new file is started once the last one is this long.
pub(crate) const FILE_SIZE: u64 = 64 << 20;
/// How much memory to keep for writing the next group.
const KEPT_BUFFER: usize = 1 << 20;

/// What was found in the WAL when the store was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Recovery {
    /// How many commits were read back.
    pub commits: u64,
    /// How many bytes at the end were ignored, because a crash cut their commit off.
    /// That commit was never confirmed.
    pub ignored_bytes: u64,
}

/// Why a group was not saved for certain.
#[derive(Debug)]
pub(crate) enum SaveError {
    /// It was not saved.
    NotSaved(io::Error),
    /// It may have been saved.
    Unknown(io::Error),
    /// It was not saved, because an earlier flush failed.
    Stopped,
}

pub(crate) struct Wal {
    disk: Arc<dyn Disk>,
    store_no: u32,
    file_size: u64,

    /// The last file. Only this one is written to.
    file: Box<dyn DiskFile>,
    file_no: u64,
    marker: Marker,
    /// Where the next group goes.
    end: u64,
    next_group: u64,

    /// There are bytes after `end` that have to be cut off before writing.
    has_tail: bool,
    /// A flush failed, so nobody knows what is on the disk.
    stopped: bool,
    buffer: Vec<u8>,
}

impl Wal {
    /// Makes the first file. Does nothing if an earlier attempt already did.
    pub fn create(disk: &dyn Disk, store_no: u32) -> Result<(), Error> {
        disk.create_folder(FOLDER)?;
        for (_, name) in file_names(disk)? {
            if disk.open(&name)?.size()? > HEADER as u64 {
                let problem = "there are commits, but the STORE file is missing";
                return Err(Error::damaged(&name, HEADER, problem));
            }
        }
        match new_file(disk, store_no, 1) {
            Ok(_) => Ok(()),
            Err(NewFileError::Write(error) | NewFileError::Flush(error)) => Err(error.into()),
        }
    }

    /// Reads every commit back, oldest first, and gets ready to add more.
    pub fn open(
        disk: Arc<dyn Disk>,
        store_no: u32,
        file_size: u64,
        mut apply: impl FnMut(Commit) -> Result<(), &'static str>,
    ) -> Result<(Self, Recovery), Error> {
        // A killed program can leave names that are visible but not yet safe.
        disk.flush_names(FOLDER)?;

        let files = file_names(&*disk)?;
        for (at, (number, _)) in (1..).zip(&files) {
            if at != *number {
                return Err(Error::damaged(&file_name(at), 0, "the file is missing"));
            }
        }
        let Some((last_no, _)) = files.last() else {
            return Err(Error::damaged(&file_name(1), 0, "the file is missing"));
        };

        let mut recovery = Recovery::default();
        let mut next_group = 1;
        let mut last_file = None;
        for (file_no, name) in &files {
            let file = disk.open(name)?;
            let bytes = file.read_all()?;
            let marker = FileHeader::read(&bytes, FileKind::Wal, *file_no, store_no)
                .map_err(|problem| Error::damaged(name, 0, problem))?;

            let mut end = HEADER;
            let mut last_group = None;
            while end < bytes.len() {
                let Some(group) = Group::read(&bytes[end..], marker) else {
                    if file_no != last_no
                        || find_later_group(&bytes[end..], marker, next_group).is_some()
                    {
                        let problem = "a commit is damaged, and newer ones follow it";
                        return Err(Error::damaged(name, end, problem));
                    }
                    break;
                };
                if group.number != next_group {
                    return Err(Error::damaged(name, end, "commits are missing or repeated"));
                }
                let damaged = |problem| Error::damaged(name, end, problem);
                for commit in group.commits().map_err(damaged)? {
                    apply(commit).map_err(damaged)?;
                    recovery.commits += 1;
                }
                next_group += 1;
                last_group = Some(end..end + group.size());
                end += group.size();
            }

            // The last group can still be missing from the disk, if the program was
            // killed before the flush or the flush failed. It is about to be shown to
            // readers, so make sure that it stays. Writing it again matters: after a
            // failed flush, Linux would not write it by itself.
            if let Some(range) = last_group
                && file_no == last_no
            {
                file.write_all_at(&bytes[range.clone()], range.start as u64)?;
                file.flush()?;
            }
            recovery.ignored_bytes = (bytes.len() - end) as u64;
            last_file = Some((file, *file_no, marker, end as u64));
        }

        let (file, file_no, marker, end) = last_file.expect("there is at least one file");
        let wal = Self {
            disk,
            store_no,
            file_size,
            file,
            file_no,
            marker,
            end,
            next_group,
            has_tail: recovery.ignored_bytes > 0,
            stopped: false,
            buffer: Vec::new(),
        };
        Ok((wal, recovery))
    }

    /// Saves these commits as one group, with one flush. Afterwards either all of
    /// them are saved or none.
    pub fn save<'a>(
        &mut self,
        commits: impl IntoIterator<Item = (ShardId, CommitNo, &'a Changes)>,
    ) -> Result<(), SaveError> {
        if self.stopped {
            return Err(SaveError::Stopped);
        }
        self.cut_tail()?;
        if self.end >= self.file_size {
            self.start_file()?;
        }

        self.buffer.clear();
        self.buffer.shrink_to(KEPT_BUFFER);
        write_group(&mut self.buffer, self.marker, self.next_group, commits);

        if let Err(error) = self.file.write_all_at(&self.buffer, self.end) {
            // Part of the group, or even all of it, may be in the file. It has to be
            // gone for certain before the caller is told that it was not saved.
            self.has_tail = true;
            return Err(match self.cut_tail() {
                Ok(()) => SaveError::NotSaved(error),
                Err(_) => {
                    self.stopped = true;
                    SaveError::Unknown(error)
                }
            });
        }
        if let Err(error) = self.file.flush() {
            self.stopped = true;
            return Err(SaveError::Unknown(error));
        }
        self.end += self.buffer.len() as u64;
        self.next_group += 1;
        Ok(())
    }

    /// Whether [`Wal::save`] refuses everything until the store is opened again.
    #[cfg(test)]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Cuts off what a crash or a failed write left behind. Otherwise it would later
    /// be in front of a good group, and look like damage.
    fn cut_tail(&mut self) -> Result<(), SaveError> {
        if self.has_tail {
            self.file.set_size(self.end).map_err(SaveError::NotSaved)?;
            self.file.flush().map_err(|error| {
                self.stopped = true;
                SaveError::NotSaved(error)
            })?;
            self.has_tail = false;
        }
        Ok(())
    }

    fn start_file(&mut self) -> Result<(), SaveError> {
        let file_no = self.file_no + 1;
        let (file, marker) =
            new_file(&*self.disk, self.store_no, file_no).map_err(|error| match error {
                NewFileError::Write(error) => SaveError::NotSaved(error),
                NewFileError::Flush(error) => {
                    self.stopped = true;
                    SaveError::NotSaved(error)
                }
            })?;
        self.file = file;
        self.file_no = file_no;
        self.marker = marker;
        self.end = HEADER as u64;
        Ok(())
    }
}

enum NewFileError {
    Write(io::Error),
    Flush(io::Error),
}

/// Makes a file that holds only a header. It gets its name once it is complete.
fn new_file(
    disk: &dyn Disk,
    store_no: u32,
    file_no: u64,
) -> Result<(Box<dyn DiskFile>, Marker), NewFileError> {
    let mut marker = Marker::default();
    getrandom::fill(&mut marker)
        .map_err(|error| NewFileError::Write(io::Error::other(error.to_string())))?;
    let header = FileHeader {
        kind: FileKind::Wal,
        file_no,
        marker,
        store_no,
    };
    let name = file_name(file_no);
    let temporary = format!("{name}.tmp");
    let file = disk.create(&temporary).map_err(NewFileError::Write)?;
    file.write_all_at(&header.encode(), 0)
        .map_err(NewFileError::Write)?;
    file.flush().map_err(NewFileError::Flush)?;
    disk.rename(&temporary, &name)
        .map_err(NewFileError::Write)?;
    disk.flush_names(FOLDER).map_err(NewFileError::Flush)?;
    Ok((file, marker))
}

fn file_name(file_no: u64) -> String {
    format!("{FOLDER}/{file_no:06}.wal")
}

/// The numbers and names of the WAL files, oldest first.
fn file_names(disk: &dyn Disk) -> io::Result<Vec<(u64, String)>> {
    let mut files: Vec<_> = disk
        .list(FOLDER)?
        .iter()
        .filter_map(|name| name.strip_suffix(".wal")?.parse().ok())
        .map(|file_no| (file_no, file_name(file_no)))
        .collect();
    files.sort_unstable();
    Ok(files)
}
