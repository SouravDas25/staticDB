//! Merges sorted tables, so that old values and deleted keys no longer take up space.
//!
//! It works in small steps. Each one moves the objects of one range of keys to the next
//! deeper level, together with the tables that are in that range already. What was moved
//! no longer counts in the table it came from, and the table is gone once it was moved
//! completely. So a step never needs much free space, however large the store is.
//!
//! What a store has outside of its own ranges is dead: another store has it now. Tables with
//! nothing else are dropped, and merging leaves dead objects out. It also leaves out what is not
//! needed any more, see [`crate::clearing`].

#[cfg(test)]
mod tests;

use std::cmp::Ordering;
use std::io;
use std::ops::Range;
use std::panic::resume_unwind;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{self, AtomicBool};
use std::thread::{self, ScopedJoinHandle};

use crate::clearing::{Clearing, Marks, Questions};
use crate::large::LargeId;
use crate::levels::{Part, Tables, with_ends};
use crate::manifest::Change;
use crate::table::{BLOCK, Builder, Cursor, Kind, UnflushedTable};
use staticdb_files::{PageFile, Pages, WriteError, room_for};
use staticdb_types::{Bound, CommitNo, Error, KeyHash, KeyHasher, Ranges, Territory};

/// When and how much to merge. All sizes are in blocks.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// New tables are merged once there are this many.
    pub new_tables: usize,
    /// How many times larger each level is than the one above it.
    pub ratio: u32,
    /// There is no level that would be smaller than this, except for the deepest one.
    pub smallest_level: u32,
    /// The size of a table in a level.
    pub table: u32,
    /// The most new tables that are merged together, by size.
    pub new_together: u32,
    /// How much of the deeper level one step writes again.
    pub step: u32,
}

impl Limits {
    pub const NORMAL: Self = Self {
        new_tables: 4,
        ratio: 10,
        smallest_level: 1 << 16, // 256 MiB
        table: 1 << 14,          // 64 MiB
        new_together: 1 << 17,   // 512 MiB
        step: 1 << 16,           // 256 MiB
    };
}

impl Limits {
    /// About the most bytes of the page file that one step takes before it gives others back.
    pub const fn most_room(&self) -> u64 {
        let blocks = self.new_together + self.step;
        let data = (blocks + self.table) as u64 * BLOCK as u64;
        // The end of each table takes more room than it needs.
        room_for(data) + (blocks / self.table) as u64 * room_for(1)
    }
}

/// What merging is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    /// Keep the levels in shape, with little work.
    Normal,
    /// The store is full, so even a little old data is worth merging.
    FreeSpace,
    /// Bring everything up to this commit to the deepest level, and leave nothing dead there.
    Everything(CommitNo),
}

/// Which data of the sorted tables still counts. It has to be from the same moment as the
/// tables. Otherwise, what the store has just taken over would look dead.
pub struct Borders {
    /// What the manifest says.
    pub territory: Arc<Territory>,
    /// The last commit that was in sorted tables then.
    pub last_commit: CommitNo,
    /// Whether tables are written again only to get rid of dead data.
    pub is_cleaning: bool,
    /// Which objects are not needed any more, wherever they are.
    pub clearing: Arc<Clearing>,
}

impl Borders {
    /// Whether nothing in this table counts any more.
    fn is_dead(&self, part: &Part, end: Option<&Bound>) -> bool {
        !self.territory.own.overlaps(part.hashes(end))
    }

    /// Whether this table should be written again, because it can have some dead data.
    fn is_dirty(&self, part: &Part, end: Option<&Bound>, goal: Goal) -> bool {
        let is_wanted = match goal {
            Goal::Normal => self.is_cleaning,
            Goal::FreeSpace => true,
            // Afterwards it is clean up to a later commit. So this ends, even if more and more
            // ranges are given away meanwhile.
            Goal::Everything(last) => part.clean < last,
        };
        let mut given = self.territory.given.iter();
        is_wanted
            && !part.table.is_damaged()
            && given.any(|&(range, commit)| part.may_have(end, range, commit))
    }
}

/// In a full store, this share of the deepest level is worth merging everything for: 2%.
const WORTH_FREEING: f64 = 0.02;

