//! Which 64 KiB slots of the page file are free.
//!
//! Taking slots gives a [`Slots`] value that cannot be copied, so a slot never has two
//! owners. Dropping it makes the slots free again. That changes only memory: which slots
//! are in use on disk is recorded in the manifest and the WAL.

use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use staticdb_types::{Input, Problem};

/// Slots next to each other: `count` of them, starting at `first`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRange {
    pub first: u32,
    pub count: u32,
}

/// How many slots these are together, or `None` if there are far too many.
pub fn count_slots(ranges: &[SlotRange]) -> Option<u32> {
    let add = |sum: u32, range: &SlotRange| sum.checked_add(range.count);
    ranges.iter().try_fold(0, add)
}

/// The slots of one page file.
#[derive(Debug, Clone)]
pub struct SlotMap(Arc<Mutex<Map>>);

#[derive(Debug)]
struct Map {
    /// One bit per slot. Bits past the end of the file are not set.
    used: Vec<u64>,
    total: u32,
    free: u32,
    /// All slots before this one are used.
    lowest: u32,
    /// No slots are given out any more.
    is_closed: bool,
}

impl SlotMap {
    /// A file with this many slots. All of them are free.
    pub fn new(total: u32) -> Self {
        Self(Arc::new(Mutex::new(Map {
            used: vec![0; total.div_ceil(64) as usize],
            total,
            free: total,
            lowest: 0,
            is_closed: false,
        })))
    }

    fn map(&self) -> MutexGuard<'_, Map> {
        // Nothing in here panics halfway through a change.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives out no more slots. After a failure, nobody knows which ones the disk says are
    /// in use, so none may be written to again.
    pub fn close(&self) {
        self.map().is_closed = true;
    }

    pub fn is_closed(&self) -> bool {
        self.map().is_closed
    }

    /// Takes free slots, or gives `None` if there are too few. It prefers the first row
    /// that is long enough, and otherwise takes the first ones, wherever they are.
    pub fn take(&self, count: u32) -> Option<Slots> {
        let mut map = self.map();
        if map.free < count || map.is_closed {
            return None;
        }
        map.lowest = map.find(map.lowest, false);
        let ranges = match map.first_row(count) {
            Some(range) => vec![range],
            None => map.first_slots(count),
        };
        for range in &ranges {
            map.set(*range, true);
        }
        Some(Slots {
            ranges,
            map: self.clone(),
        })
    }

    /// No slots yet. More can be added later.
    pub fn none(&self) -> Slots {
        Slots {
            ranges: Vec::new(),
            map: self.clone(),
        }
    }

    /// Takes exactly these slots. It fails if one of them is used or does not exist.
    pub fn claim(&self, ranges: &[SlotRange]) -> Option<Slots> {
        // If this fails halfway, dropping `slots` gives back what was taken. `map` comes
        // after it, so it is unlocked by then.
        let mut slots = self.none();
        let mut map = self.map();
        for range in ranges {
            let end = range.first.checked_add(range.count)?;
            if range.count == 0 || end > map.total || map.find(range.first, true) < end {
                return None;
            }
            map.set(*range, true);
            slots.ranges.push(*range);
        }
        Some(slots)
    }

    /// Adds free slots at the end, because the file has grown to this many.
    pub fn grow(&self, total: u32) {
        let mut map = self.map();
        if let Some(added) = total.checked_sub(map.total) {
            map.used.resize(total.div_ceil(64) as usize, 0);
            map.free += added;
            map.total = total;
        }
    }

    /// How many slots there are, and how many of them are in use.
    pub fn usage(&self) -> (u32, u32) {
        let map = self.map();
        (map.total, map.total - map.free)
    }

    /// Removes the slots from this number on, if all of them are free.
    pub fn shrink(&self, total: u32) -> bool {
        let mut map = self.map();
        // Once it is closed, the disk may say that a slot is in use although it is free here.
        if map.is_closed || total >= map.total || map.find(total, true) < map.total {
            return false;
        }
        map.free -= map.total - total;
        map.total = total;
        map.used.truncate(total.div_ceil(64) as usize);
        map.lowest = map.lowest.min(total);
        true
    }

    pub fn total(&self) -> u32 {
        self.map().total
    }

    pub fn free(&self) -> u32 {
        self.map().free
    }
}

