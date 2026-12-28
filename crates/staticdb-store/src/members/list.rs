//! The newest list of stores and collections, and how it changes while the database is open.

use std::io;
use std::sync::Arc;

use super::{StoreFile, write};
use crate::collections::{CollectionNo, Entry, Keys};
use staticdb_files::Disk;
use staticdb_types::Error;

/// The whole list is written to every disk each time that a collection is created.
const MOST_COLLECTIONS: usize = 10_000;

/// What the `STORE` files say. A change is made here first and then written to one disk after the
/// other.
///
/// If that fails, some disks can have the new list and others the old one. The change is not taken
/// back: the database can be opened without some of its disks, and whatever could be seen then has to
/// be in every newer list. So the next change writes this one too, or the next opening does, which
/// takes the newest list.
pub(crate) struct List {
    file: StoreFile,
    /// The disks of all stores in the list, unless they are missing.
    disks: Vec<(u32, Arc<dyn Disk>)>,
    /// No disk has a list with a store that was removed.
    is_everywhere: bool,
}

impl List {
    /// Every disk has this file.
    pub const fn new(file: StoreFile, disks: Vec<(u32, Arc<dyn Disk>)>) -> Self {
        Self {
            file,
            disks,
            is_everywhere: true,
        }
    }

    /// Whether this store is in the list. It can be that only some disks have the list without it.
    /// After a crash, the newest one is right, so the store may not get anything any more.
    pub fn has(&self, store_no: u32) -> bool {
        self.file.has(store_no)
    }

    /// Whether all disks agree that this store does not belong to the database.
    pub fn is_removed(&self, store_no: u32) -> bool {
        self.is_everywhere && !self.has(store_no)
    }

    /// Whether this is the only store.
    pub fn is_last(&self, store_no: u32) -> bool {
        self.file.members.stores.len() == 1 && self.has(store_no)
    }

    pub fn stores(&self) -> impl Iterator<Item = u32> {
        self.file.members.stores.iter().map(|(number, _)| *number)
    }

    pub fn collections(&self) -> &[Entry] {
        &self.file.members.collections
    }

    fn save(&mut self) -> io::Result<()> {
        // Lists with the same version are always the same.
        self.file.members.version += 1;
        for (store_no, disk) in &self.disks {
            write(&**disk, *store_no, &self.file)?;
        }
        self.is_everywhere = true;
        Ok(())
    }

    /// Takes a store without keys off the list. If this fails, it can be tried again.
    pub fn remove(&mut self, store_no: u32) -> Result<(), Error> {
        // As soon as one disk has the new list, everything that this store got after that would be
        // lost.
        self.file.members.stores.retain(|(no, _)| *no != store_no);
        self.disks.retain(|(no, _)| *no != store_no);
        self.is_everywhere = false;
        Ok(self.save()?)
    }

    /// Creates a collection. If this works, all in the list can be used. There can be others that
    /// were not finished before.
    pub fn create(&mut self, name: &str, keys: Keys) -> Result<(), Error> {
        let is_missing = |store_no: &u32| self.disks.iter().all(|(no, _)| no != store_no);
        if let Some(missing) = self.stores().find(is_missing) {
            return Err(Error::Missing(missing));
        }
        let members = &mut self.file.members;
        let known = members.collections.iter().find(|one| *one.name == *name);
        if let Some(known) = known {
            // It was not finished before, but some disks can have it.
            known.check_keys(keys)?;
        } else {
            if members.collections.len() >= MOST_COLLECTIONS {
                let problem = "a database can have at most 10,000 collections";
                return Err(Error::TooLarge(problem));
            }
            let number = members.next_collection;
            let next = number.0.checked_add(1).map(CollectionNo);
            let problem = "there are no more numbers for collections";
            members.next_collection = next.ok_or(Error::TooLarge(problem))?;
            members.collections.push(Entry {
                number,
                keys,
                name: name.into(),
            });
        }
        self.save()
            .map_err(|error| Error::ResultUnknown(Arc::new(error)))
    }
}
