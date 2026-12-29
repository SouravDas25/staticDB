//! Which stores belong to a database, how the data is spread over them, and which collections there
//! are.
//!
//! Every store has a `STORE` file with all of this. Only the list of collections ever changes. If the
//! lists differ after a crash, the one with the highest version is right.

mod file;
mod list;

use std::io;
use std::sync::Arc;

use crate::collections::CollectionNo;
use crate::partitions::{FOR_NEW, Partitioner, Table, with_name};
use crate::placement::{Placement, give_out};
pub(crate) use file::{Layout, StoreFile};
pub(crate) use list::List;
use staticdb_disk::create;
use staticdb_files::{Disk, Lock, create_complete, random};
use staticdb_types::Error;

const STORE: &str = "STORE";
const LOCK: &str = "LOCK";

/// A folder that is locked, so nobody else can use it.
pub(crate) struct Place {
    pub disk: Arc<dyn Disk>,
    pub lock: Lock,
    pub limit: Option<u64>,
    /// The number of the store and what its file says, unless there is no store here yet.
    file: Option<(u32, StoreFile)>,
}

/// All stores of a database that are there.
pub(crate) struct Found {
    pub list: List,
    pub hash_secret: [u8; 16],
    pub table: Table,
    /// They are complete and can be opened, each with its number.
    pub stores: Vec<(u32, Place)>,
    pub missing: Vec<u32>,
}

impl Found {
    /// Every store has this file by now.
    fn new(
        file: StoreFile,
        partitioner: Box<dyn Partitioner>,
        stores: Vec<(u32, Place)>,
        missing: Vec<u32>,
    ) -> Self {
        let disks = stores.iter();
        let disks = disks.map(|(store_no, place)| (*store_no, Arc::clone(&place.disk)));
        let numbers: Vec<_> = stores.iter().map(|(store_no, _)| *store_no).collect();
        Self {
            hash_secret: file.layout.hash_secret,
            table: Table::new(partitioner, &file.layout.runs, &numbers),
            list: List::new(file, disks.collect()),
            stores,
            missing,
        }
    }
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

/// Makes a database out of these folders, or finds the one that they have. `placement` gives out the
/// partitions of a new one.
///
/// Fails if a store is missing, unless `without_missing` says that this is all right.
pub(crate) fn find(
    places: Vec<Place>,
    placement: &dyn Placement,
    smallest_limit: u64,
    without_missing: bool,
) -> Result<Found, Error> {
    if places.is_empty() {
        return Err(Error::Invalid("a database needs at least one folder"));
    }
    // With version 0, the database was never finished, so there was never a commit.
    let files = places.iter().filter_map(|place| place.file.as_ref());
    let newest = files.map(|(_, file)| file).max_by_key(|file| file.version);
    match newest.filter(|file| file.version > 0).cloned() {
        Some(file) => join(places, file, without_missing),
        None => make(places, placement, smallest_limit),
    }
}

/// Makes a new database.
fn make(
    places: Vec<Place>,
    placement: &dyn Placement,
    smallest_limit: u64,
) -> Result<Found, Error> {
    let mut limits = Vec::with_capacity(places.len());
    for (place, store_no) in places.iter().zip(1..) {
        let limit = match place.limit {
            Some(limit) => limit,
            None => place.disk.total_space()? / 10 * 8,
        };
        // The limits decide for ever how the data is spread, so they have to be right from the start.
        if limit < smallest_limit {
            return Err(Error::Invalid("a store needs a limit of at least 4 GiB"));
        }
        limits.push((store_no, limit));
    }
    let disk = &*places[0].disk;
    let (database_id, hash_secret) = (random(disk)?, random(disk)?);
    let partitioner = with_name(FOR_NEW, hash_secret).expect("this one is known");
    let mut file = StoreFile {
        layout: Layout {
            database_id,
            hash_secret,
            partitioner: FOR_NEW.to_owned(),
            stores: u32::try_from(places.len()).expect("there are few folders"),
            runs: give_out(&limits, placement),
        },
        version: 0,
        next_collection: CollectionNo(1),
        deleted: 0,
        collections: Vec::new(),
    };
    // If this was interrupted before, it starts over.
    let stores: Vec<_> = (1..).zip(places).collect();
    for (store_no, place) in &stores {
        create(&*place.disk, *store_no)?;
        write(&*place.disk, *store_no, &file)?;
    }
    // Now all of them are complete.
    file.version = 1;
    for (store_no, place) in &stores {
        write(&*place.disk, *store_no, &file)?;
    }
    Ok(Found::new(file, partitioner, stores, Vec::new()))
}

/// Finds the stores of the database with this file, which has the newest list.
fn join(places: Vec<Place>, file: StoreFile, without_missing: bool) -> Result<Found, Error> {
    // This comes before anything is changed.
    let partitioner = with_name(&file.layout.partitioner, file.layout.hash_secret);
    let partitioner = partitioner.ok_or(Error::Invalid(
        "the database divides its keys in a way that this version of StaticDB does not know",
    ))?;
    let mut stores: Vec<(u32, Place)> = Vec::with_capacity(places.len());
    let mut has_new = false;
    for place in places {
        let Some((store_no, own)) = &place.file else {
            has_new = true;
            continue;
        };
        if own.layout != file.layout {
            return Err(Error::Invalid("a folder belongs to another database"));
        }
        if own.version == file.version && *own != file {
            return Err(Error::Invalid(
                "a folder belongs to another copy of the database",
            ));
        }
        if stores.iter().any(|(number, _)| number == store_no) {
            return Err(Error::Invalid("two folders are copies of the same store"));
        }
        stores.push((*store_no, place));
    }
    stores.sort_by_key(|(store_no, _)| *store_no);
    let is_there = |store_no: u32| stores.iter().any(|(number, _)| *number == store_no);
    let missing: Vec<_> = (1..=file.layout.stores)
        .filter(|store_no| !is_there(*store_no))
        .collect();
    if let Some(first) = missing.first()
        && (!without_missing || has_new)
    {
        // An empty folder may be where the missing one should be.
        return Err(Error::Missing(*first));
    }
    if has_new {
        let problem = "a folder is empty, but no folder can be added to a database";
        return Err(Error::Invalid(problem));
    }

    for (store_no, place) in &stores {
        let own = place.file.as_ref();
        if own.is_some_and(|(_, own)| own.version < file.version) {
            write(&*place.disk, *store_no, &file)?;
        }
    }
    Ok(Found::new(file, partitioner, stores, missing))
}
