//! The `STORE` file: which store this is, how the data is spread over all of them, and which
//! collections there are. Its bytes are described under "File formats" in the design document.

use std::collections::HashSet;

use crate::collections::{CollectionNo, Entry, Keys, check_name};
use crate::partitions::Run;
use staticdb_files::{FileHeader, FileKind, HEADER};
use staticdb_types::{Input, Partition, Problem};

/// The contents of the `STORE` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreFile {
    pub layout: Layout,
    /// The list of collections with the highest version is right. 0 means that the database is still
    /// being made.
    pub version: u64,
    /// The number of the next collection.
    pub next_collection: CollectionNo,
    /// How many collections were ever deleted. They are not in the list any more.
    pub deleted: u64,
    /// In the order of their numbers.
    pub collections: Vec<Entry>,
}

/// What is decided when a database is made. All of its stores have the same, and it never changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    /// Random bytes that tell the database from any other.
    pub database_id: [u8; 16],
    pub hash_secret: [u8; 16],
    /// The name of the [`Partitioner`](crate::partitions::Partitioner), at most 255 bytes.
    pub partitioner: String,
    /// How many stores there are. The first one has the number 1.
    pub stores: u32,
    /// Which of them have which partitions.
    pub runs: Vec<Run>,
}

impl StoreFile {
    pub fn encode(&self, store_no: u32) -> Vec<u8> {
        let header = FileHeader {
            kind: FileKind::Store,
            file_no: 0,
            marker: [0; 8],
            store_no,
        };
        let mut out = header.encode().to_vec();
        out.extend_from_slice(&self.layout.database_id);
        out.extend_from_slice(&self.layout.hash_secret);
        write_name(&mut out, &self.layout.partitioner);
        out.extend_from_slice(&self.layout.stores.to_le_bytes());
        write_count(&mut out, self.layout.runs.len());
        for run in &self.layout.runs {
            out.extend_from_slice(&run.store_no.to_le_bytes());
            out.extend_from_slice(&run.count.to_le_bytes());
        }
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.next_collection.0.to_le_bytes());
        out.extend_from_slice(&self.deleted.to_le_bytes());
        write_count(&mut out, self.collections.len());
        for collection in &self.collections {
            out.extend_from_slice(&collection.number.0.to_le_bytes());
            out.push(match (collection.keys, collection.is_closing) {
                (Keys::Plain, false) => 0,
                (Keys::WithPartition, false) => 1,
                (Keys::Plain, true) => 2,
                (Keys::WithPartition, true) => 3,
            });
            write_name(&mut out, &collection.name);
        }
        let checksum = crc32fast::hash(&out[HEADER..]);
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Also gives the number of the store that the file belongs to.
    pub fn read(bytes: &[u8]) -> Result<(u32, Self), Problem> {
        let store_no = bytes.get(32..36).ok_or(SHORT)?;
        let store_no = u32::from_le_bytes(store_no.try_into().expect("4 bytes"));
        FileHeader::read(bytes, FileKind::Store, 0, store_no)?;
        let checked = bytes.len().checked_sub(4).filter(|end| *end >= HEADER);
        let (checked, checksum) = bytes[HEADER..].split_at(checked.ok_or(SHORT)? - HEADER);
        if checksum != crc32fast::hash(checked).to_le_bytes() {
            return Err("the checksum is wrong");
        }
        let mut input = Input(checked);
        let database_id = input.array().ok_or(SHORT)?;
        let hash_secret = input.array().ok_or(SHORT)?;
        let partitioner = read_name(&mut input)?.to_owned();
        let stores = input.u32().ok_or(SHORT)?;
        let mut runs = Vec::new();
        for _ in 0..input.u32().ok_or(SHORT)? {
            runs.push(Run {
                store_no: input.u32().ok_or(SHORT)?,
                count: input.u32().ok_or(SHORT)?,
            });
        }
        let version = input.u64().ok_or(SHORT)?;
        let next_collection = CollectionNo(input.u32().ok_or(SHORT)?);
        let deleted = input.u64().ok_or(SHORT)?;
        let mut collections = Vec::new();
        for _ in 0..input.u32().ok_or(SHORT)? {
            let number = CollectionNo(input.u32().ok_or(SHORT)?);
            let (keys, is_closing) = match input.array().ok_or(SHORT)? {
                [0] => (Keys::Plain, false),
                [1] => (Keys::WithPartition, false),
                [2] => (Keys::Plain, true),
                [3] => (Keys::WithPartition, true),
                _ => return Err("a collection has keys of a kind that nobody knows"),
            };
            let name = read_name(&mut input)?;
            check_name(name)?;
            let mut entry = Entry::new(number, keys, name);
            entry.is_closing = is_closing;
            collections.push(entry);
        }
        if !input.0.is_empty() {
            return Err("the file is too long");
        }
        let has = |store_no| (1..=stores).contains(&store_no);
        if !has(store_no) {
            return Err("the number of the store makes no sense");
        }
        let count: u64 = runs.iter().map(|run| u64::from(run.count)).sum();
        if count != Partition::COUNT as u64
            || !runs.iter().all(|run| run.count > 0 && has(run.store_no))
            || !runs.is_sorted_by(|a, b| a.store_no != b.store_no)
        {
            return Err("it makes no sense who has which partitions");
        }
        // Every number that was given out is in the list, or its collection was deleted.
        let others = u64::from(next_collection.0).checked_sub(collections.len() as u64 + 1);
        let names: HashSet<_> = collections.iter().map(|one| &one.name).collect();
        if !collections.is_sorted_by(|a, b| a.number < b.number)
            || collections
                .last()
                .is_some_and(|last| last.number >= next_collection)
            || names.len() < collections.len()
            || others != Some(deleted)
        {
            return Err("the list of collections makes no sense");
        }
        let file = Self {
            layout: Layout {
                database_id,
                hash_secret,
                partitioner,
                stores,
                runs,
            },
            version,
            next_collection,
            deleted,
            collections,
        };
        Ok((store_no, file))
    }
}

