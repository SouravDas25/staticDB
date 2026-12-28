//! Which store gets a partition.
//!
//! Each store writes down which partitions it has. So nobody has to find the same answer again
//! later, and another strategy can be used at any time.

use std::fmt::Debug;

use staticdb_types::{Error, Partition, Ranges};

/// Decides which store gets a partition. It is asked when a new database gives out all of them, and
/// when one has to move.
///
/// It does not have to give the same answer again. But neighbours should stay together: a store has
/// to write down every range, and lone partitions move slowly.
pub(crate) trait Placement: Debug + Sync {
    /// Gives a place in this list, or `None` if none of them has room for it.
    fn place(&self, partition: Partition, stores: &[Taker]) -> Option<usize>;
}

/// A store that can get partitions.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Taker {
    pub number: u32,
    /// How much more it should get. For a new database, this is a number of partitions. Later, it is
    /// bytes. Less than nothing means that it has too much. Then a partition that it gets stays where
    /// it is.
    pub room: f64,
}

/// Each store gets partitions until it has its share, one store after the other. So neighbours stay
/// together.
#[derive(Debug)]
pub(crate) struct ByRoom;

impl Placement for ByRoom {
    fn place(&self, _: Partition, stores: &[Taker]) -> Option<usize> {
        stores.iter().position(|store| store.room > 0.0)
    }
}

/// Gives out all partitions of a new database to stores with these numbers and limits. The share of
/// each store is the one that its limit has of all limits.
#[expect(clippy::cast_precision_loss, reason = "it does not have to be exact")]
pub(crate) fn give_out(
    stores: &[(u32, u64)],
    placement: &dyn Placement,
) -> Result<Vec<Ranges>, Error> {
    let all: f64 = stores.iter().map(|(_, limit)| *limit as f64).sum();
    let taker = |&(number, limit): &(u32, u64)| Taker {
        number,
        room: limit as f64 / all * Partition::COUNT as f64,
    };
    let mut takers: Vec<_> = stores.iter().map(taker).collect();
    let mut own = vec![Ranges::default(); stores.len()];
    for partition in (0..=u16::MAX).map(Partition) {
        let at = placement.place(partition, &takers);
        let at = at.ok_or(Error::Invalid("no folder may take any data"))?;
        takers[at].room -= 1.0;
        own[at].add(partition.range());
    }
    Ok(own)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use staticdb_types::HashRange;

    /// Gives the next one each time, whatever the partition is. So it never gives the same answer
    /// twice, and no two neighbours are together.
    #[derive(Debug)]
    pub(crate) struct RoundRobin(pub AtomicUsize);

    impl Placement for RoundRobin {
        fn place(&self, _: Partition, stores: &[Taker]) -> Option<usize> {
            let next = self.0.fetch_add(1, Ordering::Relaxed);
            next.checked_rem(stores.len())
        }
    }

    /// Gives each partition to the store whose number fits it best. If a store is added, only
    /// what goes there has to move.
    #[derive(Debug)]
    struct Rendezvous;

    impl Placement for Rendezvous {
        fn place(&self, partition: Partition, stores: &[Taker]) -> Option<usize> {
            let fits = |store: &Taker| {
                let mixed = u64::from(store.number) << 32 | u64::from(partition.0);
                staticdb_types::testing::Random(mixed).next()
            };
            (0..stores.len()).max_by_key(|at| fits(&stores[*at]))
        }
    }

    fn counts(own: &[Ranges]) -> Vec<usize> {
        let count = |range: HashRange| range.partitions().unwrap().len();
        own.iter().map(|own| own.iter().map(count).sum()).collect()
    }

    /// Everything is given out, and nothing twice.
    fn check(own: &[Ranges]) {
        assert_eq!(counts(own).iter().sum::<usize>(), Partition::COUNT);
        let together: Ranges = own.iter().flat_map(Ranges::iter).collect();
        assert!(together.covers(HashRange::ALL));
    }

    /// The space of a new database is divided like the limits.
    #[test]
    fn larger_disks_get_more_partitions() {
        let give_out = |limits: &[u64]| -> Vec<usize> {
            let stores: Vec<_> = (1..).zip(limits.iter().copied()).collect();
            let own = give_out(&stores, &ByRoom).unwrap();
            check(&own);
            // All that one store has is together.
            assert!(own.iter().all(|own| own.iter().len() <= 1));
            counts(&own)
        };
        assert_eq!(give_out(&[7]), [65_536]);
        assert_eq!(give_out(&[1, 1, 2]), [16_384, 16_384, 32_768]);
        assert_eq!(give_out(&[1 << 50, 1 << 48]), [52_429, 13_107]);
        assert_eq!(give_out(&[1 << 60; 3]), [21_846, 21_846, 21_844]);
        assert_eq!(give_out(&[u64::MAX, 0, u64::MAX]), [32_768, 0, 32_768]);
        // A small one gets its share too.
        assert_eq!(give_out(&[4, 100_000]), [3, 65_533]);
        let many: Vec<_> = (1..=100).collect();
        assert!(give_out(&many).iter().all(|count| *count > 0));
    }

    #[test]
    fn somebody_has_to_have_room() {
        for limits in [&[][..], &[(1, 0)], &[(1, 0), (2, 0)]] {
            let result = give_out(limits, &ByRoom);
            assert!(matches!(result, Err(Error::Invalid(_))));
        }
    }

    #[test]
    fn other_strategies_are_possible() {
        let stores = [(1, 100), (2, 100), (5, 100)];
        let own = give_out(&stores, &RoundRobin(AtomicUsize::new(0))).unwrap();
        check(&own);
        assert_eq!(counts(&own), [21_846, 21_845, 21_845]);
        assert!(own.iter().all(|own| own.iter().len() >= 21_845));

        let before = give_out(&stores[..2], &Rendezvous).unwrap();
        let after = give_out(&stores, &Rendezvous).unwrap();
        check(&after);
        assert!(counts(&after).iter().all(|count| *count > 21_000));
        // Nothing moves between the ones that were there before.
        for (before, after) in before.iter().zip(&after) {
            assert!(after.iter().all(|range| before.covers(range)));
        }
    }
}
