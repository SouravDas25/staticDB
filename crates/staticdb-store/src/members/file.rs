//! The `STORE` file: which store this is, and which others belong to the database. Its layout is
//! described under "File formats" in the design document.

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

/// Which stores belong to a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Members {
    /// The list with the highest version is right. 0 means that the database is still being
    /// made.
    pub version: u64,
    /// The number of the next store that is added.
    pub next_no: u32,
    /// The number and the random id of each store.
    pub stores: Vec<(u32, StoreId)>,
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
        out.push(u8::try_from(self.partitioner.len()).expect("the name is short"));
        out.extend_from_slice(self.partitioner.as_bytes());
        let checksum = crc32fast::hash(&out[HEADER..]);
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Also gives the number of the store that the file belongs to.
    pub fn read(bytes: &[u8]) -> Result<(u32, Self), Problem> {
        const SHORT: Problem = "the file is too short";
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
        let [length] = input.array().ok_or(SHORT)?;
        let partitioner = input.take(length.into()).ok_or(SHORT)?;
        let partitioner = str::from_utf8(partitioner).map_err(|_| "a name is not text")?;
        if !input.0.is_empty() {
            return Err("the file is too long");
        }
        if !stores.is_sorted_by(|(a, _), (b, _)| a < b)
            || stores.last().is_none_or(|(last, _)| *last >= next_no)
        {
            return Err("the list of stores makes no sense");
        }
        let members = Members {
            version,
            next_no,
            stores,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_file_is_checked() {
        let store = StoreFile {
            database_id: [1; 16],
            hash_secret: [2; 16],
            members: Members {
                version: 3,
                next_no: 9,
                stores: vec![(1, [3; 16]), (4, [4; 16])],
            },
            partitioner: "hash".to_owned(),
        };
        let bytes = store.encode(4);
        assert_eq!(bytes.len(), HEADER + 48 + 2 * 20 + 1 + 4 + 4);
        assert_eq!(StoreFile::read(&bytes), Ok((4, store.clone())));
        for bad in [vec![], vec![(9, [3; 16])], vec![(4, [3; 16]), (4, [4; 16])]] {
            let mut store = store.clone();
            store.members.stores = bad;
            assert!(StoreFile::read(&store.encode(4)).is_err());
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
}