/// What to merge next.
pub struct Step {
    /// New tables, oldest first, or one table of a level. All of them have the same start.
    from: Vec<Part>,
    /// The tables of the deeper level that are in the same range.
    into: Vec<Part>,
    /// Which level they go to, counted from the deepest one, which is 0.
    level: usize,
    /// Where the range ends. `None` means that it goes to the end of `from`.
    end: Option<Bound>,
    /// Nothing in `from` is after this.
    from_end: Option<Bound>,
    /// Nothing in `from` counts any more, so it is only dropped.
    is_dead: bool,
}

/// What a step has done.
pub struct Merged {
    /// The new tables. They are flushed, but nobody knows about them yet.
    finished: Vec<Part>,
    /// The tables of the deeper level that they take the place of.
    replaced: Vec<Part>,
    /// Where the next key in the tables of `from` is, or `None` if they are used up.
    rest: Option<Bound>,
    /// The large values of the objects that were left out because they are not needed.
    pub unneeded: Vec<LargeId>,
}

/// Why a step was not finished. The tables are as they were before.
#[derive(Debug)]
pub enum Failure {
    /// A table could not be read. If it is damaged, it is marked, so no step uses it again.
    Read(Error),
    Write(WriteError),
    /// The store is being closed.
    Interrupted,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Read(error)
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Write(WriteError::Write(error))
    }
}

/// Whether a full store should save this many deletes from memory early, because merging
/// them frees much space.
pub fn is_worth_saving(tables: &Tables, deletes: usize) -> bool {
    let parts = tables.levels.iter().flatten().chain(&tables.new);
    let (_, objects) = size_and_objects(parts);
    #[expect(clippy::cast_precision_loss, reason = "it is only an estimate")]
    let deletes = deletes as f64;
    deletes > 0.0 && objects > 0.0 && deletes / objects >= WORTH_FREEING
}

/// How many blocks and how many objects these tables have.
fn size_and_objects<'a>(parts: impl Iterator<Item = &'a Part>) -> (f64, f64) {
    parts.fold((0.0, 0.0), |(size, objects), part| {
        let table = &part.table;
        (
            size + f64::from(table.blocks()),
            objects + f64::from(table.objects()),
        )
    })
}

/// Decides what to merge next, or gives `None` if everything is good as it is.
pub fn pick(tables: &Tables, limits: &Limits, goal: Goal, borders: &Borders) -> Option<Step> {
    let dead = step_for_dead(tables, borders);
    if dead.is_some() {
        return dead;
    }
    let sizes = Sizes::new(tables, limits);
    let mut choices = Vec::new();
    if !tables.new.is_empty() {
        choices.push((sizes.need_of_new(goal, borders), None));
    }
    // If several need it just as much, the highest level comes first. Then what comes down
    // from there is merged into the deeper levels only once.
    for (level, parts) in tables.levels.iter().enumerate().skip(1).rev() {
        if !parts.is_empty() {
            choices.push((sizes.need(level, goal), Some(level)));
        }
    }
    choices.retain(|&(need, _)| need >= 1.0);
    choices.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    let step = choices.into_iter().find_map(|(_, level)| match level {
        None => step_from_new(tables, limits, &sizes, goal),
        Some(level) => step_from_level(tables, limits, level, &sizes, goal),
    });
    // What is merged anyway does not have to be cleaned before.
    step.or_else(|| step_for_dirty(tables, goal, borders))
}

/// Drops all tables of which nothing counts any more. They do not even have to be read, so it
/// does not matter if they are damaged.
fn step_for_dead(tables: &Tables, borders: &Borders) -> Option<Step> {
    let new = tables.new.iter();
    let new = new.filter(|part| borders.is_dead(part, None));
    let mut from: Vec<_> = new.cloned().collect();
    for level in &tables.levels {
        let mut is_after_damage = false;
        for (part, end) in with_ends(level) {
            // The one after a damaged one has to stay. See `step_from_level`.
            if borders.is_dead(part, end) && !is_after_damage {
                from.push(part.clone());
            } else {
                is_after_damage = part.table.is_damaged();
            }
        }
    }
    (!from.is_empty()).then(|| Step {
        from,
        into: Vec::new(),
        level: 0,
        end: None,
        from_end: None,
        is_dead: true,
    })
}

