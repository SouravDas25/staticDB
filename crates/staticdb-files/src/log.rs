//! A file that grows by one group at a time. The WAL and the manifest are made of these.
//!
//! A group is written only after the one before it was flushed, so after a crash only
//! the last group can be incomplete. Anything else that is wrong is damage.

use std::io;
use std::sync::Arc;

use crate::disk::{Disk, DiskFile, WriteError, create_complete, random};
use crate::groups::{
    FileHeader, FileKind, GROUP_HEAD, Group, HEADER, Marker, find_later_group, write_group,
};
use staticdb_types::{Error, Problem};

/// How much memory to keep for writing the next group.
const KEPT_BUFFER: usize = 1 << 20;

/// Why a group was not saved for certain.
#[derive(Debug)]
pub enum SaveError {
    /// It was not saved.
    NotSaved(io::Error),
    /// It may have been saved.
    Unknown(io::Error),
    /// It was not saved, because an earlier flush failed.
    Stopped,
}

/// Which file it is.
#[derive(Debug, Clone)]
pub struct LogId {
    pub name: String,
    pub kind: FileKind,
    pub file_no: u64,
    pub store_no: u32,
}

pub struct Log {
    file: Box<dyn DiskFile>,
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

impl Log {
    /// Makes a new file, with a first group if there is something to write.
    pub fn create(
        disk: &dyn Disk,
        id: &LogId,
        first_group: u64,
        entries: Option<&[u8]>,
    ) -> Result<Self, WriteError> {
        let marker = random(disk).map_err(WriteError::Write)?;
        let header = FileHeader {
            kind: id.kind,
            file_no: id.file_no,
            marker,
            store_no: id.store_no,
        };
        let group = entries.map_or(0, |entries| GROUP_HEAD + entries.len());
        let mut contents = Vec::with_capacity(HEADER + group);
        contents.extend_from_slice(&header.encode());
        if let Some(entries) = entries {
            write_group(&mut contents, marker, first_group, |out| {
                out.extend_from_slice(entries);
            });
        }
        Ok(Self {
            file: create_complete(disk, &id.name, &contents)?,
            marker,
            end: contents.len() as u64,
            next_group: first_group + u64::from(entries.is_some()),
            has_tail: false,
            stopped: false,
            buffer: Vec::new(),
        })
    }

    /// Reads every group back, oldest first, and gets ready to add more. Also gives the
    /// number of bytes at the end that a crash left unfinished.
    ///
    /// `is_last` says that no newer file follows this one. Otherwise it was complete.
    pub fn open(
        disk: &dyn Disk,
        id: &LogId,
        first_group: u64,
        is_last: bool,
        mut apply: impl FnMut(&Group<'_>) -> Result<(), Problem>,
    ) -> Result<(Self, u64), Error> {
        let file = disk.open(&id.name).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Error::damaged(&id.name, 0, "the file is missing"),
            _ => error.into(),
        })?;
        let bytes = file.read_all()?;
        let marker = FileHeader::read(&bytes, id.kind, id.file_no, id.store_no)
            .map_err(|problem| Error::damaged(&id.name, 0, problem))?;

        let mut next_group = first_group;
        let mut end = HEADER;
        let mut last_group = None;
        while end < bytes.len() {
            let damaged = |problem| Error::damaged(&id.name, end as u64, problem);
            let Some(group) = Group::read(&bytes[end..], marker) else {
                if !is_last || find_later_group(&bytes[end..], marker, next_group).is_some() {
                    return Err(damaged("a change is damaged, and newer ones follow it"));
                }
                break;
            };
            if group.number != next_group {
                return Err(damaged("changes are missing or repeated"));
            }
            apply(&group).map_err(damaged)?;
            next_group += 1;
            last_group = Some(end..end + group.size());
            end += group.size();
        }

        // The last group can still be missing from the disk, if the program was killed
        // before the flush or the flush failed. It is about to be used, so make sure
        // that it stays. Writing it again matters: after a failed flush, Linux would
        // not write it by itself. The same goes for the name of a file without groups.
        if is_last {
            if let Some(range) = last_group {
                file.write_all_at(&bytes[range.clone()], range.start as u64)?;
            }
            file.flush()?;
        }
        let ignored_bytes = (bytes.len() - end) as u64;
        let log = Self {
            file,
            marker,
            end: end as u64,
            next_group,
            has_tail: ignored_bytes > 0,
            stopped: false,
            buffer: Vec::new(),
        };
        Ok((log, ignored_bytes))
    }

    /// Saves one group, with one flush. Afterwards it is there completely or not at all.
    pub fn save(&mut self, write: impl FnOnce(&mut Vec<u8>)) -> Result<(), SaveError> {
        self.cut_tail()?;
        self.buffer.clear();
        self.buffer.shrink_to(KEPT_BUFFER);
        write_group(&mut self.buffer, self.marker, self.next_group, write);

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

    /// Cuts off what a crash or a failed write left behind. Otherwise it would later
    /// be in front of a good group or a newer file, and look like damage.
    pub fn cut_tail(&mut self) -> Result<(), SaveError> {
        if self.stopped {
            return Err(SaveError::Stopped);
        }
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

    /// The error for a new file that should have replaced this one.
    pub fn not_replaced(&mut self, error: WriteError) -> SaveError {
        if matches!(error, WriteError::Flush(_)) {
            self.stopped = true;
        }
        SaveError::NotSaved(error.into())
    }

    /// Whether everything is refused until the store is opened again.
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub const fn next_group(&self) -> u64 {
        self.next_group
    }

    pub const fn size(&self) -> u64 {
        self.end
    }
}

impl From<SaveError> for Error {
    fn from(error: SaveError) -> Self {
        match error {
            SaveError::NotSaved(error) => Self::NotSaved {
                store: None,
                error: Arc::new(error),
            },
            SaveError::Unknown(error) => Self::ResultUnknown {
                store: None,
                error: Arc::new(error),
            },
            SaveError::Stopped => Self::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests;
