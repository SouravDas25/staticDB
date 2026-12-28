//! Which collections there are.
//!
//! Every disk has the whole list in a file of its own. A collection can be used once it is on every
//! disk. So whichever disk is lost or left out, the others know its number, and nobody else ever
//! gets that number or that name. When the database opens, the lists are put together: what is on
//! one disk exists, and the others get it before anything else is added.

mod file;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};

pub(crate) use file::holds_any;
#[cfg(test)]
pub(crate) use file::{COLLECTIONS, entries_on, make_list};
use staticdb_files::{Disk, Log, SaveError};
use staticdb_types::{Error, Problem};

/// A list with this many still fits in one group of its file.
const MOST: usize = 1_000_000;

const OTHER_KEYS: Error =
    Error::Invalid("there is a collection with this name and another kind of keys");

/// What the keys of a collection are made of. That never changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keys {
    /// Just a key. It alone decides on which SSD the object is.
    Plain,
    /// A partition key and a key. All objects of a collection with the same partition key are on
    /// the same SSD, and a key only has to be unique among them.
    WithPartition,
}

/// Stands for a collection in every key. No other collection ever gets the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CollectionNo(pub u32);

/// What is known about a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub number: CollectionNo,
    pub keys: Keys,
    pub name: Arc<str>,
}

/// Whether this can be the name of a collection.
pub(crate) fn check_name(name: &str) -> Result<(), Problem> {
    if name.is_empty() || name.len() > u8::MAX.into() {
        return Err("the name of a collection needs 1 to 255 bytes");
    }
    if name.chars().any(char::is_control) {
        return Err("the name of a collection cannot have control characters");
    }
    Ok(())
}

/// Collections by their names, all of which are different, and so are their numbers.
#[derive(Debug, Default)]
struct Names {
    by_name: BTreeMap<Arc<str>, Entry>,
    numbers: BTreeMap<CollectionNo, Arc<str>>,
}

impl Names {
    /// Adds what a list says. It is no problem if another list says the same.
    fn add(&mut self, entry: Entry) -> Result<(), Problem> {
        if let Some(known) = self.by_name.get(&entry.name) {
            return match known == &entry {
                true => Ok(()),
                false => Err("a collection is not the same on all disks"),
            };
        }
        if self.numbers.contains_key(&entry.number) {
            return Err("two collections have the same number");
        }
        self.numbers.insert(entry.number, Arc::clone(&entry.name));
        self.by_name.insert(Arc::clone(&entry.name), entry);
        Ok(())
    }

    /// All of them, in the order of their numbers, except for these.
    fn without<'a>(&'a self, known: &'a BTreeSet<CollectionNo>) -> impl Iterator<Item = &'a Entry> {
        let missing = self.numbers.iter();
        let missing = missing.filter(|(number, _)| !known.contains(number));
        missing.map(|(_, name)| &self.by_name[name])
    }
}

/// The lists of all disks, while the database is opened.
pub(crate) struct Opening {
    names: Names,
    files: Vec<(u32, Log)>,
    /// How many bytes were ignored, because a crash cut off the entry that they were for.
    ignored_bytes: u64,
}

impl Opening {
    /// For a new database.
    pub fn new() -> Self {
        Self {
            names: Names::default(),
            files: Vec::new(),
            ignored_bytes: 0,
        }
    }

