//! Which keys belong to a store, and what it has noted about partitions that are moving.

use crate::bytes::{Input, Problem};
use crate::object::CommitNo;
use crate::ranges::{HashRange, Ranges, read_range, read_ranges, write_range, write_ranges};

/// The number of a move of partitions from one store to another. None is ever used twice, so what
/// two stores say about different moves cannot be mixed up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MoveNo {
    /// Every opening of the database has a higher number than the ones before.
    pub opening: u64,
    pub count: u64,
}

impl MoveNo {
    pub fn write(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.opening.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
    }

    /// Reads what [`MoveNo::write`] wrote.
    pub fn read(input: &mut Input<'_>) -> Result<Self, Problem> {
        const SHORT: Problem = "the number of a move is cut off";
        Ok(Self {
            opening: input.u64().ok_or(SHORT)?,
            count: input.u64().ok_or(SHORT)?,
        })
    }
}

/// Partitions that a store has closed, so that they can move to another one. The other store saves
/// this together with its copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moving {
    pub number: MoveNo,
    /// The store that has closed them.
    pub from: u32,
    pub ranges: Ranges,
    /// The last commit of that store when it did. No version of these keys is higher.
    pub last_commit: CommitNo,
}

impl Moving {
    pub fn write(&self, out: &mut Vec<u8>) {
        self.number.write(out);
        out.extend_from_slice(&self.from.to_le_bytes());
        out.extend_from_slice(&self.last_commit.0.to_le_bytes());
        write_ranges(out, &self.ranges);
    }

    /// Reads what [`Moving::write`] wrote.
    pub fn read(input: &mut Input<'_>) -> Result<Self, Problem> {
        const SHORT: Problem = "a move is cut off";
        Ok(Self {
            number: MoveNo::read(input)?,
            from: input.u32().ok_or(SHORT)?,
            last_commit: CommitNo(input.u64().ok_or(SHORT)?),
            ranges: read_ranges(input)?,
        })
    }
}

/// Partitions that a store has given to another one for good, but still reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaving {
    pub number: MoveNo,
    /// The store that they belong to now.
    pub to: u32,
    pub ranges: Ranges,
}

impl Leaving {
    pub fn write(&self, out: &mut Vec<u8>) {
        self.number.write(out);
        out.extend_from_slice(&self.to.to_le_bytes());
        write_ranges(out, &self.ranges);
    }

    /// Reads what [`Leaving::write`] wrote.
    pub fn read(input: &mut Input<'_>) -> Result<Self, Problem> {
        Ok(Self {
            number: MoveNo::read(input)?,
            to: input.u32().ok_or("a move is cut off")?,
            ranges: read_ranges(input)?,
        })
    }
}

/// Which keys belong to a store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Territory {
    /// What the store can read. Its data counts.
    pub own: Ranges,
    /// What was given away, and with which commit. Tables can still have old data from there.
    pub given: Vec<(HashRange, CommitNo)>,
    /// The part of `own` that belongs to other stores already. It is only read here until nobody
    /// needs that any more.
    pub leaving: Vec<Leaving>,
    /// Of these partitions, the store has a complete copy that nobody uses yet.
    pub copies: Vec<Moving>,
}

const UNKNOWN_COPY: Problem = "a store has no copy with this number";

impl Territory {
    pub fn new(own: Ranges) -> Self {
        Self {
            own,
            ..Self::default()
        }
    }

    /// What belongs to the store and to no other one.
    pub fn kept(&self) -> Ranges {
        let mut kept = self.own.clone();
        for range in self
            .leaving
            .iter()
            .flat_map(|leaving| leaving.ranges.iter())
        {
            kept.remove(range);
        }
        kept
    }

    /// Whether this range can be given to another store.
    pub fn can_give(&self, range: HashRange) -> Result<(), Problem> {
        if !self.own.covers(range) {
            return Err("a store gave away keys that it does not have");
        }
        let mut leaving = self.leaving.iter();
        match leaving.any(|leaving| leaving.ranges.overlaps(range)) {
            true => Err("a store gave away keys that it has given away already"),
            false => Ok(()),
        }
    }

