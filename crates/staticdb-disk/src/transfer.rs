//! Moves keys from one store to another.
//!
//! Their data is copied to the new store as a finished sorted table. There are two ways to go on:
//!
//! - A joint commit hands a range over, all or nothing. Until then, nothing refers to the copy. The
//!   objects get new versions.
//! - Whole partitions move with one note after another, which each store saves alone. See
//!   [`crate::handover`]. The objects keep their versions.
//!
//! So every key has exactly one owner at every moment, also after a crash.

use std::collections::HashMap;
use std::io;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::changes::Changes;
use crate::clearing::Clearing;
use crate::handover::{Copied, Handover, Taken};
use crate::store::Shared;
use crate::stored::{Pointer, Stored};
use crate::table::{Entry, Table};
use crate::worker::Store;
use staticdb_files::{OwnerId, PageFile, Place, Unflushed};
use staticdb_types::{
    ClearingNo, CommitNo, Error, HashRange, HashedKey, KeyHash, KeyId, Moving, Partition, Ranges,
};

/// Copies of large values that are on the new disk already.
type Copies = HashMap<(KeyId, OwnerId), (Unflushed, OwnerId)>;

/// The objects that were copied: a table, unless there are none, and the large values.
struct Objects {
    table: Option<Arc<Table>>,
    large: Vec<(KeyId, KeyHash, Arc<Place>)>,
    /// Up to which number nothing unneeded is among them.
    cleared: ClearingNo,
}

/// Which versions the copied objects have.
#[derive(Clone, Copy)]
enum Versions {
    /// All of them get this one.
    Same(CommitNo),
    /// They keep their own ones, and none can be higher than this.
    UpTo(CommitNo),
}

/// Copies keys from one store to another.
pub struct Transfer {
    old: Arc<Shared>,
    new: Arc<Shared>,
    old_file: PageFile,
    new_file: PageFile,
    copies: Copies,
    most_small: usize,
    /// For copying large values. It is not from the pool for streams. While a range is closed for
    /// writes, nobody should have to wait until a slow client gives a buffer back.
    buffer: Vec<u8>,
}

impl Transfer {
    pub fn between(old: &Store, new: &Store) -> io::Result<Self> {
        Self::new(old.shared(), new.shared())
    }

    pub fn new(old: &Arc<Shared>, new: &Arc<Shared>) -> io::Result<Self> {
        let most_small = old.most_small();
        Ok(Self {
            old: Arc::clone(old),
            new: Arc::clone(new),
            old_file: old.open_file()?,
            new_file: new.open_file()?,
            copies: Copies::new(),
            most_small,
            buffer: Vec::with_capacity(most_small),
        })
    }