    /// Reads the lists of all stores that are there, given with their numbers, and puts them
    /// together. After that, all of them say the same. That is safe although some stores can be
    /// missing: they get the rest when they are back, and until then, nothing can be created.
    pub fn read<'a>(stores: impl Iterator<Item = (u32, &'a dyn Disk)>) -> Result<Self, Error> {
        let mut all = Self::new();
        let mut known = Vec::new();
        for (store_no, disk) in stores {
            let (log, entries, ignored_bytes) = file::open(disk, store_no)?;
            all.ignored_bytes += ignored_bytes;
            let mut numbers = BTreeSet::new();
            for entry in entries {
                numbers.insert(entry.number);
                let result = all.names.add(entry);
                result.map_err(|problem| file::damaged(store_no, problem))?;
            }
            all.files.push((store_no, log));
            known.push(numbers);
        }
        for ((_, log), known) in all.files.iter_mut().zip(&known) {
            for entry in all.names.without(known) {
                log.save(|out| file::write(out, entry))
                    .map_err(not_opened)?;
            }
        }
        Ok(all)
    }

    /// Writes the whole list to the disk of a new store. That has to be done before the store
    /// counts as a part of the database.
    pub fn add_store(&mut self, store_no: u32, disk: &dyn Disk) -> Result<(), Error> {
        let everything = BTreeSet::new();
        let log = file::create(disk, store_no, self.names.without(&everything))?;
        self.files.push((store_no, log));
        Ok(())
    }

    /// What can be used from now on, and the files for what is added. If a store is missing, nothing
    /// can be added.
    pub fn finish(self, missing: Option<u32>) -> (Collections, Lists) {
        let last = self.names.numbers.last_key_value();
        let last = last.map_or(0, |(number, _)| number.0);
        // Nearly always, the entry that was cut off was never complete. But if the disk has damaged
        // it, there can be objects with the next number.
        let is_unsure = self.ignored_bytes > 0;
        let lists = Lists {
            files: self.files,
            last_no: last.saturating_add(is_unsure.into()),
            half: None,
            missing,
        };
        let collections = Collections {
            by_name: RwLock::new(self.names.by_name),
            ignored_bytes: self.ignored_bytes,
        };
        (collections, lists)
    }
}

fn not_opened(error: SaveError) -> Error {
    match error {
        SaveError::NotSaved(error) | SaveError::Unknown(error) => error.into(),
        SaveError::Stopped => Error::Unavailable,
    }
}

/// All collections that can be used. Each of them is on every disk.
#[derive(Debug)]
pub(crate) struct Collections {
    by_name: RwLock<BTreeMap<Arc<str>, Entry>>,
    ignored_bytes: u64,
}

impl Collections {
    /// Only looks in memory.
    pub fn find(&self, name: &str) -> Option<Entry> {
        let by_name = self.by_name.read().unwrap_or_else(PoisonError::into_inner);
        by_name.get(name).cloned()
    }

    /// How many bytes of the lists were ignored at the opening.
    pub const fn ignored_bytes(&self) -> u64 {
        self.ignored_bytes
    }

    /// In the order of their names.
    pub fn all(&self) -> Vec<Entry> {
        let by_name = self.by_name.read().unwrap_or_else(PoisonError::into_inner);
        by_name.values().cloned().collect()
    }

    fn len(&self) -> usize {
        let by_name = self.by_name.read();
        by_name.unwrap_or_else(PoisonError::into_inner).len()
    }

    fn add(&self, entry: Entry) {
        let by_name = self.by_name.write();
        let mut by_name = by_name.unwrap_or_else(PoisonError::into_inner);
        by_name.insert(Arc::clone(&entry.name), entry);
    }

