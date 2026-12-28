//! The `COLLECTIONS` file: the list of all collections. Its layout is described under "File formats"
//! in the design document.

use std::io;

use super::{CollectionNo, Entry, Keys, check_name};
use crate::problems::in_store;
use staticdb_files::{Disk, FileKind, GROUP_HEAD, HEADER, Log, LogId};
use staticdb_types::{Error, Input, Problem};

pub(crate) const COLLECTIONS: &str = "COLLECTIONS";
const FIRST_GROUP: u64 = 1;

/// The kind of an entry that says that there is a collection.
const CREATED: u8 = 1;
/// What comes before the name in an entry.
const ENTRY_HEAD: usize = 8;
/// The most that a crash can cut off. The first group of a file can have the whole list, but then
/// it was complete before the file got its name. All others have one entry.
const LONGEST_GROUP: u64 = (GROUP_HEAD + ENTRY_HEAD) as u64 + u8::MAX as u64;

fn id(store_no: u32) -> LogId {
    LogId {
        name: COLLECTIONS.to_owned(),
        kind: FileKind::Collections,
        file_no: 0,
        store_no,
    }
}

/// The error for a list that cannot be right.
pub(super) fn damaged(store_no: u32, problem: Problem) -> Error {
    in_store(Error::damaged(COLLECTIONS, 0, problem), store_no)
}

/// Makes the file of a new store with these entries.
pub(super) fn create<'a>(
    disk: &dyn Disk,
    store_no: u32,
    entries: impl Iterator<Item = &'a Entry>,
) -> Result<Log, Error> {
    let mut bytes = Vec::new();
    entries.for_each(|entry| write(&mut bytes, entry));
    let entries = (!bytes.is_empty()).then_some(&bytes[..]);
    let log = Log::create(disk, &id(store_no), FIRST_GROUP, entries);
    Ok(log.map_err(io::Error::from)?)
}

/// Reads all entries. Every store has this file, so it is damage if there is none. Also gives how
/// many bytes at the end were ignored, because a crash cut off the entry that they were for.
pub(super) fn open(disk: &dyn Disk, store_no: u32) -> Result<(Log, Vec<Entry>, u64), Error> {
    let mut entries = Vec::new();
    let opened = Log::open(disk, &id(store_no), FIRST_GROUP, true, |group| {
        let mut input = Input(group.entries);
        while !input.0.is_empty() {
            entries.push(read(&mut input)?);
        }
        Ok(())
    });
    let (log, ignored_bytes) = opened.map_err(|error| in_store(error, store_no))?;
    if ignored_bytes > LONGEST_GROUP {
        return Err(damaged(store_no, "entries that were complete are damaged"));
    }
    Ok((log, entries, ignored_bytes))
}

/// Whether there is a list on this disk that is not empty.
pub(crate) fn holds_any(disk: &dyn Disk) -> io::Result<bool> {
    match disk.open(COLLECTIONS) {
        Ok(file) => Ok(file.size()? > HEADER as u64),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn write(out: &mut Vec<u8>, entry: &Entry) {
    let length = u8::try_from(entry.name.len()).expect("names are checked before");
    let keys = match entry.keys {
        Keys::Plain => 0,
        Keys::WithPartition => 1,
    };
    out.extend_from_slice(&[CREATED, keys, length, 0]);
    out.extend_from_slice(&entry.number.0.to_le_bytes());
    out.extend_from_slice(entry.name.as_bytes());
}

fn read(input: &mut Input<'_>) -> Result<Entry, Problem> {
    const SHORT: Problem = "an entry is cut off";
    let [kind, keys, length, reserved] = input.array().ok_or(SHORT)?;
    if kind != CREATED || reserved != 0 {
        return Err("an entry is of a kind that nobody knows");
    }
    let keys = match keys {
        0 => Keys::Plain,
        1 => Keys::WithPartition,
        _ => return Err("a collection has keys of a kind that nobody knows"),
    };
    let number = CollectionNo(input.u32().ok_or(SHORT)?);
    let name = input.take(length.into()).ok_or(SHORT)?;
    let name = str::from_utf8(name).map_err(|_| "the name of a collection is not text")?;
    check_name(name)?;
    Ok(Entry {
        number,
        keys,
        name: name.into(),
    })
}

/// What the list on this disk says.
#[cfg(test)]
pub(crate) fn entries_on(disk: &dyn Disk, store_no: u32) -> Result<Vec<Entry>, Error> {
    Ok(open(disk, store_no)?.1)
}

/// Replaces the list on this disk.
#[cfg(test)]
pub(crate) fn make_list(disk: &dyn Disk, store_no: u32, entries: &[Entry]) -> Result<(), Error> {
    create(disk, store_no, entries.iter()).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(number: u32, keys: Keys, name: &str) -> Entry {
        Entry {
            number: CollectionNo(number),
            keys,
            name: name.into(),
        }
    }

    #[test]
    fn entries_come_back() {
        let longest = "é".repeat(127) + "a";
        assert_eq!(longest.len(), 255);
        let entries = [
            entry(1, Keys::Plain, "a"),
            entry(u32::MAX, Keys::WithPartition, &longest),
            entry(0x0102_0304, Keys::WithPartition, "with spaces, and Ü"),
        ];
        let mut out = Vec::new();
        entries.iter().for_each(|entry| write(&mut out, entry));
        assert_eq!(out.len(), 3 * 8 + 1 + 255 + 19);
        assert_eq!(out[..9], [1, 0, 1, 0, 1, 0, 0, 0, b'a']);
        let mut input = Input(&out);
        for expected in &entries {
            assert_eq!(read(&mut input).as_ref(), Ok(expected));
        }
        assert!(input.0.is_empty());
        for cut in 0..9 {
            assert!(read(&mut Input(&out[..cut])).is_err());
        }
    }

    #[test]
    fn entries_that_make_no_sense_are_refused() {
        let good = [1, 0, 2, 0, 7, 0, 0, 0, b'a', b'b'];
        assert!(read(&mut Input(&good)).is_ok());
        for (at, byte) in [
            (0, 0),    // An unknown kind of entry,
            (0, 2),    // which a newer version may add,
            (1, 2),    // unknown keys,
            (2, 0),    // no name,
            (3, 1),    // something that is not used yet,
            (8, 0xFF), // no text,
            (9, b'\n'),
        ] {
            let mut bad = good;
            bad[at] = byte;
            assert!(read(&mut Input(&bad)).is_err(), "{at}");
        }
    }
}
