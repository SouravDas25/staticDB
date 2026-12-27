use super::*;
use staticdb_types::testing::Random;

const fn run(first: u32, count: u32) -> Run {
    Run { first, count }
}

/// The same with a simple list, which says for each number whether it is in use.
struct Model(Vec<bool>);

impl Model {
    fn free(&self) -> u32 {
        let free = self.0.iter().filter(|in_use| !**in_use).count();
        u32::try_from(free).unwrap()
    }

    fn numbers(run: Run) -> std::ops::Range<usize> {
        run.first as usize..run.first as usize + run.count as usize
    }

    fn set(&mut self, run: Run, in_use: bool) {
        self.0[Self::numbers(run)].fill(in_use);
    }

    /// What should be taken.
    fn choice(&self, count: u32) -> Option<Vec<usize>> {
        let count = count as usize;
        if count > self.free() as usize {
            return None;
        }
        if count == 0 {
            return Some(Vec::new());
        }
        let row = self.0.windows(count).position(|row| !row.contains(&true));
        Some(match row {
            Some(first) => (first..first + count).collect(),
            None => {
                let free = (0..self.0.len()).filter(|&number| !self.0[number]);
                free.take(count).collect()
            }
        })
    }

    /// Compares every number, and what is kept next to them.
    fn check(&self, map: &Bitmap) {
        assert_eq!(map.total() as usize, self.0.len());
        assert_eq!(map.free(), self.free());
        for (number, &in_use) in (0..).zip(&self.0) {
            assert_eq!(map.all_are(run(number, 1), true), in_use, "{number}");
        }
        let lowest = map.lowest as usize;
        assert!(self.0[..lowest].iter().all(|&in_use| in_use));
        // Nothing may be left over after the end. It would be there again after growing.
        let after = map.words.len() * 64 - self.0.len();
        assert!(after < 64);
        if let Some(last) = map.words.last() {
            assert_eq!(last.leading_zeros() as usize, {
                let in_use = self.0.iter().rposition(|&in_use| in_use);
                let start = (map.words.len() - 1) * 64;
                in_use
                    .filter(|&at| at >= start)
                    .map_or(64, |at| 63 - (at - start))
            });
        }
    }
}

fn numbers(runs: &[Run]) -> Vec<usize> {
    runs.iter().copied().flat_map(Model::numbers).collect()
}

#[test]
fn numbers_are_chosen_as_designed() {
    let mut map = Bitmap::new(200);
    assert_eq!(map.take(1).unwrap(), [run(0, 1)]);
    let hole = map.take(3).unwrap();
    assert_eq!(map.take(1).unwrap(), [run(4, 1)]);
    let large_hole = map.take(100).unwrap();
    assert_eq!(map.take(90).unwrap(), [run(105, 90)]);
    map.release(hole[0]);
    map.release(large_hole[0]);

    // The first row that is long enough, although there are free ones before it.
    assert_eq!(map.take(4).unwrap(), [run(5, 4)]);
    assert_eq!(map.take(2).unwrap(), [run(1, 2)]);
    // No row is long enough for this, so it takes everything that is free.
    let rest = map.take(map.free()).unwrap();
    assert_eq!(rest, [run(3, 1), run(9, 96), run(195, 5)]);
    assert_eq!((map.free(), map.take(1)), (0, None));
    map.grow(201);
    assert_eq!(map.take(1).unwrap(), [run(200, 1)]);
}

#[test]
fn full_words_are_skipped() {
    let mut map = Bitmap::new(64 * 1000);
    assert_eq!(map.take(64 * 1000).unwrap(), [run(0, 64_000)]);
    assert!(map.words.iter().all(|&word| word == u64::MAX));
    // The only free ones are at the borders of words, far behind full ones.
    for free in [run(63_999, 1), run(63_936, 1), run(6_399, 2)] {
        map.release(free);
        assert_eq!(map.take(free.count).unwrap(), [free]);
        assert_eq!(map.free(), 0);
    }
}

#[test]
fn the_search_for_a_row_ends() {
    // Single free numbers, and then a long row.
    let scattered = |singles: u32| {
        let mut map = Bitmap::new(2 * singles + 5000);
        for number in 0..singles {
            assert!(map.claim(run(2 * number + 1, 1)));
        }
        map
    };
    let row_after = |singles: u32| run(2 * singles, 2);
    assert_eq!(scattered(999).take(2).unwrap(), [row_after(999)]);
    assert_eq!(scattered(1000).take(2).unwrap(), [run(0, 1), run(2, 1)]);
    // The more is wanted, the longer it may take.
    assert_eq!(scattered(2999).take(3000).unwrap(), [run(5998, 3000)]);
    assert_eq!(scattered(3000).take(3000).unwrap().len(), 3000);
}