    /// Creates a collection with this name, which has to be a good one. If there is one already with
    /// the same kind of keys, it gives that one. This waits for the disks.
    pub fn create(&self, lists: &mut Lists, name: &str, keys: Keys) -> Result<Entry, Error> {
        if let Some(entry) = self.find_with(name, keys)? {
            return Ok(entry);
        }
        // The list that is not there would not get it, and could then say something else.
        if let Some(missing) = lists.missing {
            return Err(Error::Missing(missing));
        }
        if lists.files.is_empty() || lists.files.iter().any(|(_, log)| log.is_stopped()) {
            return Err(Error::Unavailable);
        }
        // One that is not on every disk yet comes first. It keeps its number, so nobody can ever
        // get a second one for the same name.
        if let Some(half) = &lists.half {
            let is_same = *half.entry.name == *name;
            if is_same && half.entry.keys != keys {
                return Err(OTHER_KEYS);
            }
            match lists.finish() {
                Ok(entry) => self.add(entry),
                Err(error) => return Err(not_created(error, is_same)),
            }
            if let Some(entry) = self.find_with(name, keys)? {
                return Ok(entry);
            }
        }
        if self.len() >= MOST {
            let problem = "a database can have at most 1,000,000 collections";
            return Err(Error::TooLarge(problem));
        }
        let number = lists.last_no.checked_add(1);
        let number = number.ok_or(Error::TooLarge("there are no more numbers for collections"))?;
        lists.half = Some(Half {
            entry: Entry {
                number: CollectionNo(number),
                keys,
                name: name.into(),
            },
            missing: lists.files.iter().map(|(store_no, _)| *store_no).collect(),
        });
        match lists.finish() {
            Ok(entry) => {
                lists.last_no = number;
                self.add(entry.clone());
                Ok(entry)
            }
            Err(error) => {
                let is_nowhere = lists.is_nowhere() && !matches!(error, SaveError::Unknown(_));
                if is_nowhere {
                    lists.half = None;
                } else {
                    // Nobody else may get this number any more.
                    lists.last_no = number;
                }
                Err(not_created(error, !is_nowhere))
            }
        }
    }

    /// The one with this name. It is an error if its keys are of another kind.
    pub fn find_with(&self, name: &str, keys: Keys) -> Result<Option<Entry>, Error> {
        match self.find(name) {
            Some(entry) if entry.keys != keys => Err(OTHER_KEYS),
            found => Ok(found),
        }
    }
}

/// The error for whoever wanted a new collection. If it can be on a disk already, it may be there
/// after the next opening.
fn not_created(error: SaveError, can_be_somewhere: bool) -> Error {
    match error {
        SaveError::NotSaved(error) | SaveError::Unknown(error) => {
            let error = Arc::new(error);
            match can_be_somewhere {
                true => Error::ResultUnknown(error),
                false => Error::NotSaved(error),
            }
        }
        SaveError::Stopped => Error::Unavailable,
    }
}

/// The files with the lists. Whoever adds something needs all of them.
pub(crate) struct Lists {
    /// One for each store that belongs to the database, with its number.
    files: Vec<(u32, Log)>,
    /// The highest number that was ever used.
    last_no: u32,
    /// Creating this one has failed, but it can be on some disks already.
    half: Option<Half>,
    /// This store belongs to the database too, but is not there.
    missing: Option<u32>,
}

/// A collection that is not on every disk.
struct Half {
    entry: Entry,
    /// The stores that do not have it for certain, in this order.
    missing: Vec<u32>,
}

impl Lists {
    /// Writes the one that is not on every disk to those that do not have it. Once this gives it,
    /// it is on all of them.
    fn finish(&mut self) -> Result<Entry, SaveError> {
        let half = self
            .half
            .as_mut()
            .expect("whoever calls this has checked it");
        for (store_no, log) in &mut self.files {
            if half.missing.first() == Some(store_no) {
                log.save(|out| file::write(out, &half.entry))?;
                half.missing.remove(0);
            }
        }
        let half = self.half.take();
        Ok(half.expect("it was there before").entry)
    }

    /// Whether no disk has said that it has the one that is not on every disk.
    fn is_nowhere(&self) -> bool {
        let half = self.half.as_ref();
        half.is_none_or(|half| half.missing.len() == self.files.len())
    }

    /// Only these stores still belong to the database.
    pub fn keep_stores(&mut self, is_there: impl Fn(u32) -> bool) {
        self.files.retain(|(number, _)| is_there(*number));
        if let Some(half) = &mut self.half {
            half.missing.retain(|number| is_there(*number));
        }
    }

    /// The numbers of the stores that have a list.
    pub fn stores(&self) -> impl Iterator<Item = u32> {
        self.files.iter().map(|(store_no, _)| *store_no)
    }

    /// Closes the files. Nothing can be created after that.
    pub fn close(&mut self) {
        self.files.clear();
    }
}