/// Writes a table that is partly dead again, in the same place. The deeper it is, the more
/// that can free.
pub fn step_for_dirty(tables: &Tables, goal: Goal, borders: &Borders) -> Option<Step> {
    let levels = tables.levels.iter().enumerate();
    let mut all = levels.flat_map(|(level, parts)| {
        let parts = with_ends(parts);
        parts.map(move |(part, end)| (level, part, end))
    });
    // One that is dead, but has to stay, would be gone afterwards.
    let (level, part, end) = all
        .find(|&(_, part, end)| borders.is_dirty(part, end, goal) && !borders.is_dead(part, end))?;
    Some(Step {
        from: vec![part.clone()],
        into: Vec::new(),
        level,
        end: None,
        from_end: end.cloned(),
        is_dead: false,
    })
}

/// Whether the goal is to move this part all the way down.
fn has_to_go(part: &Part, goal: Goal) -> bool {
    matches!(goal, Goal::Everything(last) if part.table.first_commit() <= last)
}

/// How large the levels are, and how large they should be.
struct Sizes<'a> {
    tables: &'a Tables,
    limits: &'a Limits,
    /// How large each level should be. The deepest one has no limit.
    wanted: Vec<f64>,
    /// The level that new tables go to.
    top: usize,
    /// The first level without tables above all others.
    first_empty: usize,
    /// How many blocks the deepest level has, and how many of them each object takes.
    deepest: f64,
    average: f64,
}

impl<'a> Sizes<'a> {
    fn new(tables: &'a Tables, limits: &'a Limits) -> Self {
        let deepest = tables.levels.first().map_or(&[][..], Vec::as_slice);
        let (size, objects) = size_and_objects(deepest.iter());

        let mut wanted = vec![f64::INFINITY];
        let mut next = size / f64::from(limits.ratio);
        while next >= f64::from(limits.smallest_level) {
            wanted.push(next);
            next /= f64::from(limits.ratio);
        }
        // A level that is too many has to be emptied, but it is still above the others.
        let used = tables.levels.iter().rposition(|level| !level.is_empty());
        let mut top = (wanted.len() - 1).max(used.unwrap_or(0));
        // Nothing can be merged into a damaged table. Above it, merging goes on.
        while tables
            .levels
            .get(top)
            .is_some_and(|level| has_damage(level))
        {
            top += 1;
        }
        Self {
            tables,
            limits,
            top,
            first_empty: used.map_or(0, |used| used + 1),
            wanted,
            deepest: size,
            average: if objects > 0.0 { size / objects } else { 0.0 },
        }
    }

    /// The size of a part, and of what its deletes will set free further down.
    fn weight(&self, part: &Part) -> f64 {
        f64::from(part.table.blocks()) + self.freed(part)
    }

    fn freed(&self, part: &Part) -> f64 {
        f64::from(part.table.deletes()) * self.average
    }

    /// How much new tables need to be merged. Nothing is done below 1.
    #[expect(clippy::cast_precision_loss, reason = "there are only a few tables")]
    fn need_of_new(&self, goal: Goal, borders: &Borders) -> f64 {
        let new = &self.tables.new;
        let is_started = new.first().is_some_and(|part| part.start != Bound::START);
        if matches!(goal, Goal::Everything(_)) {
            let has_to_go = new.first().is_some_and(|part| has_to_go(part, goal));
            return if has_to_go { f64::INFINITY } else { 0.0 };
        }
        if is_started {
            return f64::INFINITY;
        }
        let count = new.len() as f64 / self.limits.new_tables as f64;
        let freed: f64 = new.iter().map(|part| self.freed(part)).sum();
        let mut need = count.max(freed / f64::from(self.limits.smallest_level));
        if new.iter().any(|part| borders.is_dirty(part, None, goal)) {
            need = need.max(1.0);
        }
        match goal {
            Goal::FreeSpace => need.max(self.need_in_full_store(new)),
            _ => need,
        }
    }

    fn need_in_full_store(&self, parts: &[Part]) -> f64 {
        if self.deepest == 0.0 {
            // There is nothing to write again, so merging them costs little.
            return f64::INFINITY;
        }
        let weight: f64 = parts.iter().map(|part| self.weight(part)).sum();
        weight / (self.deepest * WORTH_FREEING)
    }

