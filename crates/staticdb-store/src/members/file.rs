//! The `STORE` file: which store this is, which others belong to the database, and which collections
//! there are. Its layout is described under "File formats" in the design document.

use std::collections::HashSet;

use crate::collections::{CollectionNo, Entry, Keys, check_name};
use staticdb_files::{FileHeader, FileKind, HEADER};
use staticdb_types::{Input, Problem};

/// The contents of the `STORE` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreFile {
    pub database_id: [u8; 16],
    pub hash_secret: [u8; 16],
    pub members: Members,
    /// The name of the [`Partitioner`](crate::partitions::Partitioner), at most 255 bytes.
    pub partitioner: String,
}

/// Which stores belong to a database, and which collections it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Members {
    /// The list with the highest version is right. 0 means that the database is still being
    /// made.
    pub version: u64,
    /// The number of the next store that is added.
    pub next_no: u32,
    /// The number and the random id of each store.
    pub stores: Vec<(u32, StoreId)>,
    /// The number of the next collection.
    pub next_collection: CollectionNo,
    /// In the order of their numbers.
    pub collections: Vec<Entry>,
}

/// Random bytes that tell a store from any other.
pub(crate) type StoreId = [u8; 16];

impl StoreFile {
    /// Whether this store is in the list.
    pub fn has(&self, store_no: u32) -> bool {
        let mut stores = self.members.stores.iter();
        stores.any(|(number, _)| *number == store_no)
    }

    pub fn encode(&self, store_no: u32) -> Vec<u8> {
        let header = FileHeader {
            kind: FileKind::Store,
            file_no: 0,
            marker: [0; 8],
            store_no,
        };
        let mut out = header.encode().to_vec();
        out.extend_from_slice(&self.database_id);
        out.extend_from_slice(&self.hash_secret);
        out.extend_from_slice(&self.members.version.to_le_bytes());
        out.extend_from_slice(&self.members.next_no.to_le_bytes());
        out.extend_from_slice(
            &u32::try_from(self.members.stores.len())
                .expect("there are few stores")
                .to_le_bytes(),
        );
        for (number, id) in &self.members.stores {
            out.extend_from_slice(&number.to_le_bytes());
            out.extend_from_slice(id);
        }
        write_name(&mut out, &self.partitioner);
        let collections = &self.members.collections;
        let count = u32::try_from(collections.len()).expect("their number is limited");
        out.extend_from_slice(&self.members.next_collection.0.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        for collection in collections {
            out.extend_from_slice(&collection.number.0.to_le_bytes());
            out.push(match collection.keys {
                Keys::Plain => 0,
                Keys::WithPartition => 1,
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
        let version = input.u64().ok_or(SHORT)?;
        let next_no = input.u32().ok_or(SHORT)?;
        let count = input.u32().ok_or(SHORT)?;
        let mut stores = Vec::new();
        for _ in 0..count {
            stores.push((input.u32().ok_or(SHORT)?, input.array().ok_or(SHORT)?));
        }
        let partitioner = read_name(&mut input)?;
        let next_collection = CollectionNo(input.u32().ok_or(SHORT)?);
        let count = input.u32().ok_or(SHORT)?;
        let mut collections = Vec::new();
        for _ in 0..count {
            let number = CollectionNo(input.u32().ok_or(SHORT)?);
            let keys = match input.array().ok_or(SHORT)? {
                [0] => Keys::Plain,
                [1] => Keys::WithPartition,
                _ => return Err("a collection has keys of a kind that nobody knows"),
            };
            let name = read_name(&mut input)?;
            check_name(name)?;
            collections.push(Entry {
                number,
                keys,
                name: name.into(),
            });
        }
        if !input.0.is_empty() {
            return Err("the file is too long");
        }
        if !stores.is_sorted_by(|(a, _), (b, _)| a < b)
            || stores.last().is_none_or(|(last, _)| *last >= next_no)
        {
            return Err("the list of stores makes no sense");
        }
        let names: HashSet<_> = collections.iter().map(|one| &one.name).collect();
        if !collections.is_sorted_by(|a, b| a.number < b.number)
            || collections
                .last()
                .is_some_and(|last| last.number >= next_collection)
            || names.len() < collections.len()
        {
            return Err("the list of collections makes no sense");
        }
        let members = Members {
            version,
            next_no,
            stores,
            next_collection,
            collections,
        };
        let store = Self {
            database_id,
            hash_secret,
            members,
            partitioner: partitioner.to_owned(),
        };
        Ok((store_no, store))
    }
}

const SHORT: Problem = "the file is too short";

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
        Entry {
            number: CollectionNo(number),
            keys,
            name: name.into(),
        }
    }

    #[test]
    fn the_store_file_is_checked() {
        let longest = "é".repeat(127) + "a";
        let store = StoreFile {
            database_id: [1; 16],
            hash_secret: [2; 16],
            members: Members {
                version: 3,
                next_no: 9,
                stores: vec![(1, [3; 16]), (4, [4; 16])],
                next_collection: CollectionNo(6),
                collections: vec![
                    collection(2, Keys::Plain, &longest),
                    collection(5, Keys::WithPartition, "with spaces, and Ü"),
                ],
            },
            partitioner: "hash".to_owned(),
        };
        let bytes = store.encode(4);
        let collections = 4 + 4 + (4 + 1 + 1 + 255) + (4 + 1 + 1 + 19);
        assert_eq!(bytes.len(), HEADER + 48 + 2 * 20 + 1 + 4 + collections + 4);
        assert_eq!(StoreFile::read(&bytes), Ok((4, store.clone())));
        for bad in [vec![], vec![(9, [3; 16])], vec![(4, [3; 16]), (4, [4; 16])]] {
            let mut store = store.clone();
            store.members.stores = bad;
            assert!(StoreFile::read(&store.encode(4)).is_err());
        }
        let one = collection(2, Keys::Plain, "one");
        for (other, is_good) in [
            (collection(3, Keys::Plain, "two"), true),
            // The same number or name twice, or a number that somebody else will get.
            (collection(2, Keys::Plain, "two"), false),
            (collection(1, Keys::Plain, "two"), false),
            (collection(3, Keys::WithPartition, "one"), false),
            (collection(6, Keys::Plain, "two"), false),
            // Nobody can create these.
            (collection(3, Keys::Plain, ""), false),
            (collection(3, Keys::Plain, "a\nb"), false),
        ] {
            let mut store = store.clone();
            store.members.collections = vec![one.clone(), other];
            assert_eq!(StoreFile::read(&store.encode(4)).is_ok(), is_good);
        }
        for bit in 0..bytes.len() * 8 {
            let mut bad = bytes.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(StoreFile::read(&bad).is_err());
        }
        for cut in 0..bytes.len() {
            assert!(StoreFile::read(&bytes[..cut]).is_err());
        }
    }

    /// The checksum is right, so these are from a newer version, or from somebody else.
    #[test]
    fn collections_that_nobody_knows_are_refused() {
        let store = StoreFile {
            database_id: [1; 16],
            hash_secret: [2; 16],
            members: Members {
                version: 3,
                next_no: 2,
                stores: vec![(1, [3; 16])],
                next_collection: CollectionNo(2),
                collections: vec![collection(1, Keys::Plain, "ab")],
            },
            partitioner: "hash".to_owned(),
        };
        let good = store.encode(1);
        let keys = good.len() - 4 - 2 - 1 - 1;
        for (at, byte, is_good) in [
            (keys, 0, true),
            (keys, 1, true),
            (keys, 2, false),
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
