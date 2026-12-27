//! Which numbers are free, with one bit for each.
//!
//! StaticDB uses it for the slots of its page file, but it knows nothing about files. It looks
//! at 64 numbers at a time: if all bits of a word are set, nothing in it is free, and it goes
//! on to the next one. A file of 4 TiB has 67 million slots, and their bits take 8 MiB.

/// Numbers next to each other: `count` of them, starting at `first`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// The lowest number.
    pub first: u32,
    /// How many numbers there are.
    pub count: u32,
}

impl Run {
    /// The first number after it, or `None` if that is more than a number can be.
    #[must_use]
    pub const fn end(self) -> Option<u32> {
        self.first.checked_add(self.count)
    }
}

/// How many bits a word has.
const WORD: u32 = u64::BITS;

/// How many free rows are looked at before the lowest numbers have to do. If someone wants
/// more numbers than this, it is that many rows. A search in 4 TiB of scattered slots would
/// otherwise take about 200 ms, and everybody else would wait for it.
const MOST_ROWS: u32 = 1000;

/// The numbers from 0 up to a total. Each of them is free or in use.
#[derive(Debug, Clone)]
pub struct Bitmap {
    /// A bit is set if its number is in use. Bits from `total` on are not set.
    words: Vec<u64>,
    total: u32,
    free: u32,
    /// All numbers before this one are in use, so nobody has to look there.
    lowest: u32,
}

impl Bitmap {
    /// This many numbers. All of them are free.
    #[must_use]
    pub fn new(total: u32) -> Self {
        Self {
            words: vec![0; words_for(total)],
            total,
            free: total,
            lowest: 0,
        }
    }

    /// How many numbers there are.
    #[must_use]
    pub const fn total(&self) -> u32 {
        self.total
    }

    /// How many of them are free.
    #[must_use]
    pub const fn free(&self) -> u32 {
        self.free
    }

    /// Takes free numbers, or gives `None` if there are too few. It takes the first row that is
    /// long enough. If it does not find one soon, it takes the lowest numbers, wherever they
    /// are.
    #[must_use]
    pub fn take(&mut self, count: u32) -> Option<Vec<Run>> {
        if count > self.free {
            return None;
        }
        if count == 0 {
            return Some(Vec::new());
        }
        self.lowest = self.find(self.lowest, false);
        let runs = match self.first_row(count) {
            Some(run) => vec![run],
            None => self.lowest_numbers(count),
        };
        for &run in &runs {
            self.mark(run);
        }
        Some(runs)
    }

    /// Takes exactly these numbers. Gives `false`, and changes nothing, if there are none, or
    /// if one of them is in use or does not exist.
    #[must_use]
    pub fn claim(&mut self, run: Run) -> bool {
        let exists = run.end().is_some_and(|end| end <= self.total);
        let is_free = exists && run.count > 0 && self.all_are(run, false);
        if is_free {
            self.mark(run);
        }
        is_free
    }

    /// Makes numbers free again.
    ///
    /// # Panics
    ///
    /// If one of them is not in use. Two owners would think that it is theirs.
    pub fn release(&mut self, run: Run) {
        let exists = run.end().is_some_and(|end| end <= self.total);
        assert!(exists && self.all_are(run, true), "{run:?} is not in use");
        for (word, mask) in parts(run) {
            self.words[word] &= !mask;
        }
        self.free += run.count;
        if run.count > 0 {
            self.lowest = self.lowest.min(run.first);
        }
    }

    /// Adds free numbers at the end, up to this total. A lower one changes nothing.
    pub fn grow(&mut self, total: u32) {
        if let Some(added) = total.checked_sub(self.total) {
            self.words.resize(words_for(total), 0);
            self.free += added;
            self.total = total;
        }
    }

    /// Removes the numbers from this one on. Gives `false`, and changes nothing, if one of them
    /// is in use or if there are none.
    #[must_use]
    pub fn shrink(&mut self, total: u32) -> bool {
        if total >= self.total || self.find(total, true) < self.total {
            return false;
        }
        self.free -= self.total - total;
        self.total = total;
        self.words.truncate(words_for(total));
        // `lowest` cannot be higher than the total now, because that number was free.
        true
    }

    /// The first number from `from` on that is in use, or that is free. Gives the total if
    /// there is none.
    fn find(&self, from: u32, in_use: bool) -> u32 {
        // A word that has nothing of the kind is 0 after this.
        let flip = if in_use { 0 } else { u64::MAX };
        let first = (from / WORD) as usize;
        let mut hidden = !(u64::MAX << (from % WORD));
        for (at, word) in self.words.iter().enumerate().skip(first) {
            let bits = (word ^ flip) & !hidden;
            if bits != 0 {
                let start = u32::try_from(at).expect("numbers have 32 bits") * WORD;
                // Bits after the total are not set, so they look free.
                return self.total.min(start + bits.trailing_zeros());
            }
            hidden = 0;
        }
        self.total
    }

    /// The first row of free numbers that is long enough, cut to this length. It gives up after
    /// [`MOST_ROWS`].
    fn first_row(&self, count: u32) -> Option<Run> {
        let mut first = self.lowest;
        for _ in 0..count.max(MOST_ROWS) {
            if self.total - first < count {
                break;
            }
            let end = self.find(first, true);
            if end - first >= count {
                return Some(Run { first, count });
            }
            first = self.find(end, false);
        }
        None
    }

    /// The lowest free numbers. The caller has checked that there are enough.
    fn lowest_numbers(&self, mut count: u32) -> Vec<Run> {
        let mut runs = Vec::new();
        let mut first = self.lowest;
        while count > 0 {
            let end = self.find(first, true);
            let run = Run {
                first,
                count: count.min(end - first),
            };
            runs.push(run);
            count -= run.count;
            first = self.find(end, false);
        }
        runs
    }

    /// Whether all of them are in use, or all of them free. They have to exist.
    fn all_are(&self, run: Run, in_use: bool) -> bool {
        let wanted = if in_use { u64::MAX } else { 0 };
        parts(run).all(|(word, mask)| (self.words[word] ^ wanted) & mask == 0)
    }

    /// Notes that these are in use. They have to be free.
    fn mark(&mut self, run: Run) {
        for (word, mask) in parts(run) {
            self.words[word] |= mask;
        }
        self.free -= run.count;
    }
}

const fn words_for(total: u32) -> usize {
    total.div_ceil(WORD) as usize
}

/// The words that hold these numbers, each with the bits that belong to them.
fn parts(run: Run) -> impl Iterator<Item = (usize, u64)> {
    let end = run.first + run.count;
    let words = run.first / WORD..end.div_ceil(WORD);
    let words = if run.count == 0 { 0..0 } else { words };
    words.map(move |word| {
        let start = word * WORD;
        let from = run.first.saturating_sub(start);
        let after = WORD - (end - start).min(WORD);
        (word as usize, (u64::MAX << from) & (u64::MAX >> after))
    })
}

#[cfg(test)]
mod tests;
