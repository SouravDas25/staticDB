//! Which stores belong to a database.
//!
//! Every store has a `STORE` file with the list of all of them. If the lists differ after a
//! crash, the one with the highest version is right.
//!
//! A store counts as a part of the database once a list says so. By then, it has all of its other
//! files, also the one with all collections.

mod file;

use std::io;
use std::sync::Arc;

use crate::collections::{self, holds_any};
use crate::partitions::{Partitioner, for_new, with_name};
use crate::placement::{Placement, give_out};
pub(crate) use file::{Members, StoreFile};
use staticdb_disk::create;
use staticdb_files::{Disk, Lock, create_complete, random};
use staticdb_types::{Error, Ranges};

const STORE: &str = "STORE";
const LOCK: &str = "LOCK";

/// A folder that is locked, so nobody else can use it.
pub(crate) struct Place {
    disk: Arc<dyn Disk>,
    lock: Lock,
    limit: Option<u64>,
    /// The number of the store and what its file says, unless there is no store here yet.
    file: Option<(u32, StoreFile)>,
}

/// A store that is complete, and can be opened.
pub(crate) struct Member {
    pub disk: Arc<dyn Disk>,
    pub lock: Lock,
    pub limit: Option<u64>,
    pub store_no: u32,
}

/// All stores of a database that are there.
pub(crate) struct Found {
    /// The same in every store.
    pub file: StoreFile,
    pub partitioner: Box<dyn Partitioner>,
    pub collections: collections::Opening,
    pub stores: Vec<Member>,
    pub missing: Vec<u32>,
}

impl Place {
    pub fn open(disk: Arc<dyn Disk>, limit: Option<u64>) -> Result<Self, Error> {
        let lock = disk.lock(LOCK)?.ok_or(Error::Locked)?;
        let file = read(&*disk)?;
        Ok(Self {
            disk,
            lock,
            limit,
            file,
        })
    }

    fn become_member(self, store_no: u32) -> Member {
        Member {
            disk: self.disk,
            lock: self.lock,
            limit: self.limit,
            store_no,
        }
    }
}

fn read(disk: &dyn Disk) -> Result<Option<(u32, StoreFile)>, Error> {
    // A program that was killed can leave a name that is visible but not yet safe.
    disk.flush_names("")?;
    let file = match disk.open(STORE) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    StoreFile::read(&file.read_all()?)
        .map(Some)
        .map_err(|problem| Error::damaged(STORE, 0, problem))
}

/// Replaces the `STORE` file. A crash leaves either the old one or the new one.
pub(crate) fn write(disk: &dyn Disk, store_no: u32, file: &StoreFile) -> io::Result<()> {
    create_complete(disk, STORE, &file.encode(store_no))?;
    Ok(())
}

/// Makes a database out of these folders, or finds the one that they have. Folders without a
/// store are added to it. `placement` gives out the partitions of a new one.
///
/// Fails if a store is missing, unless `without_missing` says that this is all right.
pub(crate) fn find(
    places: Vec<Place>,
    placement: &dyn Placement,
    without_missing: bool,
) -> Result<Found, Error> {
    if places.is_empty() {
        return Err(Error::Invalid("a database needs at least one folder"));
    }
    // With version 0, the database was never finished, so there was never a commit.
    let files = places.iter().filter_map(|place| place.file.as_ref());
    let newest = files.max_by_key(|(_, file)| file.members.version);
    match newest {
        Some((_, file)) if file.members.version > 0 => {
            let file = file.clone();
            join(places, file, without_missing)
        }
        _ => make(places, placement),
    }
}

