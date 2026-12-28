//! Which partition a key is in, and which store has each partition.

use std::ops::RangeInclusive;
use std::sync::Arc;

use crate::problems::{in_store, wrong};
use staticdb_types::{Error, KeyHasher, Partition, Territory};

/// Says which partition a partition key is in. It has to give the same answer for ever, or
/// nobody could find a key again. So it is chosen when a database is made, and the `STORE` files
/// have its name.
pub(crate) trait Partitioner: Send + Sync {
    /// Another way to divide the keys needs another name.
    fn name(&self) -> &'static str;
    fn partition(&self, partition_key: &[u8]) -> Partition;
}

/// The one for a new database with this secret.
pub(crate) fn for_new(hash_secret: [u8; 16]) -> Box<dyn Partitioner> {
    Box::new(ByHash(KeyHasher::new(hash_secret)))
}

/// The one with this name, for a database with this secret. There is none if a newer version of
/// `StaticDB` made the database.
pub(crate) fn with_name(name: &str, hash_secret: [u8; 16]) -> Option<Box<dyn Partitioner>> {
    match name {
        ByHash::NAME => Some(for_new(hash_secret)),
        _ => None,
    }
}

/// The partition is how the hash of the partition key starts. The disks sort by the same hash, so
/// all of a partition is together in every table. What moves between stores relies on that.
struct ByHash(KeyHasher);

impl ByHash {
    const NAME: &str = "hash";
}

impl Partitioner for ByHash {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn partition(&self, partition_key: &[u8]) -> Partition {
        Partition::of(self.0.hash_field(partition_key))
    }
}

/// Which store has each partition. It is only a copy of what the stores say themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    /// For each partition a place in the list of stores, or [`NOBODY`].
    stores: Box<[u16]>,
    /// It is another one after every change.
    version: u64,
}

/// The store that has the partition is missing.
const NOBODY: u16 = u16::MAX;

impl Table {
    /// Puts together what each store has, given with its number. Every partition has to be in
    /// exactly one store, as a whole, unless one is missing.
    pub fn new(
        stores: impl Iterator<Item = (u32, Arc<Territory>)>,
        is_complete: bool,
    ) -> Result<Self, Error> {
        let mut table = vec![NOBODY; Partition::COUNT].into_boxed_slice();
        for (at, (number, territory)) in stores.enumerate() {
            let at = place(at)?;
            for range in territory.own.iter() {
                let Some(partitions) = range.partitions() else {
                    let problem = "the store has only a part of a partition";
                    return Err(in_store(wrong(problem), number));
                };
                for store in &mut table[indexes(partitions)] {
                    if *store != NOBODY {
                        let problem = "another store has some of the same partitions";
                        return Err(in_store(wrong(problem), number));
                    }
                    *store = at;
                }
            }
        }
        if is_complete && table.contains(&NOBODY) {
            return Err(wrong("no store has some of the partitions"));
        }
        Ok(Self {
            stores: table,
            version: 0,
        })
    }

    /// The store that has this partition, as a place in the list of stores.
    pub fn find(&self, partition: Partition) -> Result<usize, Error> {
        match self.stores[usize::from(partition.0)] {
            NOBODY => Err(Error::Unavailable),
            store => Ok(store.into()),
        }
    }

    /// Notes that this store has these partitions from now on.
    pub fn give(&mut self, partitions: RangeInclusive<u16>, store: usize) {
        let store = place(store).expect("the table was made with this store");
        self.stores[indexes(partitions)].fill(store);
        self.version += 1;
    }

    pub const fn version(&self) -> u64 {
        self.version
    }
}

fn place(at: usize) -> Result<u16, Error> {
    let place = u16::try_from(at).ok().filter(|place| *place != NOBODY);
    place.ok_or(Error::Invalid("there are too many folders"))
}

