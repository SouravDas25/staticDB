//! Moves keys from one store to another.
//!
//! The data of a range is copied to the new store as a finished sorted table. Then a joint
//! commit hands the range over, all or nothing. So every key has exactly one owner at every
//! moment, also after a crash. Until that commit, nothing refers to the copy.

use std::collections::HashMap;
use std::io;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::changes::Changes;
use crate::handover::{Handover, Taken};
use crate::store::Shared;
use crate::stored::{Pointer, Stored};
use crate::table::Entry;
use crate::worker::Store;
use staticdb_files::{OwnerId, PageFile, Place, Unflushed};
use staticdb_types::{Error, HashRange, KeyHash, KeyId};

/// Copies of large values that are on the new disk already.
type Copies = HashMap<(KeyId, OwnerId), (Unflushed, OwnerId)>;

/// Moves one range of keys from one store to another.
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

    /// Decides how much can move at once, and copies the large values in it. That is the first
    /// part of the range that has about this many bytes of small or of large values. Everything
    /// can still change meanwhile. Gives the range, and how many bytes it has.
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
        let next = self.old.scan(range, &mut self.old_file, |key, entry| {
            // All keys with the same hash have to move together.
            let is_enough = small_bytes >= most_small || large_bytes >= most_large;
            if is_enough && last != Some(key.hash) {
                return Ok(ControlFlow::Break(()));
            }
            last = Some(key.hash);
            small_bytes += (key.key.len() + entry.bytes.len()) as u64;
            if let Some(pointer) = pointer(entry) {
                large_bytes += pointer.size;
                large.push((hasher.id(key.key), pointer.owner));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if let Some(next) = next {
            range.last = KeyHash(next.0 - 1);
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
        let (old, new) = (Arc::clone(&self.old), Arc::clone(&self.new));
        let hasher = old.hasher();
        // These objects are older than anything that the new store will ever have for their
        // keys. The number only has to be one that its readers can see.
        let commit_no = new.last_commit();
        let mut builder = None;
        let mut large = Vec::new();
        let mut scan_file = old.open_file()?;
        old.scan(range, &mut scan_file, |key, entry| {
            let builder = builder.get_or_insert_with(|| new.builder(commit_no));
            let mut place = [0; _];
            let stored;
            let mut entry = *entry;
            if let Some(pointer) = pointer(&entry) {
                let id = hasher.id(key.key);
                let copy = match self.copies.remove(&(id, pointer.owner)) {
                    Some(copy) => copy,
                    // It is a new one, or the one from before was gone too soon.
                    None => {
                        let value = old.large_value(id, pointer.owner);
                        let problem = "a large value is not listed";
                        let value = value.ok_or_else(|| Error::damaged("MANIFEST", 0, problem))?;
                        self.copy_large(&value)?
                    }
                };
                stored = Stored::Large(Pointer {
                    owner: copy.1,
                    ..pointer
                });
                large.push((id, key.hash, copy.0));
                entry = Entry::new(Some(&stored), &mut place);
            }
            let result = builder.add(key, commit_no, entry);
            result.map_err(|error| new.not_written(error))?;
            Ok(ControlFlow::Continue(()))
        })?;
        let table = builder.map(|builder| builder.finish()).transpose();
        let table = table.map_err(|error| new.not_written(error))?;
        // One flush for everything.
        let flushed = new.flush()?;
        let large = large.into_iter();
        let large = large.map(|(id, hash, value)| (id, hash, Arc::new(value.after(&flushed))));
        Ok(Taken {
            range,
            table: table.map(|table| Arc::new(table.after(&flushed))),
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
