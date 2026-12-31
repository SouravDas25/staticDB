//! The newest list of collections, and how it changes while the database is open.

use std::io;
use std::sync::Arc;

use super::{StoreFile, write};
use crate::address::split;
use crate::collections::{CollectionNo, Entry, Kind};
use staticdb_disk::IsNeeded;
use staticdb_files::Disk;
use staticdb_types::{ClearingNo, Error};

/// The whole list is written to every disk each time that it changes.
const MOST_COLLECTIONS: usize = 10_000;

/// What the `STORE` files say. A change is made here first and then written to one disk after the
/// other.
///
/// If that fails, some disks can have the new list and others the old one. The change is not taken
/// back: the database can be opened without some of its disks, and whatever could be seen then has to
/// be in every newer list. So the next change writes this one too, or the next opening does, which
/// takes the newest list.
///
/// Deleting a collection takes two rounds: first every disk is told that it is closing, and then that
/// it is gone. Say there was only the second one, the power went off after the first disk had the new
/// list, and the database was then opened without this disk. The others would know nothing, so commits
/// to the collection would be confirmed, and lost once the disk is back. That is the only reason for
/// two rounds. With them, the others know that nobody can tell, and refuse such commits.
pub(crate) struct List {
    file: StoreFile,
    /// The disks of all stores, unless they are missing.
    disks: Vec<(u32, Arc<dyn Disk>)>,
    /// Every disk has the newest list.
    is_saved: bool,
}

impl List {
    /// Every disk has this file.
    pub fn new(mut file: StoreFile, disks: Vec<(u32, Arc<dyn Disk>)>) -> Self {
        if disks.len() == file.layout.stores as usize {
            // This is the newest list of all, and they are still in it. So they were not deleted.
            for collection in &mut file.collections {
                collection.is_closing = false;
            }
        }
        Self {
            file,
            disks,
            is_saved: true,
        }
    }

    pub fn collections(&self) -> &[Entry] {
        &self.file.collections
    }

    /// A collection with this name, also if it cannot be used because creating it was not finished.
    pub fn find(&self, name: &str) -> Option<&Entry> {
        let mut collections = self.file.collections.iter();
        collections.find(|one| *one.name == *name)
    }

    /// What the disks have to keep: everything but the objects of deleted collections. They may only be
    /// told once every disk has this list, because then no older one can ever count again.
    pub fn needed(&self) -> (ClearingNo, IsNeeded) {
        let collections = self.file.collections.iter();
        let there: Vec<_> = collections.map(|one| one.number).collect();
        let next = self.file.next_collection;
        let is_needed = move |key: &[u8]| match split(key) {
            // The disks still ask this after others were created.
            Some((_, number, _)) => number >= next || there.binary_search(&number).is_ok(),
            // Nobody knows what this is.
            None => true,
        };
        (ClearingNo(self.file.deleted()), Arc::new(is_needed))
    }

    fn save(&mut self) -> Result<(), Arc<io::Error>> {
        // Lists with the same version are always the same.
        self.file.version += 1;
        self.is_saved = false;
        for (store_no, disk) in &self.disks {
            write(&**disk, *store_no, &self.file)?;
        }
        self.is_saved = true;
        Ok(())
    }

    /// The list cannot change while a disk is missing, because that one would not know of it.
    fn check_disks(&self) -> Result<(), Error> {
        let is_there = |store_no| self.disks.iter().any(|(number, _)| *number == store_no);
        let mut stores = 1..=self.file.layout.stores;
        let missing = stores.find(|store_no| !is_there(*store_no));
        missing.map_or(Ok(()), |missing| Err(Error::Missing(missing)))
    }

    /// Creates a collection. If this works, all in the list can be used. There can be others that
    /// were not finished before.
    pub fn create(&mut self, name: &str, kind: &Kind) -> Result<(), Error> {
        self.check_disks()?;
        if let Some(known) = self.find(name) {
            // It was not finished before, but some disks can have it.
            known.check_kind(kind)?;
        } else {
            let file = &mut self.file;
            if file.collections.len() >= MOST_COLLECTIONS {
                let problem = "a database can have at most 10,000 collections";
                return Err(Error::TooLarge(problem));
            }
            let number = file.next_collection;
            let next = number.0.checked_add(1).map(CollectionNo);
            let problem = "there are no more numbers for collections";
            file.next_collection = next.ok_or(Error::TooLarge(problem))?;
            file.collections
                .push(Entry::new(number, kind.clone(), name));
        }
        self.save()
            .map_err(|error| Error::ResultUnknown { store: None, error })
    }

    /// Deletes a collection, or gives `false` if there is none. If it is not in the list any more after
    /// an error, some disks can know already that it is gone.
    pub fn delete(&mut self, name: &str) -> Result<bool, Error> {
        self.check_disks()?;
        let mut collections = self.file.collections.iter();
        let at = collections.position(|one| *one.name == *name);
        if let Some(at) = at {
            self.file.collections[at].is_closing = true;
            let result = self.save();
            // If this did not work, the next list says that it is in use.
            self.file.collections[at].is_closing = false;
            result.map_err(|error| Error::NotSaved { store: None, error })?;
            self.file.collections.remove(at);
        } else if self.is_saved {
            return Ok(false);
        }
        // It can also have been taken off the list before, but not on every disk.
        self.save()
            .map_err(|error| Error::ResultUnknown { store: None, error })?;
        Ok(at.is_some())
    }
}