/// Makes a new database.
fn make(places: Vec<Place>, placement: &dyn Placement) -> Result<Found, Error> {
    for place in &places {
        if place.file.is_none() && holds_any(&*place.disk)? {
            // Starting over would lose them.
            let problem = "there are collections here, but no STORE file";
            return Err(Error::damaged("COLLECTIONS", 0, problem));
        }
    }
    for place in &places {
        if place.file.is_some() {
            // Making it was interrupted, so it starts over.
            place.disk.remove(STORE)?;
            place.disk.flush_names("")?;
        }
    }
    let mut limits = Vec::with_capacity(places.len());
    for (place, store_no) in places.iter().zip(1..) {
        let limit = match place.limit {
            Some(limit) => limit,
            None => place.disk.total_space()? / 10 * 8,
        };
        limits.push((store_no, limit));
    }
    let shares = give_out(&limits, placement)?;
    let mut stores = Vec::with_capacity(places.len());
    for (place, store_no) in places.iter().zip(1..) {
        stores.push((store_no, random(&*place.disk)?));
    }
    let disk = &*places[0].disk;
    let (database_id, hash_secret) = (random(disk)?, random(disk)?);
    let partitioner = for_new(hash_secret);
    let mut file = StoreFile {
        database_id,
        hash_secret,
        members: Members {
            // The last store makes it complete. If there is only one, that is this one.
            version: u64::from(places.len() == 1),
            next_no: u32::try_from(places.len()).expect("there are few folders") + 1,
            stores,
        },
        partitioner: partitioner.name().to_owned(),
    };
    let places = places.into_iter().zip(1..);
    let stores: Vec<_> = places
        .map(|(place, store_no)| place.become_member(store_no))
        .collect();
    let mut collections = collections::Opening::new();
    for (store, own) in stores.iter().zip(shares) {
        create(&*store.disk, store.store_no, own)?;
        collections.add_store(store.store_no, &*store.disk)?;
        write(&*store.disk, store.store_no, &file)?;
    }
    if file.members.version == 0 {
        file.members.version = 1;
        for store in &stores {
            write(&*store.disk, store.store_no, &file)?;
        }
    }
    Ok(Found {
        file,
        partitioner,
        collections,
        stores,
        missing: Vec::new(),
    })
}

/// Finds the stores of the database with this list, which is the newest one, and adds the
/// folders that have no store yet.
fn join(places: Vec<Place>, mut file: StoreFile, without_missing: bool) -> Result<Found, Error> {
    // This comes before anything is changed.
    let partitioner = with_name(&file.partitioner, file.hash_secret).ok_or(Error::Invalid(
        "the database divides its keys in a way that this version of StaticDB does not know",
    ))?;
    let mut known: Vec<(u32, Place)> = Vec::new();
    let mut new = Vec::new();
    for place in places {
        let Some((store_no, own)) = &place.file else {
            new.push(place);
            continue;
        };
        let is_same = own.database_id == file.database_id
            && own.hash_secret == file.hash_secret
            && own.partitioner == file.partitioner;
        if !is_same {
            return Err(Error::Invalid("a folder belongs to another database"));
        }
        if own.members.version == file.members.version && own.members != file.members {
            return Err(Error::Invalid(
                "a folder belongs to another copy of the database",
            ));
        }
        // The number alone is not enough, if adding a store was interrupted once.
        let id = |file: &StoreFile| {
            let mut stores = file.members.stores.iter();
            stores.find(|(number, _)| number == store_no).copied()
        };
        if id(&file).is_none() || id(&file) != id(own) {
            return Err(Error::Invalid("a folder no longer belongs to the database"));
        }
        if known.iter().any(|(number, _)| number == store_no) {
            return Err(Error::Invalid("two folders are copies of the same store"));
        }
        known.push((*store_no, place));
    }
    let is_known = |store_no: u32| known.iter().any(|(number, _)| *number == store_no);
    let numbers = file.members.stores.iter().map(|(number, _)| *number);
    let missing: Vec<_> = numbers.filter(|number| !is_known(*number)).collect();
    if let Some(first) = missing.first()
        && (!without_missing || !new.is_empty())
    {
        return Err(Error::Missing(*first));
    }

    let disks = known
        .iter()
        .map(|(store_no, place)| (*store_no, &*place.disk));
    let mut collections = collections::Opening::read(disks)?;

    // One after another, so that a store in the list is always complete. The new one has the
    // new list first, and all others follow. If that is interrupted, the newest list is right.
    for place in new {
        let store_no = file.members.next_no;
        let id = random(&*place.disk)?;
        file.members.version += 1;
        file.members.next_no += 1;
        file.members.stores.push((store_no, id));
        create(&*place.disk, store_no, Ranges::default())?;
        collections.add_store(store_no, &*place.disk)?;
        write(&*place.disk, store_no, &file)?;
        for (store_no, place) in &known {
            write(&*place.disk, *store_no, &file)?;
        }
        known.push((
            store_no,
            Place {
                file: Some((store_no, file.clone())),
                ..place
            },
        ));
    }
    let mut stores = Vec::with_capacity(known.len());
    for (store_no, place) in known {
        let version = place.file.as_ref().map(|(_, own)| own.members.version);
        if version != Some(file.members.version) {
            write(&*place.disk, store_no, &file)?;
        }
        stores.push(place.become_member(store_no));
    }
    stores.sort_by_key(|store| store.store_no);
    Ok(Found {
        file,
        partitioner,
        collections,
        stores,
        missing,
    })
}