    fn need(&self, level: usize, goal: Goal) -> f64 {
        let parts = &self.tables.levels[level];
        let weight: f64 = parts.iter().map(|part| self.weight(part)).sum();
        match (goal, self.wanted.get(level)) {
            (Goal::Everything(_), _) => {
                let has_to_go = parts.iter().any(|part| has_to_go(part, goal));
                if has_to_go { f64::INFINITY } else { 0.0 }
            }
            (_, None) => f64::INFINITY,
            (Goal::Normal, Some(wanted)) => weight / wanted,
            (Goal::FreeSpace, Some(wanted)) => {
                (weight / wanted).max(self.need_in_full_store(parts))
            }
        }
    }
}

fn has_damage(parts: &[Part]) -> bool {
    parts.iter().any(|part| part.table.is_damaged())
}

/// The oldest new tables go to the highest level.
fn step_from_new(tables: &Tables, limits: &Limits, sizes: &Sizes<'_>, goal: Goal) -> Option<Step> {
    let oldest = tables.new.first()?;
    if oldest.table.is_damaged() {
        // It cannot be merged, but the newer ones cannot go below it either. As a level of
        // its own, it is out of the way.
        return Some(Step {
            from: vec![oldest.clone()],
            into: Vec::new(),
            level: sizes.first_empty,
            end: None,
            from_end: None,
            is_dead: false,
        });
    }
    let mut size = 0;
    let from: Vec<Part> = tables
        .new
        .iter()
        .take_while(|part| {
            let is_first = size == 0;
            size += part.table.blocks();
            // Those with another start have not been merged as far as the first ones.
            part.start == oldest.start
                && !part.table.is_damaged()
                && (is_first || size <= limits.new_together)
                && (has_to_go(part, goal) || !matches!(goal, Goal::Everything(_)))
        })
        .cloned()
        .collect();
    let deeper = tables.levels.get(sizes.top);
    let deeper = deeper.map_or(&[][..], Vec::as_slice);
    make_step(from, None, deeper, sizes.top, limits)
}

/// The table that is worth it most: it moves much, and little has to be written again.
fn step_from_level(
    tables: &Tables,
    limits: &Limits,
    level: usize,
    sizes: &Sizes<'_>,
    goal: Goal,
) -> Option<Step> {
    let (parts, deeper) = (&tables.levels[level], &tables.levels[level - 1]);
    let end = |at: usize| parts.get(at + 1).map(|next| &next.start);
    let gain = |at: usize| {
        let range = overlap(deeper, &parts[at].start, end(at));
        let rewritten: f64 = deeper[range]
            .iter()
            .map(|part| f64::from(part.table.blocks()))
            .sum();
        sizes.weight(&parts[at]) / (rewritten + f64::from(parts[at].table.blocks()))
    };
    let wanted = |at: &usize| {
        let part = &parts[*at];
        let has_to_go = has_to_go(part, goal) || !matches!(goal, Goal::Everything(_));
        // A part also covers the gap up to the next one. If the part after a damaged one went
        // away, nothing from above could be merged into its range any more either.
        let is_after_damage = *at > 0 && parts[at - 1].table.is_damaged();
        has_to_go && !part.table.is_damaged() && !is_after_damage
    };
    let mut best: Vec<_> = (0..parts.len())
        .filter(wanted)
        .map(|at| (gain(at), at))
        .collect();
    best.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    best.into_iter()
        .find_map(|(_, at)| make_step(vec![parts[at].clone()], end(at), deeper, level - 1, limits))
}

/// `from_end` is where the last part of `from` ends. Gives `None` if the range starts with a
/// damaged table.
fn make_step(
    from: Vec<Part>,
    from_end: Option<&Bound>,
    deeper: &[Part],
    level: usize,
    limits: &Limits,
) -> Option<Step> {
    let range = overlap(deeper, &from[0].start, from_end);
    let mut size = 0;
    let count = deeper[range.clone()]
        .iter()
        .take_while(|part| {
            let is_first = size == 0;
            size += part.table.blocks();
            !part.table.is_damaged() && (is_first || size <= limits.step)
        })
        .count();
    if count == 0 && !range.is_empty() {
        return None;
    }
    let into = &deeper[range.start..range.start + count];
    Some(Step {
        end: (count < range.len()).then(|| deeper[range.start + count].start.clone()),
        from,
        into: into.to_vec(),
        level,
        from_end: from_end.cloned(),
        is_dead: false,
    })
}

