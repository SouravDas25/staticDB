//! Which store gets each partition of a new database.
//!
//! That is decided once and written down. So nobody has to find the same answer again later, and
//! another strategy can be used for the next database.

use std::fmt::Debug;

use crate::partitions::Run;
use staticdb_types::Partition;

/// Decides which store gets a partition. It is asked about each of them, in order, when a database is
/// made.
pub(crate) trait Placement: Debug + Sync {
    /// Gives a place in this list, which has the number and the limit of each store.
    fn place(&self, partition: Partition, stores: &[(u32, u64)]) -> usize;
}

/// The share of each store is the one that its limit has of all limits. All partitions of a store are
/// next to each other, so there is little to write down.
#[derive(Debug)]
pub(crate) struct ByRoom;

impl Placement for ByRoom {
    fn place(&self, partition: Partition, stores: &[(u32, u64)]) -> usize {
        let limits = || stores.iter().map(|(_, limit)| u128::from(*limit));
        let all: u128 = limits().sum();
        // The middle of the partition, if all of them together are as long as all limits.
        let middle = (u128::from(partition.0) * 2 + 1) * all;
        let mut end = 0;
        let found = limits().position(|limit| {
            end += limit * 2 * Partition::COUNT as u128;
            middle < end
        });
        // Without any limit, it makes no difference.
        found.unwrap_or(0)
    }
}

/// Gives out all partitions to stores with these numbers and limits.
pub(crate) fn give_out(stores: &[(u32, u64)], placement: &dyn Placement) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::with_capacity(stores.len());
    for partition in (0..=u16::MAX).map(Partition) {
        let (store_no, _) = stores[placement.place(partition, stores)];
        match runs.last_mut() {
            Some(last) if last.store_no == store_no => last.count += 1,
            _ => runs.push(Run { store_no, count: 1 }),
        }
    }
    runs
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// One store after the other. No two neighbours are together.
    #[derive(Debug)]
    pub(crate) struct RoundRobin;

    impl Placement for RoundRobin {
        fn place(&self, partition: Partition, stores: &[(u32, u64)]) -> usize {
            usize::from(partition.0) % stores.len()
        }
    }

    /// Gives each partition to the store whose number fits it best, whatever others there are.
    #[derive(Debug)]
    pub(crate) struct Rendezvous;

    impl Placement for Rendezvous {
        fn place(&self, partition: Partition, stores: &[(u32, u64)]) -> usize {
            let fits = |store_no: u32| {
                let mixed = u64::from(store_no) << 32 | u64::from(partition.0);
                staticdb_types::testing::Random(mixed).next()
            };
            let best = (0..stores.len()).max_by_key(|at| fits(stores[*at].0));
            best.expect("there is a store")
        }
    }

    /// How many partitions each store gets.
    fn counts(stores: &[(u32, u64)], runs: &[Run]) -> Vec<u32> {
        let count = |store_no: u32| {
            let runs = runs.iter().filter(|run| run.store_no == store_no);
            runs.map(|run| run.count).sum()
        };
        let counts: Vec<u32> = stores.iter().map(|store| count(store.0)).collect();
        assert_eq!(counts.iter().sum::<u32>() as usize, Partition::COUNT);
        counts
    }

    #[test]
    fn larger_disks_get_more_partitions() {
        let give_out = |limits: &[u64]| {
            let stores: Vec<_> = (1..).zip(limits.iter().copied()).collect();
            let runs = give_out(&stores, &ByRoom);
            // All that one store has is together.
            assert!(runs.len() <= limits.len());
            counts(&stores, &runs)
        };
        assert_eq!(give_out(&[7]), [65_536]);
        assert_eq!(give_out(&[1, 1, 2]), [16_384, 16_384, 32_768]);
        assert_eq!(give_out(&[1 << 50, 1 << 48]), [52_429, 13_107]);
        assert_eq!(give_out(&[1 << 60; 3]), [21_845, 21_846, 21_845]);
        assert_eq!(give_out(&[u64::MAX, 0, u64::MAX]), [32_768, 0, 32_768]);
        assert_eq!(give_out(&[0, 0]), [65_536, 0]);
        // A small one gets its share too.
        assert_eq!(give_out(&[4, 100_000]), [3, 65_533]);
        let many: Vec<_> = (1..=100).collect();
        assert!(give_out(&many).iter().all(|count| *count > 0));
    }

    #[test]
    fn other_strategies_are_possible() {
        let stores = [(1, 100), (2, 100), (5, 100)];
        let runs = give_out(&stores, &RoundRobin);
        assert_eq!(runs.len(), Partition::COUNT);
        assert_eq!(counts(&stores, &runs), [21_846, 21_845, 21_845]);
        let runs = give_out(&stores, &Rendezvous);
        assert!(counts(&stores, &runs).iter().all(|count| *count > 21_000));
    }
}
