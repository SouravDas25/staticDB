//! Ranges of key hashes, and which of them belong to a store.

use crate::bytes::{Input, Problem};
use crate::hash::{Bound, KeyHash};
use crate::object::CommitNo;

/// All hashes from the first to the last one, both included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashRange {
    pub first: KeyHash,
    pub last: KeyHash,
}

impl HashRange {
    pub const ALL: Self = Self {
        first: KeyHash(0),
        last: KeyHash(u64::MAX),
    };

    /// All hashes that keys between these places can have. Without an end, it goes on to the
    /// last hash.
    pub fn between(start: &Bound, end: Option<&Bound>) -> Self {
        let last = match end {
            None => KeyHash(u64::MAX),
            // Some keys with this hash can still be before the end.
            Some(end) if end.key.is_some() || end.hash <= start.hash => end.hash,
            Some(end) => KeyHash(end.hash.0 - 1),
        };
        Self {
            first: start.hash,
            last,
        }
    }

    pub fn contains(self, hash: KeyHash) -> bool {
        self.first <= hash && hash <= self.last
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.first <= other.last && other.first <= self.last
    }

    /// Whether the other one starts right after this one.
    pub fn is_followed_by(self, other: Self) -> bool {
        self.last.0.checked_add(1) == Some(other.first.0)
    }

    /// Which share of all hashes this is.
    #[expect(clippy::cast_precision_loss, reason = "it is only an estimate")]
    pub fn share(self) -> f64 {
        ((self.last.0 - self.first.0) as f64 + 1.0) / 2_f64.powi(64)
    }
}

/// For the manifest and for handovers.
pub fn write_range(out: &mut Vec<u8>, range: HashRange) {
    out.extend_from_slice(&range.first.0.to_le_bytes());
    out.extend_from_slice(&range.last.0.to_le_bytes());
}

/// Reads what [`write_range`] wrote.
pub fn read_range(input: &mut Input<'_>) -> Result<HashRange, Problem> {
    let first = KeyHash(input.u64().ok_or("a range is cut off")?);
    let last = KeyHash(input.u64().ok_or("a range is cut off")?);
    match first <= last {
        true => Ok(HashRange { first, last }),
        false => Err("a range ends before it starts"),
    }
}

/// Any number of ranges, in order. They never touch each other.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ranges(Vec<HashRange>);

impl Ranges {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = HashRange> + '_ {
        self.0.iter().copied()
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Which share of all hashes they have together.
    pub fn share(&self) -> f64 {
        self.iter().map(HashRange::share).sum()
    }

    /// Where the first range is that ends at this hash or later.
    fn at(&self, hash: KeyHash) -> usize {
        self.0.partition_point(|range| range.last < hash)
    }

    /// The range that has this hash.
    pub fn with(&self, hash: KeyHash) -> Option<HashRange> {
        let range = *self.0.get(self.at(hash))?;
        range.contains(hash).then_some(range)
    }

    pub fn contains(&self, hash: KeyHash) -> bool {
        self.with(hash).is_some()
    }

    /// Whether all of this range is in them.
    pub fn covers(&self, range: HashRange) -> bool {
        self.with(range.first)
            .is_some_and(|own| own.contains(range.last))
    }

    pub fn overlaps(&self, range: HashRange) -> bool {
        let next = self.0.get(self.at(range.first));
        next.is_some_and(|own| own.overlaps(range))
    }

    /// Adds a range. Nothing happens to what is there already.
    pub fn add(&mut self, mut range: HashRange) {
        self.0.retain(|own| {
            let touches =
                own.overlaps(range) || own.is_followed_by(range) || range.is_followed_by(*own);
            if touches {
                range.first = range.first.min(own.first);
                range.last = range.last.max(own.last);
            }
            !touches
        });
        self.0.insert(self.at(range.first), range);
    }

    /// Removes a range, as far as it is there.
    pub fn remove(&mut self, range: HashRange) {
        let mut rest = Vec::with_capacity(self.0.len() + 1);
        for own in &self.0 {
            if !own.overlaps(range) {
                rest.push(*own);
                continue;
            }
            if own.first < range.first {
                rest.push(HashRange {
                    first: own.first,
                    last: KeyHash(range.first.0 - 1),
                });
            }
            if range.last < own.last {
                rest.push(HashRange {
                    first: KeyHash(range.last.0 + 1),
                    last: own.last,
                });
            }
        }
        self.0 = rest;
    }
}

impl FromIterator<HashRange> for Ranges {
    fn from_iter<I: IntoIterator<Item = HashRange>>(ranges: I) -> Self {
        let mut all = Self::default();
        for range in ranges {
            all.add(range);
        }
        all
    }
}

/// Which keys belong to a store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Territory {
    pub own: Ranges,
    /// What was given away, and with which commit. Tables can still have old data from there.
    pub given: Vec<(HashRange, CommitNo)>,
}

impl Territory {
    pub fn new(own: Ranges) -> Self {
        Self {
            own,
            given: Vec::new(),
        }
    }

    /// Whether this range can be given to another store.
    pub fn can_give(&self, range: HashRange) -> Result<(), Problem> {
        match self.own.covers(range) {
            true => Ok(()),
            false => Err("a store gave away keys that it does not have"),
        }
    }

    /// Whether this range can be taken from another store. Old data from it would come back
    /// if the store still had some.
    pub fn can_take(&self, range: HashRange) -> Result<(), Problem> {
        if self.own.overlaps(range) {
            return Err("a store took keys that it has already");
        }
        match self.given.iter().any(|(given, _)| given.overlaps(range)) {
            true => Err("a store took keys of which it still has old data"),
            false => Ok(()),
        }
    }