/// The parts of a level that hold something between `start` and `end`.
fn overlap(level: &[Part], start: &Bound, end: Option<&Bound>) -> Range<usize> {
    let first = level.partition_point(|part| part.start <= *start);
    let first = first.saturating_sub(1);
    let last = end.map_or(level.len(), |end| {
        level.partition_point(|part| part.start < *end)
    });
    first..last.max(first)
}

impl Step {
    /// Merges the tables, except for what is dead or not needed. It uses one thread for each open file, as
    /// far as there is enough to do. The borders are those that it was picked with.
    pub fn run(
        &self,
        borders: &Borders,
        pages: &Pages,
        hasher: &KeyHasher,
        files: &mut [PageFile],
        table_blocks: u32,
        is_closing: &AtomicBool,
    ) -> Result<Merged, Failure> {
        if self.is_dead {
            return Ok(Merged {
                finished: Vec::new(),
                replaced: Vec::new(),
                rest: None,
                unneeded: Vec::new(),
            });
        }
        if has_damage(&self.from) {
            // It only gets another place.
            return Ok(Merged {
                finished: self.from.clone(),
                replaced: Vec::new(),
                rest: None,
                unneeded: Vec::new(),
            });
        }
        let ranges = self.ranges(hasher, &mut files[0], table_blocks)?;
        let rest = match &self.end {
            None => None,
            Some(end) => self.next_key(end, hasher, &mut files[0])?.map(|next| {
                // Without the key, it is before all keys with that hash. That is shorter, but
                // some of them can be before the end.
                let before = Bound {
                    hash: next.hash,
                    key: None,
                };
                before.max(end.clone())
            }),
        };

        let mut slices = Vec::new();
        for range in &ranges {
            let size = self.size_of(range, &mut files[0])?;
            let count = files.len() / ranges.len();
            let count = count.min((size / table_blocks) as usize);
            slices.extend(range.clone().split(count, self.from_end.as_ref()));
        }
        let all = || self.from.iter().chain(&self.into);
        let first_commit = all().map(|part| part.table.first_commit()).min();
        let cleared = all().map(|part| part.marks.cleared).min();
        // Usually all of them are cleared already. Then nobody has to ask again.
        let kept = Kept {
            own: &borders.territory.own,
            questions: borders.clearing.ask(cleared.unwrap_or_default()),
        };
        let merge = |slice: &Slice, file: &mut PageFile| {
            let size = self.size_of(slice, file)?;
            // All tables get about the same size, instead of a small one at the end.
            let tables = (size + table_blocks / 2) / table_blocks;
            let output = Output {
                pages,
                has_filter: self.level > 0,
                table_blocks: size / tables.max(1),
                first_commit: first_commit.expect("there is at least one table"),
                first_start: slice.start.clone(),
                building: None,
                finished: Finished::default(),
            };
            self.merge(slice, output, &kept, hasher, file, is_closing)
        };
        let mut finished = Finished {
            tables: Vec::with_capacity(slices.len()),
            unneeded: Vec::new(),
        };
        // There can be more slices than threads, if only some of the tables are needed.
        for slices in slices.chunks(files.len()) {
            finished.add(on_threads(slices, files, &merge)?);
        }

        let (starts, tables): (Vec<_>, Vec<_>) = finished.tables.into_iter().unzip();
        let tables = UnflushedTable::flush(tables, pages).map_err(Failure::Write)?;
        let parts = starts.into_iter().zip(tables).map(|(start, table)| Part {
            table: Arc::new(table),
            start,
            clean: borders.last_commit,
            marks: Marks::cleared(kept.questions.cleared()),
        });
        Ok(Merged {
            finished: parts.collect(),
            replaced: ranges
                .iter()
                .flat_map(|range| self.deeper_in(range))
                .cloned()
                .collect(),
            rest,
            unneeded: finished.unneeded,
        })
    }