    /// Whether this range can be taken from another store. Old data from it would come back
    /// if the store still had some.
    pub fn can_take(&self, range: HashRange) -> Result<(), Problem> {
        if self.own.overlaps(range) {
            return Err("a store took keys that it has already");
        }
        if self.copies.iter().any(|copy| copy.ranges.overlaps(range)) {
            return Err("a store took keys of which it has a copy already");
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

    /// Fails if something that the store still knows has this number.
    pub fn check_unused(&self, number: MoveNo) -> Result<(), Problem> {
        let leaving = self.leaving.iter().map(|leaving| leaving.number);
        let mut numbers = leaving.chain(self.copies.iter().map(|copy| copy.number));
        match numbers.any(|other| other == number) {
            true => Err("the number of a move is used already"),
            false => Ok(()),
        }
    }

    /// The store has a complete copy of these partitions now.
    pub fn add_copy(&mut self, copy: Moving) -> Result<(), Problem> {
        self.check_unused(copy.number)?;
        for range in copy.ranges.iter() {
            self.can_take(range)?;
        }
        self.copies.push(copy);
        Ok(())
    }

    pub fn copy(&self, number: MoveNo) -> Result<&Moving, Problem> {
        let copy = self.copies.iter().find(|copy| copy.number == number);
        copy.ok_or(UNKNOWN_COPY)
    }

    /// The copy with this number is gone.
    pub fn drop_copy(&mut self, number: MoveNo) -> Result<Moving, Problem> {
        let at = self.copies.iter().position(|copy| copy.number == number);
        Ok(self.copies.remove(at.ok_or(UNKNOWN_COPY)?))
    }

    /// The partitions of this copy belong to the store now.
    pub fn own_copy(&mut self, number: MoveNo) -> Result<(), Problem> {
        for range in self.drop_copy(number)?.ranges.iter() {
            self.take(range)?;
        }
        Ok(())
    }

    /// These partitions belong to another store from now on.
    pub fn leave(&mut self, leaving: Leaving) -> Result<(), Problem> {
        self.check_unused(leaving.number)?;
        for range in leaving.ranges.iter() {
            self.can_give(range)?;
        }
        self.leaving.push(leaving);
        Ok(())
    }

    pub fn leaving(&self, number: MoveNo) -> Result<&Leaving, Problem> {
        let mut all = self.leaving.iter();
        let leaving = all.find(|leaving| leaving.number == number);
        leaving.ok_or("a store has given nothing away with this number")
    }

    /// Nobody reads these partitions here any more, so their data is old from this commit on.
    pub fn release(&mut self, number: MoveNo, commit: CommitNo) -> Result<(), Problem> {
        let ranges = self.leaving(number)?.ranges.clone();
        self.leaving.retain(|leaving| leaving.number != number);
        for range in ranges.iter() {
            self.give(range, commit)?;
        }
        Ok(())
    }

    /// For the manifest.
    pub fn write(&self, out: &mut Vec<u8>) {
        write_ranges(out, &self.own);
        write_count(out, self.given.len());
        for (range, commit) in &self.given {
            write_range(out, *range);
            out.extend_from_slice(&commit.0.to_le_bytes());
        }
        write_count(out, self.leaving.len());
        for leaving in &self.leaving {
            leaving.write(out);
        }
        write_count(out, self.copies.len());
        for copy in &self.copies {
            copy.write(out);
        }
    }

    /// Reads what [`Territory::write`] wrote.
    pub fn read(input: &mut Input<'_>) -> Result<Self, Problem> {
        const SHORT: Problem = "the ranges of a store are cut off";
        let mut territory = Self::new(read_ranges(input)?);
        for _ in 0..input.u32().ok_or(SHORT)? {
            let range = read_range(input)?;
            let commit = CommitNo(input.u64().ok_or(SHORT)?);
            territory.given.push((range, commit));
        }
        for _ in 0..input.u32().ok_or(SHORT)? {
            territory.leaving.push(Leaving::read(input)?);
        }
        for _ in 0..input.u32().ok_or(SHORT)? {
            territory.copies.push(Moving::read(input)?);
        }
        Ok(territory)
    }
}

fn write_count(out: &mut Vec<u8>, count: usize) {
    let count = u32::try_from(count).expect("only a few ranges move at the same time");
    out.extend_from_slice(&count.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::KeyHash;

    fn range(first: u64, last: u64) -> HashRange {
        HashRange {
            first: KeyHash(first),
            last: KeyHash(last),
        }
    }

    fn ranges<const N: usize>(ranges: [(u64, u64); N]) -> Ranges {
        ranges
            .into_iter()
            .map(|(first, last)| range(first, last))
            .collect()
    }

    const fn number(count: u64) -> MoveNo {
        MoveNo { opening: 1, count }
    }

    fn copy(count: u64, ranges: Ranges) -> Moving {
        Moving {
            number: number(count),
            from: 2,
            ranges,
            last_commit: CommitNo(40),
        }
    }

    fn leaving(count: u64, ranges: Ranges) -> Leaving {
        Leaving {
            number: number(count),
            to: 3,
            ranges,
        }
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
        assert_eq!(store.own, ranges([(10, 29), (40, 60)]));
    }

    /// Every step in the wrong order fails and changes nothing.
    #[test]
    fn a_copy_belongs_to_nobody_until_it_is_owned() {
        let mut store = Territory::new(ranges([(0, 49)]));
        store.give(range(0, 9), CommitNo(3)).unwrap();
        let before = store.clone();
        for bad in [
            ranges([(5, 6)]),
            ranges([(49, 60)]),
            ranges([(60, 70), (45, 46)]),
        ] {
            assert!(store.add_copy(copy(1, bad)).is_err());
        }
        assert!(store.own_copy(number(1)).is_err() && store.drop_copy(number(1)).is_err());
        assert_eq!(store, before);

        let both = ranges([(50, 59), (70, 79)]);
        store.add_copy(copy(1, both.clone())).unwrap();
        assert_eq!(store.kept(), ranges([(10, 49)]));
        let with_copy = store.clone();
        assert!(store.add_copy(copy(1, ranges([(90, 99)]))).is_err());
        assert!(store.add_copy(copy(2, ranges([(79, 80)]))).is_err());
        assert!(store.take(range(55, 55)).is_err());
        assert!(store.leave(leaving(1, ranges([(10, 11)]))).is_err());
        assert_eq!(store, with_copy);

        assert_eq!(store.drop_copy(number(1)), Ok(copy(1, both.clone())));
        assert_eq!(store, before);
        store.add_copy(copy(2, both)).unwrap();
        store.own_copy(number(2)).unwrap();
        assert_eq!(store.kept(), ranges([(10, 59), (70, 79)]));
        assert_eq!((store.copies.len(), store.given), (0, before.given));
    }

    #[test]
    fn what_was_given_away_is_read_until_it_is_released() {
        let own = ranges([(0, 49), (60, 99)]);
        let mut store = Territory::new(own.clone());
        assert!(store.leave(leaving(1, ranges([(5, 6), (45, 60)]))).is_err());
        assert_eq!(store, Territory::new(own.clone()));
        store.leave(leaving(1, ranges([(5, 6), (40, 49)]))).unwrap();
        assert_eq!(store.kept(), ranges([(0, 4), (7, 39), (60, 99)]));
        assert_eq!(store.own, own);
        let before = store.clone();
        assert!(store.leave(leaving(1, ranges([(70, 71)]))).is_err());
        assert!(store.leave(leaving(2, ranges([(49, 49)]))).is_err());
        assert!(store.give(range(0, 5), CommitNo(1)).is_err());
        assert!(store.take(range(5, 5)).is_err());
        assert!(store.add_copy(copy(1, ranges([(50, 51)]))).is_err());
        assert!(store.release(number(2), CommitNo(9)).is_err());
        assert_eq!(store, before);

        store.release(number(1), CommitNo(9)).unwrap();
        assert_eq!(store.own, before.kept());
        let given = [(range(5, 6), CommitNo(9)), (range(40, 49), CommitNo(9))];
        assert_eq!(store.given, given);
        assert!(store.release(number(1), CommitNo(9)).is_err());
        assert!(store.add_copy(copy(3, ranges([(6, 6)]))).is_err());
        store.forget(|_, _| false);
        store.add_copy(copy(3, ranges([(6, 6)]))).unwrap();
    }

    #[test]
    fn everything_comes_back() {
        let mut store = Territory::new(ranges([(0, 49), (60, 99)]));
        store.give(range(3, 4), CommitNo(7)).unwrap();
        store.leave(leaving(1, ranges([(5, 6), (40, 49)]))).unwrap();
        store.leave(leaving(2, ranges([(60, 60)]))).unwrap();
        store.add_copy(copy(3, ranges([(51, 52)]))).unwrap();
        for territory in [store, Territory::default()] {
            let mut out = Vec::new();
            territory.write(&mut out);
            assert_eq!(Territory::read(&mut Input(&out)), Ok(territory));
            for cut in 0..out.len() {
                assert!(Territory::read(&mut Input(&out[..cut])).is_err());
            }
        }
    }
}
