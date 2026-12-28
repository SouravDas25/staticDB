//! Ranges of key hashes, and partitions.

use std::ops::RangeInclusive;

use crate::bytes::{Input, Problem};
use crate::hash::{Bound, KeyHash};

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

    /// The numbers of the partitions in this range, or `None` if it has only a part of one.
    pub fn partitions(self) -> Option<RangeInclusive<u16>> {
        let [first, last] = [self.first, self.last].map(Partition::of);
        let is_whole = self.first == first.range().first && self.last == last.range().last;
        is_whole.then_some(first.0..=last.0)
    }

    /// Which share of all hashes this is.
    #[expect(clippy::cast_precision_loss, reason = "it is only an estimate")]
    pub fn share(self) -> f64 {
        ((self.last.0 - self.first.0) as f64 + 1.0) / 2_f64.powi(64)
    }
}

/// All keys whose hash starts with these 16 bits. It is always in one store as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Partition(pub u16);

impl Partition {
    /// How many there are.
    pub const COUNT: usize = 1 << u16::BITS;

    /// How many bits of a hash come after its partition.
    const REST: u32 = u64::BITS - u16::BITS;

    /// The partition that a key with this hash is in.
    pub const fn of(hash: KeyHash) -> Self {
        let [.., low, high] = hash.0.to_le_bytes();
        Self(u16::from_le_bytes([low, high]))
    }

    pub const fn range(self) -> HashRange {
        let first = (self.0 as u64) << Self::REST;
        HashRange {
            first: KeyHash(first),
            last: KeyHash(first | (u64::MAX >> u16::BITS)),
        }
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

/// Writes how many ranges there are, and then all of them.
pub fn write_ranges(out: &mut Vec<u8>, ranges: &Ranges) {
    let count = u32::try_from(ranges.0.len()).expect("there are few ranges");
    out.extend_from_slice(&count.to_le_bytes());
    for range in ranges.iter() {
        write_range(out, range);
    }
}

/// Reads what [`write_ranges`] wrote.
pub fn read_ranges(input: &mut Input<'_>) -> Result<Ranges, Problem> {
    let count = input.u32().ok_or("a list of ranges is cut off")?;
    (0..count).map(|_| read_range(input)).collect()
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
        // Long lists are put together in order. Then only the last one matters.
        if let Some(last) = self.0.last_mut()
            && last.last < range.first
        {
            match last.is_followed_by(range) {
                true => last.last = range.last,
                false => self.0.push(range),
            }
            return;
        }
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

impl FromIterator<Partition> for Ranges {
    fn from_iter<I: IntoIterator<Item = Partition>>(partitions: I) -> Self {
        partitions.into_iter().map(Partition::range).collect()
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

    /// They follow each other without a gap, and each hash is in the one that it says.
    #[test]
    fn partitions_have_all_hashes() {
        let mut next = Some(0);
        for number in 0..=u16::MAX {
            let range = Partition(number).range();
            assert_eq!(Some(range.first.0), next);
            for hash in [range.first, KeyHash(range.first.0 + 12345), range.last] {
                assert_eq!(Partition::of(hash), Partition(number));
            }
            next = range.last.0.checked_add(1);
        }
        assert_eq!(next, None);
        let some = [7, 9, 8, 7, 65_535].map(Partition);
        let ranges: Ranges = some.into_iter().collect();
        let first = Partition(7).range().first;
        let last = Partition(9).range().last;
        let expected = [HashRange { first, last }, Partition(65_535).range()];
        assert_eq!(ranges.0, expected);
        let mut out = Vec::new();
        write_ranges(&mut out, &ranges);
        assert_eq!(out.len(), 4 + 2 * 16);
        assert_eq!(read_ranges(&mut Input(&out)), Ok(ranges));
    }

    #[test]
    fn a_range_knows_whether_it_has_whole_partitions() {
        let [one, other] = [7, 9].map(|number| Partition(number).range());
        let whole = range(one.first.0, other.last.0);
        assert_eq!(whole.partitions(), Some(7..=9));
        assert_eq!(one.partitions(), Some(7..=7));
        assert_eq!(HashRange::ALL.partitions(), Some(0..=u16::MAX));
        assert_eq!(HashRange::ALL.partitions().unwrap().len(), Partition::COUNT);
        let (first, last) = (whole.first.0, whole.last.0);
        for (first, last) in [
            (first - 1, last),
            (first + 1, last),
            (first, last - 1),
            (first, last + 1),
            (first + 1, first + 1),
        ] {
            assert_eq!(range(first, last).partitions(), None);
        }
    }
}
