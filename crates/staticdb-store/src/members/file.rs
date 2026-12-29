//! The `STORE` file: which store this is, how the data is spread over all of them, and which
//! collections there are. Its bytes are described under "File formats" in the design document.

use std::collections::HashSet;

use crate::collections::{CollectionNo, Entry, Holds, KeyField, KeyType, Kind, check_name};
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
    /// How many collections were ever deleted. The first one had the number 1, and whichever is not in
    /// the list any more was deleted.
    pub fn deleted(&self) -> u64 {
        u64::from(self.next_collection.0) - 1 - self.collections.len() as u64
    }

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
        write_count(&mut out, self.collections.len());
        for collection in &self.collections {
            out.extend_from_slice(&collection.number.0.to_le_bytes());
            let kind = &collection.kind;
            out.push(
                (u8::from(kind.holds == Holds::Files) * HOLDS_FILES)
                    | (u8::from(collection.is_closing) * IS_CLOSING)
                    | (u8::from(kind.partition_key.is_some()) * HAS_PARTITION_KEY),
            );
            write_name(&mut out, &collection.name);
            for field in kind.partition_key.iter().chain([&kind.id]) {
                out.push(match field.ty {
                    KeyType::Text => 0,
                    KeyType::Number => 1,
                    KeyType::Bytes => 2,
                });
                write_name(&mut out, &field.name);
            }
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
        let mut collections = Vec::new();
        for _ in 0..input.u32().ok_or(SHORT)? {
            let number = CollectionNo(input.u32().ok_or(SHORT)?);
            let [flags] = input.array().ok_or(SHORT)?;
            if flags > HOLDS_FILES | IS_CLOSING | HAS_PARTITION_KEY {
                return Err("a collection is of a kind that nobody knows");
            }
            let name = read_name(&mut input)?;
            let partition_key = flags & HAS_PARTITION_KEY != 0;
            let partition_key = partition_key.then(|| read_field(&mut input)).transpose()?;
            let kind = Kind {
                holds: match flags & HOLDS_FILES {
                    0 => Holds::Objects,
                    _ => Holds::Files,
                },
                partition_key,
                id: read_field(&mut input)?,
            };
            check_name(name)?;
            kind.check()?;
            let mut entry = Entry::new(number, kind, name);
            entry.is_closing = flags & IS_CLOSING != 0;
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
        let names: HashSet<_> = collections.iter().map(|one| &one.name).collect();
        if !collections.is_sorted_by(|a, b| a.number < b.number)
            || collections
                .last()
                .is_some_and(|last| last.number >= next_collection)
            || names.len() < collections.len()
            // There cannot be more of them than numbers that were given out.
            || collections.len() >= next_collection.0 as usize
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
            collections,
        };
        Ok((store_no, file))
    }
}

const SHORT: Problem = "the file is too short";

/// What the byte with the flags of a collection can have.
const HOLDS_FILES: u8 = 1;
const IS_CLOSING: u8 = 2;
const HAS_PARTITION_KEY: u8 = 4;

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