impl Map {
    /// The first slot from `from` on that is used, or that is free. Gives the number of
    /// slots if there is none.
    fn find(&self, from: u32, used: bool) -> u32 {
        let first = (from / 64) as usize;
        for at in first..self.used.len() {
            let mut bits = if used { self.used[at] } else { !self.used[at] };
            if at == first {
                bits &= u64::MAX << (from % 64);
            }
            if bits != 0 {
                let slot = u32::try_from(at).expect("there are 2^32 slots at most") * 64;
                return self.total.min(slot + bits.trailing_zeros());
            }
        }
        self.total
    }

    fn first_row(&self, count: u32) -> Option<SlotRange> {
        let mut first = self.lowest;
        while first < self.total {
            let end = self.find(first, true);
            if end - first >= count {
                return Some(SlotRange { first, count });
            }
            first = self.find(end, false);
        }
        None
    }

    /// The caller has checked that there are enough.
    fn first_slots(&self, mut count: u32) -> Vec<SlotRange> {
        let mut ranges = Vec::new();
        let mut first = self.lowest;
        while count > 0 {
            let row = (self.find(first, true) - first).min(count);
            ranges.push(SlotRange { first, count: row });
            count -= row;
            first = self.find(first + row, false);
        }
        ranges
    }

    fn set(&mut self, range: SlotRange, used: bool) {
        for slot in range.first..range.first + range.count {
            let bit = 1 << (slot % 64);
            let bits = &mut self.used[(slot / 64) as usize];
            assert_ne!(*bits & bit != 0, used, "slot {slot} has two owners");
            *bits ^= bit;
        }
        if used {
            self.free -= range.count;
        } else {
            self.free += range.count;
            self.lowest = self.lowest.min(range.first);
        }
    }
}

/// Slots that belong to one owner until this is dropped.
#[derive(Debug)]
pub struct Slots {
    ranges: Vec<SlotRange>,
    map: SlotMap,
}

impl Slots {
    /// The slots in the order in which they hold their data.
    pub fn ranges(&self) -> &[SlotRange] {
        &self.ranges
    }

    pub fn count(&self) -> u32 {
        self.ranges.iter().map(|range| range.count).sum()
    }

    /// Whether they are slots of this page file.
    pub fn are_from(&self, map: &SlotMap) -> bool {
        Arc::ptr_eq(&self.map.0, &map.0)
    }

    /// Adds more slots at the end.
    pub fn extend(&mut self, mut more: Self) {
        for range in mem::take(&mut more.ranges) {
            match self.ranges.last_mut() {
                Some(last) if last.first + last.count == range.first => last.count += range.count,
                _ => self.ranges.push(range),
            }
        }
    }

    /// Keeps only the first `count` slots.
    pub fn truncate(&mut self, count: u32) {
        let mut rest = self.count().saturating_sub(count);
        while rest > 0 {
            let last = self.ranges.last_mut().expect("the count is not zero yet");
            let freed = rest.min(last.count);
            last.count -= freed;
            let range = SlotRange {
                first: last.first + last.count,
                count: freed,
            };
            if last.count == 0 {
                self.ranges.pop();
            }
            self.map.map().set(range, false);
            rest -= freed;
        }
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        let mut map = self.map.map();
        for range in &self.ranges {
            map.set(*range, false);
        }
    }
}

/// The size of a slot range in a file.
pub const RANGE: usize = 8;

/// Writes where something is.
pub fn write_ranges(out: &mut Vec<u8>, ranges: &[SlotRange]) {
    for range in ranges {
        out.extend_from_slice(&range.first.to_le_bytes());
        out.extend_from_slice(&range.count.to_le_bytes());
    }
}