/// Every way in which ten numbers around the border of two words can be in use.
#[test]
fn every_small_pattern() {
    const BEFORE: usize = 59;
    for pattern in 0..1_u32 << 10 {
        let mut in_use = vec![true; BEFORE];
        in_use.extend((0..10).map(|bit| pattern >> bit & 1 == 1));
        let mut model = Model(in_use);
        let mut map = Bitmap::new(69);
        for number in 0..69 {
            if model.0[number as usize] {
                assert!(map.claim(run(number, 1)));
            }
        }
        model.check(&map);

        for count in 0..=11 {
            let mut map = map.clone();
            let taken = map.take(count);
            assert_eq!(taken.as_deref().map(numbers), model.choice(count));
            let taken = taken.unwrap_or_default();
            // Neighbors are one run, not two.
            let touch = |pair: &[Run]| pair[0].end() == Some(pair[1].first);
            assert!(!taken.windows(2).any(touch));
            for run in &taken {
                model.set(*run, true);
            }
            model.check(&map);
            for run in &taken {
                map.release(*run);
                model.set(*run, false);
            }
            model.check(&map);
        }
        for first in 57..70 {
            for count in 0..=12 {
                let mut map = map.clone();
                let wanted = run(first, count);
                let numbers = Model::numbers(wanted);
                let is_free = count > 0 && numbers.end <= 69 && !model.0[numbers].contains(&true);
                assert_eq!(map.claim(wanted), is_free, "{wanted:?}");
                if is_free {
                    model.set(wanted, true);
                }
                model.check(&map);
                if is_free {
                    model.set(wanted, false);
                }
            }
        }
        for total in 57..70 {
            let mut map = map.clone();
            let can_shrink = total < 69 && !model.0[total as usize..].contains(&true);
            assert_eq!(map.shrink(total), can_shrink);
            if can_shrink {
                Model(model.0[..total as usize].to_vec()).check(&map);
            } else {
                model.check(&map);
            }
        }
    }
}

/// Long random use, checked against the simple list after every step.
#[test]
fn random_use() {
    for seed in 0..200 {
        let mut random = Random(seed);
        let total = random.below(300);
        let mut model = Model(vec![false; total]);
        let mut map = Bitmap::new(u32::try_from(total).unwrap());
        let mut owned: Vec<Vec<Run>> = Vec::new();
        for _ in 0..300 {
            match random.below(100) {
                0..50 => {
                    let count = u32::try_from(random.below(90)).unwrap();
                    let taken = map.take(count);
                    assert_eq!(taken.as_deref().map(numbers), model.choice(count));
                    if let Some(taken) = taken {
                        taken.iter().for_each(|run| model.set(*run, true));
                        owned.push(taken);
                    }
                }
                50..90 if !owned.is_empty() => {
                    for run in owned.swap_remove(random.below(owned.len())) {
                        map.release(run);
                        model.set(run, false);
                    }
                }
                90..95 => {
                    let total = (model.0.len() + random.below(90)).saturating_sub(9);
                    map.grow(u32::try_from(total).unwrap());
                    model.0.resize(total.max(model.0.len()), false);
                }
                _ => {
                    let total = model.0.len().saturating_sub(random.below(90));
                    let is_free = !model.0[total..].contains(&true);
                    let shrinks = is_free && total < model.0.len();
                    assert_eq!(map.shrink(u32::try_from(total).unwrap()), shrinks);
                    if shrinks {
                        model.0.truncate(total);
                    }
                }
            }
            model.check(&map);
        }
    }
}

#[test]
fn nonsense_changes_nothing() {
    let mut map = Bitmap::new(10);
    assert!(map.claim(run(1, 2)) && map.claim(run(7, 3)));
    for bad in [
        run(0, 2),
        run(2, 2),
        run(6, 2),
        run(9, 1),
        run(5, 0),
        run(10, 1),
        run(3, 8),
        run(u32::MAX, 1),
        run(u32::MAX, 2),
        run(2, u32::MAX),
    ] {
        assert!(!map.claim(bad), "{bad:?}");
        assert_eq!(map.free(), 5);
        // Giving back what nobody has would give it to two owners later.
        let mut copy = map.clone();
        let release = std::panic::AssertUnwindSafe(|| copy.release(bad));
        let is_refused = std::panic::catch_unwind(release).is_err();
        assert_eq!(is_refused, bad != run(9, 1) && bad.count > 0, "{bad:?}");
        assert_eq!(copy.free(), if bad == run(9, 1) { 6 } else { 5 });
    }
    assert_eq!(map.take(5).unwrap(), [run(0, 1), run(3, 4)]);
}

#[test]
fn there_can_be_no_numbers() {
    let mut map = Bitmap::new(0);
    assert_eq!((map.take(0), map.take(1)), (Some(Vec::new()), None));
    assert!(!map.claim(run(0, 1)) && !map.shrink(0));
    map.grow(1);
    assert!(map.claim(run(0, 1)) && !map.shrink(0));
    map.release(run(0, 1));
    assert!(map.shrink(0));
    assert_eq!((map.total(), map.free()), (0, 0));
}

/// The largest map there can be, for a file of 256 TiB. It takes 512 MiB of memory.
#[test]
#[ignore = "takes much memory"]
fn the_largest_map() {
    let mut map = Bitmap::new(u32::MAX);
    assert_eq!(map.take(u32::MAX - 1).unwrap(), [run(0, u32::MAX - 1)]);
    assert_eq!(map.take(1).unwrap(), [run(u32::MAX - 1, 1)]);
    assert_eq!(map.take(1), None);
    map.release(run(u32::MAX - 1, 1));
    assert!(map.shrink(u32::MAX - 1));
}