    /// The first key of `from` after this place.
    fn next_key(
        &self,
        start: &Bound,
        hasher: &KeyHasher,
        file: &mut PageFile,
    ) -> Result<Option<Bound>, Error> {
        let mut first: Option<Bound> = None;
        for part in &self.from {
            let start = start.max(&part.start);
            if let Some(key) = Cursor::first_key(&part.table, start, hasher, file)? {
                first = Some(first.map_or(key.clone(), |first| first.min(key)));
            }
        }
        Ok(first)
    }

    /// The ranges in which there is something to do. A table of the deeper level stays as it
    /// is if nothing in `from` belongs into its range. That is common if `from` has only a
    /// few keys.
    fn ranges(
        &self,
        hasher: &KeyHasher,
        file: &mut PageFile,
        table_blocks: u32,
    ) -> Result<Vec<Slice>, Error> {
        let whole = self.start();
        if self.into.is_empty() {
            return Ok(vec![Slice {
                start: whole.clone(),
                end: self.end.clone(),
            }]);
        }
        // The first one also takes over what is before it.
        let rest = self.into[1..].iter().map(|part| &part.start);
        let starts: Vec<&Bound> = std::iter::once(whole).chain(rest).collect();
        let end = |at: usize| starts.get(at + 1).copied().or(self.end.as_ref());
        let mut is_needed = Vec::with_capacity(starts.len());
        for (at, start) in starts.iter().enumerate() {
            let next = self.next_key(start, hasher, file)?;
            is_needed.push(next.is_some_and(|next| end(at).is_none_or(|end| next < *end)));
        }

        let mut ranges: Vec<Slice> = Vec::new();
        for (at, part) in self.into.iter().enumerate() {
            // A small one is merged with its neighbour, or there would be more and more.
            let is_small = part.table.blocks() < table_blocks / 2;
            let neighbours = &is_needed[at.saturating_sub(1)..is_needed.len().min(at + 2)];
            if !is_needed[at] && !(is_small && neighbours.contains(&true)) {
                continue;
            }
            match ranges.last_mut() {
                Some(last) if last.end.as_ref() == Some(starts[at]) => {
                    last.end = end(at).cloned();
                }
                _ => ranges.push(Slice {
                    start: starts[at].clone(),
                    end: end(at).cloned(),
                }),
            }
        }
        Ok(ranges)
    }

    /// Merges one slice on its own.
    fn merge(
        &self,
        slice: &Slice,
        mut output: Output<'_>,
        kept: &Kept<'_>,
        hasher: &KeyHasher,
        file: &mut PageFile,
        is_closing: &AtomicBool,
    ) -> Result<Finished, Failure> {
        let is_deepest = self.level == 0;
        let mut runs = Vec::with_capacity(self.from.len() + 1);
        let from = self.from.iter().map(slice::from_ref);
        for parts in from.chain([self.deeper_in(slice)]) {
            runs.push(Run::open(parts, &slice.start, hasher, file)?);
        }
        while let Some(newest) = next_object(&runs) {
            let cursor = runs[newest].cursor.as_ref().expect("it has an object");
            let key = cursor.key();
            if let Some(end) = &slice.end
                && end.is_before(key.hash, key.key)
            {
                break;
            }
            if kept.own.contains(key.hash) {
                let entry = cursor.entry();
                if !kept.questions.is_needed(key.key) {
                    let owner = entry.large_value();
                    let value = owner.map(|owner| (hasher.id(key.key), owner));
                    output.finished.unneeded.extend(value);
                } else if entry.kind != Kind::Delete || !is_deepest {
                    // Nothing is below the deepest level, so a deleted key can be forgotten.
                    output.add(cursor)?;
                }
            }
            // Older changes to the same key are gone from now on.
            for at in 0..runs.len() {
                if at != newest && runs[at].is_at_same_key(&runs[newest]) {
                    runs[at].advance(hasher, file)?;
                }
            }
            runs[newest].advance(hasher, file)?;
            if is_closing.load(atomic::Ordering::Relaxed) {
                return Err(Failure::Interrupted);
            }
        }
        output.finish_table()?;
        Ok(output.finished)
    }

    /// The tables of the deeper level that are in this slice.
    fn deeper_in(&self, slice: &Slice) -> &[Part] {
        &self.into[overlap(&self.into, &slice.start, slice.end.as_ref())]
    }