    /// Decides how much can move at once, and copies the large values in it. These are the first
    /// partitions of the range that have about this many bytes of small or of large values. There
    /// is always at least one, and always all of it, however large it is. The range has to start
    /// where a partition does. Everything can still change meanwhile. Gives the part of the range
    /// that can move, and how many bytes it has.
    pub fn prepare(
        &mut self,
        mut range: HashRange,
        most_small: u64,
        most_large: u64,
    ) -> Result<(HashRange, u64), Error> {
        let mut large = Vec::new();
        let (mut small_bytes, mut large_bytes) = (0, 0);
        let mut last = None;
        let hasher = self.old.hasher().clone();
        let clearing = self.clearing();
        let next = self.old.scan(range, &mut self.old_file, |key, entry| {
            if !clearing.is_needed(key.key) {
                return Ok(ControlFlow::Continue(()));
            }
            // All of a partition has to move together.
            let partition = Partition::of(key.hash);
            let is_enough = small_bytes >= most_small || large_bytes >= most_large;
            if is_enough && last.is_some_and(|last| last != partition) {
                return Ok(ControlFlow::Break(()));
            }
            last = Some(partition);
            small_bytes += (key.key.len() + entry.bytes.len()) as u64;
            if let Some(pointer) = pointer(entry) {
                large_bytes += pointer.size;
                large.push((hasher.id(key.key), pointer.owner));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if let Some(next) = next {
            // The partition of this key is the first one that stays.
            range.last = KeyHash(Partition::of(next).range().first.0 - 1);
        }
        for (key, owner) in large {
            // It may have been replaced since.
            if let Some(value) = self.old.large_value(key, owner) {
                let copy = self.copy_large(&value)?;
                self.copies.insert((key, owner), copy);
            }
        }
        Ok((range, small_bytes + large_bytes))
    }

    /// Copies the large values in these partitions, while everything can still change. Gives how
    /// many bytes the partitions have.
    pub fn prepare_partitions(
        &mut self,
        partitions: impl IntoIterator<Item = Partition>,
    ) -> Result<u64, Error> {
        let mut bytes = 0;
        for range in partitions.into_iter().collect::<Ranges>().iter() {
            bytes += self.prepare(range, u64::MAX, u64::MAX)?.1;
        }
        Ok(bytes)
    }

    /// What is needed by now. The numbers mean the same on both disks, so the higher one also covers
    /// everything that the other one knows.
    fn clearing(&self) -> Arc<Clearing> {
        let both = [self.old.clearing(), self.new.clearing()];
        let last = both.into_iter().max_by_key(|clearing| clearing.number);
        last.expect("there are two")
    }

    fn copy_large(&mut self, value: &Place) -> Result<(Unflushed, OwnerId), Error> {
        let mut writing = self.new.start_upload(Some(value.size()))?;
        let mut done = 0;
        while done < value.size() {
            self.buffer.clear();
            self.old_file
                .read_into(value, done, self.most_small, &mut self.buffer)?;
            self.new
                .write_upload(&mut writing, &mut self.new_file, &self.buffer)?;
            done += self.buffer.len() as u64;
        }
        let owner = writing.owner();
        Ok((writing.finish(), owner))
    }

    /// Writes everything in this range to the new store. From before this until the end,
    /// nobody may change anything in it.
    ///
    /// Gives what the old and the new store have to save as their parts of one joint commit.
    /// That hands the range over. Until then, the copy is not used.
    pub fn copy(mut self, range: HashRange) -> Result<[Changes; 2], Error> {
        let taken = self.take(range)?;
        Ok([
            Changes::handing_over(Handover::Give(range))?,
            Changes::handing_over(Handover::Take(Arc::new(taken)))?,
        ])
    }

    fn take(&mut self, range: HashRange) -> Result<Taken, Error> {
        // These objects are older than anything that the new store will ever have for their
        // keys. The number only has to be one that its readers can see.
        let commit_no = self.new.last_commit();
        let ranges = [range].into_iter().collect();
        let objects = self.copy_objects(&ranges, Versions::Same(commit_no))?;
        Ok(Taken {
            range,
            table: objects.table,
            large: objects.large,
            cleared: objects.cleared,
        })
    }

    /// Writes everything in these partitions to the new store, after the old one has closed them.
    /// Every object keeps its version. The new store does not know about the copy until it has
    /// saved it.
    pub fn copy_closed(mut self, moving: &Moving) -> Result<Copied, Error> {
        if moving.from != self.old.store_no() {
            return Err(Error::Invalid("another store has closed these partitions"));
        }
        let versions = Versions::UpTo(moving.last_commit);
        let objects = self.copy_objects(&moving.ranges, versions)?;
        Ok(Copied {
            moving: moving.clone(),
            table: objects.table,
            large: objects.large,
            cleared: objects.cleared,
        })
    }

    /// Copies all objects in these ranges that are still needed.
    fn copy_objects(&mut self, ranges: &Ranges, versions: Versions) -> Result<Objects, Error> {
        let (old, new) = (Arc::clone(&self.old), Arc::clone(&self.new));
        let hasher = old.hasher();
        let clearing = self.clearing();
        let questions = clearing.ask(ClearingNo(0));
        let lowest = match versions {
            Versions::Same(commit_no) => commit_no,
            // The lowest one in these ranges is only known at the end.
            Versions::UpTo(_) => CommitNo(0),
        };
        let mut builder = None;
        let mut large = Vec::new();
        let mut scan_file = old.open_file()?;
        let mut copy = |key: &HashedKey<'_>, commit_no: CommitNo, entry: &Entry<'_>| {
            if !questions.is_needed(key.key) {
                return Ok(ControlFlow::Continue(()));
            }
            if questions.has_failed() {
                // The new store would not take the copy, because it could not be sure about it.
                let problem = "nobody can tell which of the objects are still needed";
                return Err(Error::Invalid(problem));
            }
            let commit_no = match versions {
                Versions::Same(commit_no) => commit_no,
                Versions::UpTo(last) if commit_no <= last => commit_no,
                Versions::UpTo(_) => {
                    let problem = "the partitions have changed since they were closed";
                    return Err(Error::Invalid(problem));
                }
            };
            let mut place = [0; _];
            let stored;
            let mut entry = *entry;
            if let Some(pointer) = pointer(&entry) {
                let id = hasher.id(key.key);
                let copy = match self.copies.remove(&(id, pointer.owner)) {
                    Some(copy) => copy,
                    // It is a new one, or the one from before was gone too soon.
                    None => match old.large_value(id, pointer.owner) {
                        Some(value) => self.copy_large(&value)?,
                        // Meanwhile it is not needed any more, and its value is gone already.
                        None if !old.clearing().is_needed(key.key) => {
                            return Ok(ControlFlow::Continue(()));
                        }
                        None => {
                            let problem = "a large value is not listed";
                            return Err(Error::damaged("MANIFEST", 0, problem));
                        }
                    },
                };
                stored = Stored::Large(Pointer {
                    owner: copy.1,
                    ..pointer
                });
                large.push((id, key.hash, copy.0));
                entry = Entry::new(Some(&stored), &mut place);
            }
            let builder = builder.get_or_insert_with(|| new.builder(lowest));
            let result = builder.add(key, commit_no, entry);
            result.map_err(|error| new.not_written(error))?;
            Ok(ControlFlow::Continue(()))
        };
        for range in ranges.iter() {
            old.scan_versions(range, &mut scan_file, &mut copy)?;
        }
        let table = builder.map(|builder| builder.finish()).transpose();
        let table = table.map_err(|error| new.not_written(error))?;
        // One flush for everything.
        let flushed = new.flush()?;
        let large = large.into_iter();
        let large = large.map(|(id, hash, value)| (id, hash, Arc::new(value.after(&flushed))));
        let table = table.map(|table| Arc::new(table.after(&flushed)));
        Ok(Objects {
            cleared: match &table {
                Some(_) => questions.cleared(),
                None => ClearingNo::MAX,
            },
            table,
            large: large.collect(),
        })
    }
}

/// Where a large value is, if the entry is one.
fn pointer(entry: &Entry<'_>) -> Option<Pointer> {
    match entry.stored() {
        Some(Stored::Large(pointer)) => Some(pointer),
        _ => None,
    }
}
