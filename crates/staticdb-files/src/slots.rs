//! Who has which slots of the page file.
//!
//! Taking slots gives a [`Slots`] value that cannot be copied, so a slot never has two
//! owners. Dropping it makes the slots free again. That changes only memory: which slots
//! are in use on disk is recorded in the manifest and the WAL.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use staticdb_bitmap::{Bitmap, Run};

/// The slots of one page file.
#[derive(Debug, Clone)]
pub struct SlotMap(Arc<Mutex<State>>);

#[derive(Debug)]
struct State {
    slots: Bitmap,
    /// No slots are given out any more.
    is_closed: bool,
}

impl SlotMap {
    /// A file with this many slots. All of them are free.
    pub fn new(total: u32) -> Self {
        Self(Arc::new(Mutex::new(State {
            slots: Bitmap::new(total),
            is_closed: false,
        })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing in here panics halfway through a change.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives out no more slots. After a failure, nobody knows which ones the disk says are
    /// in use, so none may be written to again.
    pub fn close(&self) {
        self.state().is_closed = true;
    }

    pub fn is_closed(&self) -> bool {
        self.state().is_closed
    }

    /// Takes free slots, or gives `None` if there are too few.
    pub fn take(&self, count: u32) -> Option<Slots> {
        let mut state = self.state();
        if state.is_closed {
            return None;
        }
        let runs = state.slots.take(count)?;
        drop(state);
        let mut slots = self.none();
        slots.parts.reserve_exact(runs.len());
        runs.into_iter().for_each(|run| slots.push(run));
        Some(slots)
    }

    /// No slots yet. More can be added later.
    pub fn none(&self) -> Slots {
        Slots {
            parts: Vec::new(),
            map: self.clone(),
        }
    }

    /// Takes exactly these slots. It fails if one of them is used or does not exist.
    pub fn claim(&self, runs: &[Run]) -> Option<Slots> {
        // If this fails halfway, dropping `slots` gives back what was taken. `state` comes
        // after it, so it is unlocked by then.
        let mut slots = self.none();
        slots.parts.reserve_exact(runs.len());
        let mut state = self.state();
        for &run in runs {
            if !state.slots.claim(run) {
                return None;
            }
            slots.push(run);
        }
        Some(slots)
    }

    /// Adds free slots at the end, because the file has grown to this many.
    pub fn grow(&self, total: u32) {
        self.state().slots.grow(total);
    }

    /// Removes the slots from this number on, if all of them are free.
    pub fn shrink(&self, total: u32) -> bool {
        let mut state = self.state();
        // Once it is closed, the disk may say that a slot is in use although it is free here.
        !state.is_closed && state.slots.shrink(total)
    }

    /// How many slots there are, and how many of them are free.
    pub fn counts(&self) -> (u32, u32) {
        let state = self.state();
        (state.slots.total(), state.slots.free())
    }
}

/// Slots that belong to one owner until this is dropped.
#[derive(Debug)]
pub struct Slots {
    /// In the order in which they hold their data.
    parts: Vec<Part>,
    map: SlotMap,
}

/// Slots next to each other, and how many come before them. With that, the one that holds
/// some data is found quickly, however many parts there are.
#[derive(Debug, Clone, Copy)]
struct Part {
    before: u32,
    run: Run,
}

impl Slots {
    /// Notes slots that were just taken. They come after all others.
    fn push(&mut self, run: Run) {
        let before = self.count();
        match self.parts.last_mut() {
            Some(last) if last.run.end() == Some(run.first) => last.run.count += run.count,
            _ => self.parts.push(Part { before, run }),
        }
    }

    /// The slots in the order in which they hold their data.
    pub fn runs(&self) -> impl ExactSizeIterator<Item = Run> {
        self.parts.iter().map(|part| part.run)
    }

    pub fn count(&self) -> u32 {
        let last = self.parts.last();
        last.map_or(0, |part| part.before + part.run.count)
    }

    /// Where this one of the slots is in the file, and how many follow it there without a
    /// gap, itself included.
    pub fn find(&self, slot: u32) -> Option<Run> {
        let after = self.parts.partition_point(|part| part.before <= slot);
        let part = self.parts[..after].last()?;
        let at = slot - part.before;
        let count = part.run.count.checked_sub(at).filter(|&count| count > 0)?;
        let first = part.run.first + at;
        Some(Run { first, count })
    }

    /// Whether they are slots of this page file.
    pub fn are_from(&self, map: &SlotMap) -> bool {
        Arc::ptr_eq(&self.map.0, &map.0)
    }

    /// Adds more slots at the end.
    pub fn extend(&mut self, mut more: Self) {
        assert!(more.are_from(&self.map), "they are from another file");
        for part in std::mem::take(&mut more.parts) {
            self.push(part.run);
        }
    }

    /// Keeps only the first `count` slots.
    pub fn truncate(&mut self, count: u32) {
        while let Some(last) = self.parts.last_mut()
            && last.before + last.run.count > count
        {
            let kept = count.saturating_sub(last.before);
            let freed = Run {
                first: last.run.first + kept,
                count: last.run.count - kept,
            };
            last.run.count = kept;
            if kept == 0 {
                self.parts.pop();
            }
            self.map.state().slots.release(freed);
        }
        self.parts.shrink_to_fit();
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        let mut state = self.map.state();
        for part in &self.parts {
            state.slots.release(part.run);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::Random;

    const fn run(first: u32, count: u32) -> Run {
        Run { first, count }
    }

    fn runs(slots: &Slots) -> Vec<Run> {
        slots.runs().collect()
    }

    #[test]
    fn a_closed_map_stays_as_it_is() {
        let map = SlotMap::new(10);
        let slots = map.take(3).unwrap();
        map.close();
        assert!(map.is_closed() && map.take(1).is_none());
        // These were given back, but the disk may still say that they are in use.
        drop(slots);
        assert!(!map.shrink(5));
        assert_eq!(map.counts(), (10, 10));
    }

    #[test]
    fn slots_can_be_added_and_given_back() {
        let map = SlotMap::new(10);
        let mut slots = map.take(3).unwrap();
        slots.extend(map.take(2).unwrap());
        assert_eq!(runs(&slots), [run(0, 5)]);
        let wall = map.take(1).unwrap();
        slots.extend(map.take(4).unwrap());
        assert_eq!(runs(&slots), [run(0, 5), run(6, 4)]);
        slots.truncate(6);
        assert_eq!(runs(&slots), [run(0, 5), run(6, 1)]);
        slots.truncate(4);
        assert_eq!(runs(&slots), [run(0, 4)]);
        slots.truncate(9);
        assert_eq!((slots.count(), map.counts()), (4, (10, 5)));
        slots.truncate(0);
        assert_eq!((slots.count(), runs(&slots)), (0, vec![]));
        assert_eq!(map.counts(), (10, 9));
        drop((slots, wall));
        assert_eq!(map.counts(), (10, 10));
    }

    #[test]
    fn a_failed_claim_gives_everything_back() {
        let map = SlotMap::new(10);
        let slots = map.claim(&[run(7, 3), run(1, 2)]).unwrap();
        assert_eq!(runs(&slots), [run(7, 3), run(1, 2)]);
        for bad in [run(0, 2), run(8, 1), run(9, 2), run(3, 1), run(4, 0)] {
            assert!(map.claim(&[run(3, 1), bad]).is_none(), "{bad:?}");
            assert_eq!(map.counts(), (10, 5));
        }
        drop(slots);
        assert_eq!(map.counts(), (10, 10));
    }

    /// Compares every place with a simple list of slots, however they are scattered.
    #[test]
    fn each_slot_is_found() {
        for seed in 0..200 {
            let mut random = Random(seed);
            let map = SlotMap::new(200);
            let walls: Vec<_> = (0..200).map(|_| map.take(1).unwrap()).collect();
            let kept = walls.into_iter().filter(|_| random.chance(30));
            let kept: Vec<_> = kept.collect();
            let mut slots = map.none();
            for _ in 0..random.below(6) {
                let count = u32::try_from(random.below(30)).unwrap();
                if let Some(more) = map.take(count) {
                    slots.extend(more);
                }
                slots.truncate(slots.count().saturating_sub(count / 4));
            }
            let all: Vec<_> = slots
                .runs()
                .flat_map(|run| run.first..run.first + run.count)
                .collect();
            assert_eq!(all.len(), slots.count() as usize);
            for (at, &slot) in all.iter().enumerate() {
                let found = slots.find(u32::try_from(at).unwrap()).unwrap();
                let row = all[at..].iter().zip(slot..);
                let row = row.take_while(|(number, expected)| *number == expected);
                assert_eq!(found, run(slot, u32::try_from(row.count()).unwrap()));
            }
            for after in [0, 1, 500] {
                assert!(slots.find(slots.count() + after).is_none());
            }
            drop((slots, kept));
            assert_eq!(map.counts(), (200, 200));
        }
    }
}