/// Reads slot ranges up to the end.
pub fn read_ranges(input: &mut Input<'_>) -> Result<Vec<SlotRange>, Problem> {
    let mut ranges = Vec::with_capacity(input.0.len() / RANGE);
    while !input.0.is_empty() {
        let mut number = || input.u32().ok_or("a slot range is cut off");
        ranges.push(SlotRange {
            first: number()?,
            count: number()?,
        });
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::Random;

    fn range(first: u32, count: u32) -> SlotRange {
        SlotRange { first, count }
    }

    #[test]
    fn free_slots_are_chosen_as_designed() {
        let map = SlotMap::new(200);
        let first = map.take(1).unwrap();
        let hole = map.take(3).unwrap();
        let wall = map.take(1).unwrap();
        let large_hole = map.take(100).unwrap();
        let _end = map.take(90).unwrap();
        assert_eq!(first.ranges(), [range(0, 1)]);
        assert_eq!(wall.ranges(), [range(4, 1)]);
        drop(hole);
        drop(large_hole);

        // The first row that is long enough.
        let four = map.take(4).unwrap();
        assert_eq!(four.ranges(), [range(5, 4)]);
        let two = map.take(2).unwrap();
        assert_eq!(two.ranges(), [range(1, 2)]);
        // No row is long enough for this, so it takes everything that is free.
        let rest = map.take(map.free()).unwrap();
        assert_eq!(rest.ranges(), [range(3, 1), range(9, 96), range(195, 5)]);
        assert_eq!(rest.count(), 102);
        assert!(map.take(1).is_none());
        map.grow(201);
        assert_eq!(map.take(1).unwrap().ranges(), [range(200, 1)]);
    }

    #[test]
    fn a_closed_map_stays_as_it_is() {
        let map = SlotMap::new(10);
        let slots = map.take(3).unwrap();
        map.close();
        assert!(map.take(1).is_none());
        // These were given back, but the disk may still say that they are in use.
        drop(slots);
        assert!(!map.shrink(5));
        assert_eq!(map.usage(), (10, 0));
    }

    #[test]
    fn slots_can_grow_and_shrink() {
        let map = SlotMap::new(10);
        let mut slots = map.take(3).unwrap();
        slots.extend(map.take(2).unwrap());
        assert_eq!(slots.ranges(), [range(0, 5)]);
        let wall = map.take(1).unwrap();
        slots.extend(map.take(4).unwrap());
        assert_eq!(slots.ranges(), [range(0, 5), range(6, 4)]);
        slots.truncate(6);
        assert_eq!(slots.ranges(), [range(0, 5), range(6, 1)]);
        slots.truncate(4);
        assert_eq!(slots.ranges(), [range(0, 4)]);
        slots.truncate(9);
        assert_eq!((slots.count(), map.free()), (4, 5));
        drop((slots, wall));
        assert_eq!(map.free(), 10);
    }

    #[test]
    fn only_free_slots_can_be_claimed() {
        let map = SlotMap::new(10);
        let slots = map.claim(&[range(7, 3), range(1, 2)]).unwrap();
        for bad in [
            [range(3, 1), range(0, 2)],
            [range(3, 1), range(8, 1)],
            [range(3, 1), range(9, 2)],
            [range(3, 2), range(4, 1)],
            [range(3, 1), range(4, 0)],
            [range(3, 1), range(u32::MAX, 2)],
        ] {
            assert!(map.claim(&bad).is_none(), "{bad:?}");
            assert_eq!(map.free(), 5);
        }
        drop(slots);
        assert_eq!(map.free(), 10);
    }

    /// Checks every choice against a simple list of slots.
    #[test]
    fn random_use() {
        for seed in 0..200 {
            let mut random = Random(seed);
            let map = SlotMap::new(100);
            let mut model = vec![false; 100];
            let mut owned: Vec<Slots> = Vec::new();
            for _ in 0..300 {
                if random.chance(55) {
                    let count = 1 + random.below(20);
                    let free = model.iter().filter(|used| !**used).count();
                    let row = model.windows(count).position(|row| !row.contains(&true));
                    let slots = map.take(u32::try_from(count).unwrap());
                    let Some(slots) = slots else {
                        assert!(free < count);
                        map.grow(u32::try_from(model.len()).unwrap() + 10);
                        model.resize(model.len() + 10, false);
                        continue;
                    };
                    let mut taken = Vec::new();
                    for range in slots.ranges() {
                        taken.extend(range.first..range.first + range.count);
                    }
                    assert_eq!(taken.len(), count);
                    let expected: Vec<_> = match row {
                        Some(first) => (first..first + count).collect(),
                        None => (0..model.len())
                            .filter(|&i| !model[i])
                            .take(count)
                            .collect(),
                    };
                    assert!(taken.iter().map(|&slot| slot as usize).eq(expected));
                    for slot in taken {
                        model[slot as usize] = true;
                    }
                    owned.push(slots);
                } else if !owned.is_empty() {
                    let slots = owned.swap_remove(random.below(owned.len()));
                    for range in slots.ranges() {
                        for slot in range.first..range.first + range.count {
                            model[slot as usize] = false;
                        }
                    }
                    drop(slots);
                }
                let free = model.iter().filter(|used| !**used).count();
                assert_eq!(map.free() as usize, free);
            }
        }
    }
}