    pub fn give(&mut self, mut range: HashRange, mut commit: CommitNo) -> Result<(), Problem> {
        self.can_give(range)?;
        self.own.remove(range);
        // Neighbours become one. The store had none of these keys since it gave them away, or
        // they would no longer be listed. So the later commit is right for both.
        self.given.retain(|&(given, given_with)| {
            let touches = given.is_followed_by(range) || range.is_followed_by(given);
            if touches {
                range.first = range.first.min(given.first);
                range.last = range.last.max(given.last);
                commit = commit.max(given_with);
            }
            !touches
        });
        self.given.push((range, commit));
        Ok(())
    }

    pub fn take(&mut self, range: HashRange) -> Result<(), Problem> {
        self.can_take(range)?;
        self.own.add(range);
        Ok(())
    }

    /// Takes the ranges that were given away off the list if there is no old data from them
    /// any more. Gives whether there were any.
    pub fn forget(&mut self, has_data: impl Fn(HashRange, CommitNo) -> bool) -> bool {
        let before = self.given.len();
        self.given
            .retain(|&(range, commit)| has_data(range, commit));
        self.given.len() < before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    fn range(first: u64, last: u64) -> HashRange {
        HashRange {
            first: KeyHash(first),
            last: KeyHash(last),
        }
    }

    /// Compares with a plain list of hashes.
    #[test]
    fn random_ranges() {
        const LAST: u64 = 60;
        let mut random = Random(4);
        for _ in 0..200 {
            let mut ranges = Ranges::default();
            let mut model = [false; LAST as usize + 1];
            for _ in 0..30 {
                let mut ends = [0, 1].map(|_| random.below(LAST as usize + 1));
                ends.sort_unstable();
                let one = range(ends[0] as u64, ends[1] as u64);
                let part = &mut model[ends[0]..=ends[1]];
                assert_eq!(ranges.covers(one), part.iter().all(|has| *has));
                assert_eq!(ranges.overlaps(one), part.iter().any(|has| *has));
                let add = random.chance(55);
                part.fill(add);
                if add {
                    ranges.add(one);
                } else {
                    ranges.remove(one);
                }
                for (hash, has) in (0..).map(KeyHash).zip(model) {
                    assert_eq!(ranges.contains(hash), has);
                }
                // They are in order, and never touch.
                let pairs = ranges.0.windows(2);
                assert!(pairs.clone().all(|two| two[0].last.0 + 1 < two[1].first.0));
                let count = model.iter().filter(|has| **has).count();
                let share = ranges.share() * 2_f64.powi(64);
                assert!((share - count as f64).abs() < 0.1);
            }
        }
    }

    #[test]
    fn the_ends_of_all_hashes_are_ranges_too() {
        let mut ranges: Ranges = [HashRange::ALL].into_iter().collect();
        ranges.remove(range(u64::MAX, u64::MAX));
        ranges.remove(range(0, 0));
        assert_eq!(ranges.0, [range(1, u64::MAX - 1)]);
        let gaps = [range(0, 0), range(u64::MAX, u64::MAX)];
        ranges.add(gaps[0]);
        ranges.add(gaps[1]);
        assert_eq!(ranges.0, [HashRange::ALL]);
        assert!((ranges.share() - 1.0).abs() < 1e-9);
    }

    /// Compares with looking at every key.
    #[test]
    fn hashes_between_two_places() {
        let bounds = (1..5).flat_map(|hash| {
            [None, Some(*b"a"), Some(*b"c")].map(|key| Bound {
                hash: KeyHash(hash),
                key: key.map(Into::into),
            })
        });
        let bounds: Vec<_> = bounds.collect();
        for (at, start) in bounds.iter().enumerate() {
            for end in bounds[at + 1..].iter().map(Some).chain([None]) {
                let is_between = |hash| {
                    [&b""[..], b"b", b"d"].iter().any(|key| {
                        start.is_before(hash, key)
                            && end.is_none_or(|end| !end.is_before(hash, key))
                    })
                };
                let found = HashRange::between(start, end);
                for hash in (0..7).map(KeyHash) {
                    let expected = is_between(hash);
                    assert_eq!(found.contains(hash), expected, "{start:?} {end:?} {hash:?}");
                }
            }
        }
        assert_eq!(HashRange::between(&Bound::START, None), HashRange::ALL);
    }

    #[test]
    fn old_data_keeps_a_range_from_coming_back() {
        let mut store = Territory::new([range(10, 50)].into_iter().collect());
        assert!(store.give(range(5, 12), CommitNo(1)).is_err());
        store.give(range(10, 19), CommitNo(3)).unwrap();
        store.give(range(30, 39), CommitNo(7)).unwrap();
        store.give(range(20, 24), CommitNo(5)).unwrap();
        // Two of them are neighbours.
        assert_eq!(store.given.len(), 2);
        assert!(store.given.contains(&(range(10, 24), CommitNo(5))));
        for bad in [range(0, 10), range(24, 24), range(35, 36), range(50, 60)] {
            assert!(store.take(bad).is_err(), "{bad:?}");
        }
        store.take(range(51, 60)).unwrap();
        let has_data = |_, commit| commit == CommitNo(7);
        assert!(store.forget(has_data));
        assert!(!store.forget(has_data));
        assert_eq!(store.given, [(range(30, 39), CommitNo(7))]);
        store.take(range(10, 24)).unwrap();
        let own = [range(10, 29), range(40, 60)];
        assert_eq!(store.own.0, own);
    }
}