const SHORT: Problem = "the file is too short";

fn write_count(out: &mut Vec<u8>, count: usize) {
    let count = u32::try_from(count).expect("all of these numbers are limited");
    out.extend_from_slice(&count.to_le_bytes());
}

/// Nobody makes a name with more than 255 bytes.
fn write_name(out: &mut Vec<u8>, name: &str) {
    out.push(u8::try_from(name.len()).expect("names are short"));
    out.extend_from_slice(name.as_bytes());
}

fn read_name<'a>(input: &mut Input<'a>) -> Result<&'a str, Problem> {
    let [length] = input.array().ok_or(SHORT)?;
    let name = input.take(length.into()).ok_or(SHORT)?;
    str::from_utf8(name).map_err(|_| "a name is not text")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collection(number: u32, keys: Keys, name: &str) -> Entry {
        Entry::new(CollectionNo(number), keys, name)
    }

    fn closing(mut collection: Entry) -> Entry {
        collection.is_closing = true;
        collection
    }

    fn example() -> StoreFile {
        let run = |store_no, count| Run { store_no, count };
        StoreFile {
            layout: Layout {
                database_id: [1; 16],
                hash_secret: [2; 16],
                partitioner: "hash".to_owned(),
                stores: 4,
                runs: vec![run(4, 65_000), run(1, 535), run(4, 1)],
            },
            version: 3,
            next_collection: CollectionNo(8),
            deleted: 3,
            collections: vec![
                collection(2, Keys::Plain, &("é".repeat(127) + "a")),
                closing(collection(4, Keys::Plain, "a")),
                collection(5, Keys::WithPartition, "with spaces, and Ü"),
                closing(collection(6, Keys::WithPartition, "b")),
            ],
        }
    }

    #[test]
    fn the_store_file_is_checked() {
        let store = example();
        let bytes = store.encode(4);
        let layout = 32 + (1 + 4) + 4 + (4 + 3 * 8);
        let names = 255 + 1 + 19 + 1;
        let collections = 8 + 4 + 8 + 4 + 4 * (4 + 1 + 1) + names;
        assert_eq!(bytes.len(), HEADER + layout + collections + 4);
        assert_eq!(StoreFile::read(&bytes), Ok((4, store)));
        for bit in 0..bytes.len() * 8 {
            let mut bad = bytes.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(StoreFile::read(&bad).is_err());
        }
        for cut in 0..bytes.len() {
            assert!(StoreFile::read(&bytes[..cut]).is_err());
        }
    }

    /// Every partition has exactly one store, and all of these stores are there.
    #[test]
    fn stores_and_partitions_have_to_make_sense() {
        for (stores, runs, is_good) in [
            (4, &[(1, 1), (4, 65_535)][..], true),
            // Most of them can have nothing.
            (4, &[(1, 65_536)], true),
            (9, &[(9, 65_536)], true),
            // This is the file of a store that does not exist.
            (0, &[], false),
            (3, &[(1, 65_536)], false),
            // Some partitions have no store, or there are too many.
            (4, &[], false),
            (4, &[(1, 1), (4, 65_534)], false),
            (4, &[(1, 1), (4, 65_536)], false),
            (4, &[(1, u32::MAX), (4, 65_537)], false),
            // This store does not exist.
            (4, &[(1, 1), (5, 65_535)], false),
            (4, &[(0, 1), (1, 65_535)], false),
            // Nobody writes it down like this.
            (4, &[(1, 65_536), (4, 0)], false),
            (4, &[(1, 1), (1, 65_535)], false),
        ] {
            let mut store = example();
            store.layout.stores = stores;
            let runs = runs.iter();
            let runs = runs.map(|&(store_no, count)| Run { store_no, count });
            store.layout.runs = runs.collect();
            let result = StoreFile::read(&store.encode(4));
            assert_eq!(result.is_ok(), is_good, "{:?}", store.layout);
        }
        // There is no store with this number.
        assert!(StoreFile::read(&example().encode(0)).is_err());
    }

    #[test]
    fn collections_have_to_make_sense() {
        let one = collection(2, Keys::Plain, "one");
        for (other, is_good) in [
            (collection(3, Keys::Plain, "two"), true),
            // The same number or name twice, or a number that somebody else will get.
            (collection(2, Keys::Plain, "two"), false),
            (collection(1, Keys::Plain, "two"), false),
            (collection(3, Keys::WithPartition, "one"), false),
            (collection(8, Keys::Plain, "two"), false),
            // Nobody can create these.
            (collection(3, Keys::Plain, ""), false),
            (collection(3, Keys::Plain, "a\nb"), false),
        ] {
            let mut store = example();
            store.collections = vec![one.clone(), other];
            store.deleted = 5;
            assert_eq!(StoreFile::read(&store.encode(4)).is_ok(), is_good);
        }
        // Each number was given to a collection that is there or was deleted.
        for (next, deleted, is_good) in [
            (8, 3, true),
            (9, 4, true),
            (8, 2, false),
            (8, 4, false),
            (7, 3, false),
            (8, u64::MAX, false),
            (0, 0, false),
            (0, u64::MAX, false),
        ] {
            let mut store = example();
            (store.next_collection, store.deleted) = (CollectionNo(next), deleted);
            let result = StoreFile::read(&store.encode(4));
            assert_eq!(result.is_ok(), is_good, "{next} {deleted}");
        }
    }

    /// The checksum is right, so these are from a newer version, or from somebody else.
    #[test]
    fn collections_that_nobody_knows_are_refused() {
        let mut store = example();
        store.collections = vec![collection(1, Keys::Plain, "ab")];
        store.deleted = 6;
        let good = store.encode(1);
        let keys = good.len() - 4 - 2 - 1 - 1;
        for (at, byte, is_good) in [
            (keys, 0, true),
            (keys, 1, true),
            (keys, 2, true),
            (keys, 3, true),
            (keys, 4, false),
            (keys, 0xFF, false),
            (keys + 1, 1, false),
            (keys + 2, 0xFF, false),
        ] {
            let mut bytes = good.clone();
            bytes[at] = byte;
            let end = bytes.len() - 4;
            let checksum = crc32fast::hash(&bytes[HEADER..end]);
            bytes[end..].copy_from_slice(&checksum.to_le_bytes());
            assert_eq!(StoreFile::read(&bytes).is_ok(), is_good, "{at} {byte}");
        }
    }
}
