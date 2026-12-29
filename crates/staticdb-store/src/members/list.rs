//! The newest list of collections, and how it changes while the database is open.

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
    /// The disks of all stores, unless they are missing.
    disks: Vec<(u32, Arc<dyn Disk>)>,
}

impl List {
    /// Every disk has this file.
    pub const fn new(file: StoreFile, disks: Vec<(u32, Arc<dyn Disk>)>) -> Self {
        Self { file, disks }
    }

    pub fn collections(&self) -> &[Entry] {
        &self.file.collections
    }

    fn save(&mut self) -> io::Result<()> {
        // Lists with the same version are always the same.
        self.file.version += 1;
        for (store_no, disk) in &self.disks {
            write(&**disk, *store_no, &self.file)?;
        }
        Ok(())
    }

    /// Creates a collection. If this works, all in the list can be used. There can be others that
    /// were not finished before.
    pub fn create(&mut self, name: &str, keys: Keys) -> Result<(), Error> {
        let is_there = |store_no| self.disks.iter().any(|(number, _)| *number == store_no);
        let mut stores = 1..=self.file.layout.stores;
        if let Some(missing) = stores.find(|store_no| !is_there(*store_no)) {
            return Err(Error::Missing(missing));
        }
        let file = &mut self.file;
        let known = file.collections.iter().find(|one| *one.name == *name);
        if let Some(known) = known {
            // It was not finished before, but some disks can have it.
            known.check_keys(keys)?;
        } else {
            if file.collections.len() >= MOST_COLLECTIONS {
                let problem = "a database can have at most 10,000 collections";
                return Err(Error::TooLarge(problem));
            }
            let number = file.next_collection;
            let next = number.0.checked_add(1).map(CollectionNo);
            let problem = "there are no more numbers for collections";
            file.next_collection = next.ok_or(Error::TooLarge(problem))?;
            file.collections.push(Entry {
                number,
                keys,
                name: name.into(),
            });
        }
        self.save()
            .map_err(|error| Error::ResultUnknown(Arc::new(error)))
    }
}