fn read_field(input: &mut Input<'_>) -> Result<KeyField, Problem> {
    let ty = match input.array().ok_or(SHORT)? {
        [0] => KeyType::Text,
        [1] => KeyType::Number,
        [2] => KeyType::Bytes,
        _ => return Err("a key has a type that nobody knows"),
    };
    let name = read_name(input)?.into();
    Ok(KeyField { name, ty })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::testing::{all_kinds, kind};

    fn collection(number: u32, kind: Kind, name: &str) -> Entry {
        Entry::new(CollectionNo(number), kind, name)
    }

    fn plain() -> Kind {
        kind(None, KeyType::Text)
    }

    fn grouped() -> Kind {
        kind(Some(KeyType::Text), KeyType::Number)
    }

    fn files() -> Kind {
        Kind {
            holds: Holds::Files,
            ..kind(Some(KeyType::Bytes), KeyType::Text)
        }
    }

    fn named(partition_key: &str, id: &str) -> Kind {
        let field = |name: &str| KeyField {
            name: name.into(),
            ty: KeyType::Text,
        };
        Kind {
            holds: Holds::Objects,
            partition_key: Some(field(partition_key)),
            id: field(id),
        }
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
            collections: vec![
                collection(2, plain(), &("é".repeat(127) + "a")),
                closing(collection(4, plain(), "a")),
                collection(5, grouped(), "with spaces, and Ü"),
                closing(collection(6, files(), "b")),
            ],
        }
    }

    #[test]
    fn the_store_file_is_checked() {
        let store = example();
        let bytes = store.encode(4);
        let layout = 32 + (1 + 4) + 4 + (4 + 3 * 8);
        let names = 255 + 1 + 19 + 1;
        // Each has an ID, and two of them have a partition key.
        let fields = 4 * (1 + 1 + 2) + 2 * (1 + 1 + 4);
        let collections = 8 + 4 + 4 + 4 * (4 + 1 + 1) + names + fields;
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
        let one = collection(2, plain(), "one");
        for (other, is_good) in [
            (collection(3, plain(), "two"), true),
            // The same number or name twice, or a number that somebody else will get.
            (collection(2, plain(), "two"), false),
            (collection(1, plain(), "two"), false),
            (collection(3, grouped(), "one"), false),
            (collection(8, plain(), "two"), false),
            // Nobody can create these.
            (collection(3, plain(), ""), false),
            (collection(3, plain(), "a\nb"), false),
            // The names of the keys follow the same rules.
            (collection(3, named("user", "id"), "two"), true),
            (collection(3, named("two", "two "), "two"), true),
            (collection(3, named(&"x".repeat(255), "id"), "two"), true),
            (collection(3, named("id", "id"), "two"), false),
            (collection(3, named("", "id"), "two"), false),
            (collection(3, named("user", ""), "two"), false),
            (collection(3, named("a\nb", "id"), "two"), false),
            (collection(3, named("user", "a\nb"), "two"), false),
        ] {
            let mut store = example();
            store.collections = vec![one.clone(), other];
            assert_eq!(StoreFile::read(&store.encode(4)).is_ok(), is_good);
        }
        // The next number says how many were deleted.
        for (next, deleted) in [
            (0, None),
            (4, None),
            (7, Some(2)),
            (8, Some(3)),
            (9, Some(4)),
        ] {
            let mut store = example();
            store.next_collection = CollectionNo(next);
            let read = StoreFile::read(&store.encode(4)).ok();
            assert_eq!(read.map(|(_, file)| file.deleted()), deleted, "{next}");
        }
    }

    /// Whatever a collection can be, the file says it.
    #[test]
    fn every_kind_of_collection_can_be_saved() {
        let mut store = example();
        let all = (1..).zip(all_kinds());
        let all = all.map(|(number, kind)| collection(number, kind, &format!("name{number}")));
        store.collections = all.collect();
        store.next_collection = CollectionNo(25);
        for is_closing in [false, true] {
            for one in &mut store.collections {
                one.is_closing = is_closing != (one.number.0 % 5 == 0);
            }
            let bytes = store.encode(2);
            assert_eq!(StoreFile::read(&bytes), Ok((2, store.clone())));
        }
        assert_eq!(store.collections.len(), 24);
    }

    /// The bytes of a collection never change.
    #[test]
    fn collections_that_nobody_knows_are_refused() {
        let mut store = example();
        store.collections = vec![closing(collection(1, files(), "ab"))];
        let good = store.encode(1);
        let end = good.len() - 4;
        let expected = b"\x01\0\0\0\x07\x02ab\x02\x04user\0\x02id";
        let start = end - expected.len();
        assert_eq!(good[start..end], expected[..]);
        let (flags, name, partition_key, id) = (start + 4, start + 5, start + 8, start + 14);
        // The checksum is right, so these are from a newer version, or from somebody else.
        for (at, byte, is_good) in [
            (flags, 4, true),
            (flags, 5, true),
            (flags, 6, true),
            // Now what comes after the partition key is too much.
            (flags, 3, false),
            (flags, 8, false),
            (flags, 7 + 8, false),
            (flags, 7 + 0x80, false),
            (flags, 0xFF, false),
            (name, 1, false),
            (name + 1, 0xFF, false),
            (partition_key, 0, true),
            (partition_key, 1, true),
            (partition_key, 3, false),
            (partition_key, 0xFF, false),
            (partition_key + 1, 3, false),
            (partition_key + 2, 0xFF, false),
            (id, 1, true),
            (id, 2, true),
            (id, 3, false),
            (id, 0xFF, false),
            (id + 1, 1, false),
            (id + 1, 3, false),
            (id + 2, 0xFF, false),
        ] {
            let mut bytes = good.clone();
            bytes[at] = byte;
            let checksum = crc32fast::hash(&bytes[HEADER..end]);
            bytes[end..].copy_from_slice(&checksum.to_le_bytes());
            assert_eq!(StoreFile::read(&bytes).is_ok(), is_good, "{at} {byte}");
        }
    }
}
