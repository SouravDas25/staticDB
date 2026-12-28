//! Opens all stores of a database, and lets them settle what a crash left open.

use std::io;
use std::sync::Arc;
use std::thread;

use crate::collections;
use crate::members::{self, Member, Place, StoreFile};
use crate::partitions::Partitioner;
use crate::placement::Placement;
use crate::problems::{in_store, name, wrong};
use staticdb_disk::{OpenStore, Opening, Recovery, Settings};
use staticdb_files::Disk;
use staticdb_joint::{Lost, settle};
use staticdb_types::Error;

/// Does this for all of them at the same time, each on a thread of its own.
fn for_each<T: Send, U: Send>(
    items: Vec<T>,
    work: impl Fn(T) -> Result<U, Error> + Sync,
) -> Result<Vec<U>, Error> {
    if items.len() == 1 {
        return items.into_iter().map(work).collect();
    }
    thread::scope(|scope| {
        let work = &work;
        let threads: Vec<_> = items
            .into_iter()
            .map(|item| scope.spawn(move || work(item)))
            .collect();
        // All of them are waited for, also if one fails.
        let results: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
        let result = |result: thread::Result<_>| match result {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        results.into_iter().map(result).collect()
    })
}

/// Opens a disk.
pub(crate) type OpenDisk = Box<dyn FnOnce() -> io::Result<Arc<dyn Disk>> + Send>;

/// Where one store is, or will be.
pub(crate) struct Source {
    pub name: String,
    pub open: OpenDisk,
    pub limit: Option<u64>,
}

/// All stores of a database, before their threads are started.
pub(crate) struct Opened {
    /// In the order of their numbers.
    pub stores: Vec<(OpenStore, Recovery)>,
    pub missing: Vec<u32>,
    /// The number of this opening.
    pub opening: u64,
    pub file: StoreFile,
    pub partitioner: Box<dyn Partitioner>,
    pub collections: collections::Opening,
}

/// Opens all stores, or makes a new database. `placement` gives out the partitions of a new one.
pub(crate) fn open_stores(
    sources: Vec<Source>,
    settings: Settings,
    placement: &dyn Placement,
    without_missing: bool,
) -> Result<Opened, Error> {
    let mut places = Vec::with_capacity(sources.len());
    // One after another, so that the same folder twice is always noticed.
    for source in sources {
        let place = Place::open((source.open)()?, source.limit);
        places.push(place.map_err(|error| name(error, &source.name))?);
    }
    let found = members::find(places, placement, without_missing)?;

    let secret = found.file.hash_secret;
    let openings = for_each(found.stores, |member| {
        let Member {
            disk,
            lock,
            limit,
            store_no,
        } = member;
        let opening = Opening::read(disk, lock, store_no, secret, settings, limit);
        opening.map_err(|error| in_store(error, store_no))
    })?;
    let standings: Vec<_> = openings.iter().map(Opening::standing).collect();
    let outcomes = settle(&standings).map_err(|Lost(store_no)| {
        in_store(
            wrong("a commit is missing that another store has"),
            store_no,
        )
    })?;
    // Every store writes down how it ended before anything else happens.
    let mut stores = for_each(openings, |opening| {
        let store_no = opening.store_no();
        let result = opening.finish(&outcomes);
        result.map_err(|error| in_store(error, store_no))
    })?;

    let is_complete = found.missing.is_empty();
    let last = stores.iter().map(|(store, _)| store.last_opening()).max();
    let opening = last.expect("there is at least one store") + 1;
    if found.file.members.stores.len() > 1 {
        for (store, _) in &mut stores {
            store.start_opening(opening, is_complete.then_some(opening))?;
        }
    }
    stores.iter().for_each(|(store, _)| store.start());
    Ok(Opened {
        stores,
        missing: found.missing,
        opening,
        file: found.file,
        partitioner: found.partitioner,
        collections: found.collections,
    })
}