fn indexes(partitions: RangeInclusive<u16>) -> RangeInclusive<usize> {
    usize::from(*partitions.start())..=usize::from(*partitions.end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::{ODD_GROUP, Random, all_kinds_of_keys, in_group, odd_key};
    use staticdb_types::{HashRange, KeyHash, Ranges};

    /// What a store has, as the numbers of its partitions.
    fn territory(partitions: &[(u16, u16)]) -> Arc<Territory> {
        let all = partitions.iter().flat_map(|&(first, last)| first..=last);
        Arc::new(Territory::new(all.map(Partition).collect()))
    }

    fn table(stores: &[Arc<Territory>], is_complete: bool) -> Result<Table, Error> {
        Table::new((1..).zip(stores.iter().cloned()), is_complete)
    }

    /// The store finds a partition with the partition key, and the disk sorts by the whole key.
    /// Both have to mean the same place, or keys would be looked for on the wrong disk.
    #[test]
    fn partitioner_and_disk_agree_on_every_key() {
        let secret = [5; 16];
        let (partitioner, disk) = (for_new(secret), KeyHasher::new(secret));
        let same = with_name(partitioner.name(), secret).unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for field in all_kinds_of_keys().iter().filter(|key| key.len() < 65_000) {
            let partition = partitioner.partition(field);
            assert_eq!(same.partition(field), partition);
            seen.insert(partition);
            for rest in [&b""[..], b"\0\0\0\0", b"\x01\0\0\0key", ODD_GROUP] {
                let hash = disk.hash(&in_group(field, rest));
                assert_eq!(partition, Partition::of(hash));
                assert!(partition.range().contains(hash));
            }
        }
        assert!(seen.len() > 500, "{}", seen.len());
        // With another secret, the partitions are others.
        let other = for_new([6; 16]);
        let same = (0..100).filter(|number| {
            let key = odd_key(*number);
            other.partition(&key) == partitioner.partition(&key)
        });
        assert!(same.count() < 5);
        for unknown in ["", "Hash", "hash2", "ranges"] {
            assert!(with_name(unknown, secret).is_none());
        }
    }

    #[test]
    fn every_partition_has_exactly_one_store() {
        let good = [
            territory(&[(0, 99), (200, u16::MAX)]),
            territory(&[]),
            territory(&[(100, 199)]),
        ];
        let table_of = |stores: &[_]| table(stores, true);
        let found = table_of(&good).unwrap();
        for (partition, store) in [(0, 0), (99, 0), (100, 2), (199, 2), (200, 0), (65_535, 0)] {
            assert_eq!(found.find(Partition(partition)).unwrap(), store);
        }
        for (bad, store) in [
            // Nobody has one, at the start, in the middle and at the end.
            ([territory(&[(1, 99)]), territory(&[(100, u16::MAX)])], None),
            ([territory(&[(0, 98)]), territory(&[(100, u16::MAX)])], None),
            ([territory(&[(0, 98)]), territory(&[(99, 65_534)])], None),
            // Two have the same.
            (
                [territory(&[(0, 99)]), territory(&[(99, u16::MAX)])],
                Some(2),
            ),
            ([territory(&[(0, u16::MAX)]), territory(&[(7, 7)])], Some(2)),
            ([territory(&[(7, 7)]), territory(&[(0, u16::MAX)])], Some(2)),
        ] {
            let error = table_of(&bad).unwrap_err();
            let Error::Damaged { file, .. } = &error else {
                panic!("{error}");
            };
            let expected = store.map_or("MANIFEST".into(), |no| format!("store {no}/MANIFEST"));
            assert_eq!(*file, expected);
        }
    }

    /// A partition is on one disk as a whole, also if the two parts of it are there.
    #[test]
    fn a_part_of_a_partition_is_damage() {
        let middle = Partition(500).range().first.0 + 12_345;
        let half = |first, last| {
            let range = HashRange {
                first: KeyHash(first),
                last: KeyHash(last),
            };
            Arc::new(Territory::new(Ranges::from_iter([range])))
        };
        let halves = [half(0, middle), half(middle + 1, u64::MAX)];
        for is_complete in [true, false] {
            let error = table(&halves, is_complete).unwrap_err();
            assert!(error.to_string().starts_with("store 1/MANIFEST"), "{error}");
        }
        let error = table(&halves[1..], false).unwrap_err();
        assert!(matches!(error, Error::Damaged { .. }), "{error}");
    }

    #[test]
    fn partitions_of_a_missing_store_are_unavailable() {
        let stores = [territory(&[(0, 99)]), territory(&[(200, 300)])];
        let table = table(&stores, false).unwrap();
        assert_eq!(table.find(Partition(250)).unwrap(), 1);
        for missing in [100, 199, 301, 65_535] {
            let result = table.find(Partition(missing));
            assert!(matches!(result, Err(Error::Unavailable)));
        }
    }

    /// The table after many random moves is the same as a plain list says.
    #[test]
    fn the_table_follows_every_move() {
        let mut random = Random(8);
        let mut table = table(&[territory(&[(0, u16::MAX)])], true).unwrap();
        let mut model = vec![0; Partition::COUNT];
        for version in 1..=300 {
            let mut ends = [0, 1].map(|_| random.below(Partition::COUNT));
            ends.sort_unstable();
            let [first, last] = ends.map(|end| u16::try_from(end).unwrap());
            let store = random.below(4);
            table.give(first..=last, store);
            model[ends[0]..=ends[1]].fill(store);
            assert_eq!(table.version(), version);
            for (partition, expected) in (0..=u16::MAX).zip(&model) {
                assert_eq!(table.find(Partition(partition)).unwrap(), *expected);
            }
        }
    }

    #[test]
    fn there_can_be_many_stores_but_not_too_many() {
        assert_eq!(place(65_534).unwrap(), 65_534);
        for at in [65_535, 65_536, usize::MAX] {
            assert!(matches!(place(at), Err(Error::Invalid(_))));
        }
    }
}