    /// About how many blocks have to be read for this slice.
    fn size_of(&self, slice: &Slice, file: &mut PageFile) -> Result<u32, Error> {
        let mut size = 0;
        for part in self.from.iter().chain(self.deeper_in(slice)) {
            let start = (&part.start).max(&slice.start);
            size += part.table.blocks_in(start, slice.end.as_ref(), file)?;
        }
        Ok(size)
    }

    /// Where the range starts. The first new table takes over all of it.
    fn start(&self) -> &Bound {
        let from = &self.from[0].start;
        self.into.first().map_or(from, |part| from.min(&part.start))
    }

    /// What the manifest has to record.
    pub fn changes(&self, merged: &Merged) -> Vec<Change> {
        let level = u8::try_from(self.level + 1).expect("there are only a few levels");
        let replaced = merged.replaced.iter().map(|part| part.table.owner());
        let from = self.from.iter().map(|part| {
            let owner = part.table.owner();
            match &merged.rest {
                None => Change::RemoveTable(owner),
                Some(start) => Change::TableStart(owner, start.clone()),
            }
        });
        let finished = merged.finished.iter();
        let added = finished.map(|part| Change::AddTable(part.info(level)));
        // The new tables can start where the old ones did, so those have to go first.
        replaced
            .map(Change::RemoveTable)
            .chain(from)
            .chain(added)
            .collect()
    }

    /// Makes the same changes to the tables in memory.
    pub fn apply(self, tables: &mut Tables, merged: Merged) {
        let is_one_of = |parts: &[Part], part: &Part| {
            let mut parts = parts.iter();
            parts.any(|other| Arc::ptr_eq(&other.table, &part.table))
        };
        for parts in std::iter::once(&mut tables.new).chain(&mut tables.levels) {
            parts.retain_mut(|part| {
                if is_one_of(&self.from, part) {
                    if let Some(start) = &merged.rest {
                        part.start = start.clone();
                        return true;
                    }
                    return false;
                }
                !is_one_of(&merged.replaced, part)
            });
        }
        let level = tables.level_mut(self.level);
        level.extend(merged.finished);
        level.sort_by(|a, b| a.start.cmp(&b.start));
        tables.drop_empty_levels();
    }
}

/// Decides which objects stay.
struct Kept<'a> {
    own: &'a Ranges,
    questions: Questions<'a>,
}

/// What was made of one or more slices, in order.
#[derive(Default)]
struct Finished {
    tables: Vec<(Bound, UnflushedTable)>,
    /// See [`Merged::unneeded`].
    unneeded: Vec<LargeId>,
}

impl Finished {
    fn add(&mut self, later: Self) {
        self.tables.extend(later.tables);
        self.unneeded.extend(later.unneeded);
    }
}

/// Merges each slice on a thread of its own, and gives all new tables in order.
fn on_threads(
    slices: &[Slice],
    files: &mut [PageFile],
    merge: &(impl Fn(&Slice, &mut PageFile) -> Result<Finished, Failure> + Sync),
) -> Result<Finished, Failure> {
    if let [slice] = slices {
        return merge(slice, &mut files[0]);
    }
    let results: Vec<_> = thread::scope(|scope| {
        let start = |(slice, file)| scope.spawn(move || merge(slice, file));
        let threads: Vec<_> = slices.iter().zip(files).map(start).collect();
        let join = |thread: ScopedJoinHandle<'_, _>| match thread.join() {
            Ok(result) => result,
            Err(panic) => resume_unwind(panic),
        };
        threads.into_iter().map(join).collect()
    });
    let mut finished = Finished::default();
    for result in results {
        finished.add(result?);
    }
    Ok(finished)
}

/// A range of keys that one thread merges.
#[derive(Clone)]
struct Slice {
    start: Bound,
    end: Option<Bound>,
}

impl Slice {
    /// Cuts it into this many slices, or fewer. Hashes are spread evenly, so each has about
    /// as many objects, unless most of them are in one large key group. If it has no end, the
    /// data ends at `data_end`.
    fn split(self, count: usize, data_end: Option<&Bound>) -> Vec<Self> {
        let first = self.start.hash.0;
        let last = self.end.as_ref().or(data_end);
        let last = last.map_or(u64::MAX, |end| end.hash.0).max(first);
        let count = count.max(1) as u64;
        let mut slices = vec![self];
        for number in 1..count {
            let cut = Bound {
                hash: KeyHash(first + (last - first) / count * number),
                key: None,
            };
            let rest = slices.last_mut().expect("there is at least one");
            if cut > rest.start && rest.end.as_ref().is_none_or(|end| cut < *end) {
                let end = rest.end.replace(cut.clone());
                slices.push(Self { start: cut, end });
            }
        }
        slices
    }
}

