//! Which partition a key is in, and which store has each partition.

use staticdb_types::{Error, KeyHasher, Partition};

/// Says which partition a partition key is in. It has to give the same answer for ever, or
/// nobody could find a key again. So it is chosen when a database is made, and the `STORE` files
/// have its name.
pub(crate) trait Partitioner: Send + Sync {
    fn partition(&self, partition_key: &[u8]) -> Partition;
}

/// The name of the one that new databases get. Another way to divide the keys needs another name.
pub(crate) const FOR_NEW: &str = "hash";

/// The one with this name, for a database with this secret. There is none if a newer version of
/// `StaticDB` made the database.
pub(crate) fn with_name(name: &str, hash_secret: [u8; 16]) -> Option<Box<dyn Partitioner>> {
    match name {
        "hash" => Some(Box::new(ByHash(KeyHasher::new(hash_secret)))),
        _ => None,
    }
}

/// The partition is how the hash of the partition key starts. The disks sort by the same hash, so
/// all of a partition is together in every table.
struct ByHash(KeyHasher);

impl Partitioner for ByHash {
    fn partition(&self, partition_key: &[u8]) -> Partition {
        Partition::of(self.0.hash_field(partition_key))
    }
}

/// Partitions that are next to each other and have the same store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    pub store_no: u32,
    pub count: u32,
}

/// Which store has each partition. That never changes.
pub(crate) struct Table {
    partitioner: Box<dyn Partitioner>,
    /// For each partition a place in the list of stores, unless its store is missing.
    stores: Vec<Option<u16>>,
    /// One store has all partitions, so there is nothing to find.
    has_one_run: bool,
}

impl Table {
    /// The runs have all partitions in order. `there` are the numbers of the stores that are there.
    pub fn new(partitioner: Box<dyn Partitioner>, runs: &[Run], there: &[u32]) -> Self {
        let mut stores = Vec::with_capacity(Partition::COUNT);
        for run in runs {
            let at = there.iter().position(|number| *number == run.store_no);
            let at = at.map(|at| u16::try_from(at).expect("there are few folders"));
            stores.extend((0..run.count).map(|_| at));
        }
        Self {
            partitioner,
            stores,
            has_one_run: runs.len() == 1,
        }
    }

    pub fn partition(&self, partition_key: &[u8]) -> Partition {
        self.partitioner.partition(partition_key)
    }

    /// The store that has everything with this partition key, as a place in the list of stores.
    pub fn find(&self, partition_key: &[u8]) -> Result<usize, Error> {
        // Hashing a long key takes a while.
        let partition = match self.has_one_run {
            true => Partition(0),
            false => self.partition(partition_key),
        };
        let store = self.stores[usize::from(partition.0)];
        store.map(usize::from).ok_or(Error::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::{ODD_GROUP, all_kinds_of_keys, in_group, odd_key};

    /// All objects with the same partition key have the same partition, whatever the rest of the key
    /// is. The disk sorts by the same hash, so they are next to each other there.
    #[test]
    fn a_partition_key_has_all_of_its_objects_together() {
        let secret = [5; 16];
        let partitioner = with_name(FOR_NEW, secret).unwrap();
        let disk = KeyHasher::new(secret);
        let mut seen = std::collections::BTreeSet::new();
        for field in all_kinds_of_keys().iter().filter(|key| key.len() < 65_000) {
            let partition = partitioner.partition(field);
            seen.insert(partition);
            for rest in [&b""[..], b"\0\0\0\0", b"\x01\0\0\0key", ODD_GROUP] {
                let hash = disk.hash(&in_group(field, rest));
                assert_eq!(partition, Partition::of(hash));
            }
        }
        assert!(seen.len() > 500, "{}", seen.len());
        // With another secret, the partitions are others.
        let other = with_name(FOR_NEW, [6; 16]).unwrap();
        let same = (0..100).filter(|number| {
            let key = odd_key(*number);
            other.partition(&key) == partitioner.partition(&key)
        });
        assert!(same.count() < 5);
        for unknown in ["", "Hash", "hash2", "ranges"] {
            assert!(with_name(unknown, secret).is_none());
        }
    }

    /// The key is the number of the partition.
    struct ByNumber;

    impl Partitioner for ByNumber {
        fn partition(&self, partition_key: &[u8]) -> Partition {
            Partition(u16::from_le_bytes(partition_key.try_into().unwrap()))
        }
    }

    #[test]
    fn every_partition_has_the_store_of_its_run() {
        let run = |store_no, count| Run { store_no, count };
        let runs = [run(3, 100), run(1, 1), run(7, 65_000), run(3, 435)];
        let table = Table::new(Box::new(ByNumber), &runs, &[1, 3]);
        for (partition, store) in [
            (0_u16, Some(1)),
            (99, Some(1)),
            (100, Some(0)),
            // This one is missing.
            (101, None),
            (65_100, None),
            (65_101, Some(1)),
            (65_535, Some(1)),
        ] {
            match table.find(&partition.to_le_bytes()) {
                Ok(found) => assert_eq!(Some(found), store),
                Err(error) => assert!(store.is_none() && matches!(error, Error::Unavailable)),
            }
        }
    }

    /// The partitioner is not even asked. It could not say anything about this key.
    #[test]
    fn a_single_store_is_found_without_a_hash() {
        let run = |store_no, count| Run { store_no, count };
        let all = Table::new(Box::new(ByNumber), &[run(1, 65_536)], &[1]);
        assert!(matches!(all.find(b"no number"), Ok(0)));
        // It is not enough that no other store is there.
        let runs = [run(1, 1), run(2, 65_535)];
        let some = Table::new(Box::new(ByNumber), &runs, &[1]);
        assert!(matches!(some.find(&[0, 0]), Ok(0)));
        assert!(matches!(some.find(&[1, 0]), Err(Error::Unavailable)));
    }
}
