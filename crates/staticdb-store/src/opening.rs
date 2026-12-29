//! Opens all stores of a database.

use std::io;
use std::sync::Arc;
use std::thread;

use crate::members::{self, List, Place};
use crate::partitions::Table;
use crate::placement::Placement;
use crate::problems::{in_store, name};
use staticdb_disk::{OpenStore, Opening, Recovery, Settings};
use staticdb_files::Disk;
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
    pub list: List,
    pub table: Table,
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
    let smallest_limit = settings.reserve.smallest_limit;
    let found = members::find(places, placement, smallest_limit, without_missing)?;
    let secret = found.hash_secret;
    let (number, is_needed) = found.list.needed();
    let stores = for_each(found.stores, |(store_no, place)| {
        let Place {
            disk, lock, limit, ..
        } = place;
        let opening = Opening::read(disk, lock, store_no, secret, settings, limit);
        let opening = opening.map(|one| one.clearing(number, Arc::clone(&is_needed)));
        let opened = opening.and_then(Opening::finish);
        opened.map_err(|error| in_store(error, store_no))
    })?;
    Ok(Opened {
        stores,
        missing: found.missing,
        list: found.list,
        table: found.table,
    })
}