/// Tables that follow each other in the sort order, read one after another.
pub struct Run<'a> {
    later: slice::Iter<'a, Part>,
    /// Nothing before this is read.
    start: &'a Bound,
    /// It is `None` at the end.
    cursor: Option<Cursor>,
}

impl<'a> Run<'a> {
    pub fn open(
        parts: &'a [Part],
        start: &'a Bound,
        hasher: &KeyHasher,
        file: &mut PageFile,
    ) -> Result<Self, Error> {
        let mut run = Self {
            later: parts.iter(),
            start,
            cursor: None,
        };
        run.next_table(hasher, file)?;
        Ok(run)
    }

    fn next_table(&mut self, hasher: &KeyHasher, file: &mut PageFile) -> Result<(), Error> {
        self.cursor = None;
        while self.cursor.is_none()
            && let Some(part) = self.later.next()
        {
            let start = self.start.max(&part.start);
            self.cursor = Cursor::open(&part.table, start, hasher, file)?;
        }
        Ok(())
    }

    pub fn advance(&mut self, hasher: &KeyHasher, file: &mut PageFile) -> Result<(), Error> {
        if let Some(cursor) = &mut self.cursor
            && !cursor.advance(hasher, file)?
        {
            self.next_table(hasher, file)?;
        }
        Ok(())
    }

    /// The object that comes next.
    pub const fn cursor(&self) -> Option<&Cursor> {
        self.cursor.as_ref()
    }

    pub fn is_at_same_key(&self, other: &Self) -> bool {
        match (&self.cursor, &other.cursor) {
            (Some(a), Some(b)) => a.compare(b) == Ordering::Equal,
            _ => false,
        }
    }
}

/// The run with the next key, or `None` at the end of all of them. If several have the
/// same key, it is the one with the newest change.
pub fn next_object(runs: &[Run<'_>]) -> Option<usize> {
    let mut best: Option<(usize, &Cursor)> = None;
    for (at, run) in runs.iter().enumerate() {
        let Some(cursor) = &run.cursor else { continue };
        let is_better = best.is_none_or(|(_, best)| match cursor.compare(best) {
            Ordering::Less => true,
            Ordering::Equal => cursor.commit_no() > best.commit_no(),
            Ordering::Greater => false,
        });
        if is_better {
            best = Some((at, cursor));
        }
    }
    best.map(|(at, _)| at)
}

/// Writes the merged objects to new tables.
struct Output<'a> {
    pages: &'a Pages,
    has_filter: bool,
    table_blocks: u32,
    first_commit: CommitNo,
    first_start: Bound,
    building: Option<(Bound, Builder<'a>)>,
    finished: Finished,
}

impl Output<'_> {
    fn add(&mut self, cursor: &Cursor) -> io::Result<()> {
        let key = cursor.key();
        let mut last_hash = None;
        if let Some((_, builder)) = &self.building
            && builder.blocks() >= self.table_blocks
        {
            last_hash = builder.last_hash();
            self.finish_table()?;
        }
        let (_, builder) = match &mut self.building {
            Some(building) => building,
            None => {
                let start = if self.finished.tables.is_empty() {
                    self.first_start.clone()
                } else {
                    // The key is needed only in the middle of a large key group.
                    Bound {
                        hash: key.hash,
                        key: (last_hash == Some(key.hash)).then(|| key.key.into()),
                    }
                };
                let builder = Builder::new(self.pages, self.first_commit, self.has_filter);
                self.building.insert((start, builder))
            }
        };
        builder.add(&key, cursor.commit_no(), cursor.entry())
    }

    fn finish_table(&mut self) -> io::Result<()> {
        if let Some((start, builder)) = self.building.take() {
            self.finished.tables.push((start, builder.finish()?));
        }
        Ok(())
    }
}
