//! Merges sorted tables, so that old values and deleted keys no longer take up space.
//!
//! It works in small steps. Each one moves the objects of one range of keys to the next
//! deeper level, together with the tables that are in that range already. What was moved
//! no longer counts in the table it came from, and the table is gone once it was moved
//! completely. So a step never needs much free space, however large the store is.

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

use crate::disk::WriteError;
use crate::error::Error;
use crate::levels::{Part, Tables};
use crate::manifest::Change;
use crate::object::CommitNo;
use crate::pages::{PageFile, Pages};
use crate::shard::{Bound, KeyHash, KeyHasher};
use crate::table::{Builder, Cursor, Kind, Unflushed};

/// When and how much to merge. All sizes are in blocks.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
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

/// What merging is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Goal {
    /// Keep the levels in shape, with little work.
    Normal,
    /// The store is full, so even a little old data is worth merging.
    FreeSpace,
    /// Go on until all data is in the deepest level.
    Everything,
}

/// In a full store, this share of the deepest level is worth merging everything for: 2%.
const WORTH_FREEING: f64 = 0.02;

/// What to merge next.
pub(crate) struct Step {
    /// New tables, oldest first, or one table of a level. All of them have the same start.
    pub from: Vec<Part>,
    /// The tables of the deeper level that are in the same range.
    pub into: Vec<Part>,
    /// Which level they go to, counted from the deepest one, which is 0.
    pub level: usize,
    /// Where the range ends. `None` means that `from` is used up.
    pub end: Option<Bound>,
}

/// Why a step was not finished. The tables are as they were before.
#[derive(Debug)]
pub(crate) enum Failure {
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
pub(crate) fn is_worth_saving(tables: &Tables, deletes: usize) -> bool {
    let (size, objects) = size_and_objects(tables.levels.first().map_or(&[], Vec::as_slice));
    #[expect(clippy::cast_precision_loss, reason = "it is only an estimate")]
    let share = deletes as f64 / objects;
    size > 0.0 && share >= WORTH_FREEING
}

/// How many blocks and how many objects these tables have.
fn size_and_objects(level: &[Part]) -> (f64, f64) {
    let sum = |count: fn(&Part) -> u32| level.iter().map(count).map(f64::from).sum::<f64>();
    let size = sum(|part| part.table.blocks());
    (size, sum(|part| part.table.objects()))
}

/// Decides what to merge next, or gives `None` if everything is good as it is.
pub(crate) fn pick(tables: &Tables, limits: &Limits, goal: Goal) -> Option<Step> {
    let sizes = Sizes::new(tables, limits);
    let mut choices = Vec::new();
    if !tables.new.is_empty() {
        choices.push((sizes.need_of_new(goal), None));
    }
    for (level, parts) in tables.levels.iter().enumerate().skip(1) {
        if !parts.is_empty() {
            choices.push((sizes.need(level, goal), Some(level)));
        }
    }
    choices.retain(|&(need, _)| need >= 1.0);
    choices.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    choices.into_iter().find_map(|(_, level)| match level {
        None => step_from_new(tables, limits, sizes.top),
        Some(level) => step_from_level(tables, limits, level, &sizes),
    })
}

/// How large the levels are, and how large they should be.
struct Sizes<'a> {
    tables: &'a Tables,
    limits: &'a Limits,
    /// How large each level should be. The deepest one has no limit.
    wanted: Vec<f64>,
    /// The level that new tables go to.
    top: usize,
    /// How many blocks the deepest level has, and how many of them each object takes.
    deepest: f64,
    average: f64,
}

impl<'a> Sizes<'a> {
    fn new(tables: &'a Tables, limits: &'a Limits) -> Self {
        let deepest = tables.levels.first().map_or(&[][..], Vec::as_slice);
        let (size, objects) = size_and_objects(deepest);

        let mut wanted = vec![f64::INFINITY];
        let mut next = size / f64::from(limits.ratio);
        while next >= f64::from(limits.smallest_level) {
            wanted.push(next);
            next /= f64::from(limits.ratio);
        }
        // A level that is too many has to be emptied, but it is still above the others.
        let used = tables.levels.iter().rposition(|level| !level.is_empty());
        Self {
            tables,
            limits,
            top: (wanted.len() - 1).max(used.unwrap_or(0)),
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
    fn need_of_new(&self, goal: Goal) -> f64 {
        let new = &self.tables.new;
        let is_started = new.first().is_some_and(|part| part.start != Bound::START);
        if goal == Goal::Everything || is_started {
            return f64::INFINITY;
        }
        let count = new.len() as f64 / self.limits.new_tables as f64;
        let freed: f64 = new.iter().map(|part| self.freed(part)).sum();
        let need = count.max(freed / f64::from(self.limits.smallest_level));
        match goal {
            Goal::FreeSpace => need.max(self.need_in_full_store(new)),
            _ => need,
        }
    }

    fn need_in_full_store(&self, parts: &[Part]) -> f64 {
        let weight: f64 = parts.iter().map(|part| self.weight(part)).sum();
        weight / (self.deepest * WORTH_FREEING)
    }

    fn need(&self, level: usize, goal: Goal) -> f64 {
        let weight: f64 = self.tables.levels[level]
            .iter()
            .map(|part| self.weight(part))
            .sum();
        match (goal, self.wanted.get(level)) {
            (Goal::Everything, _) | (_, None) => f64::INFINITY,
            (Goal::Normal, Some(wanted)) => weight / wanted,
            (Goal::FreeSpace, Some(wanted)) => {
                (weight / wanted).max(self.need_in_full_store(&self.tables.levels[level]))
            }
        }
    }
}

/// The oldest new tables go to the highest level.
fn step_from_new(tables: &Tables, limits: &Limits, level: usize) -> Option<Step> {
    let start = &tables.new.first()?.start;
    let mut size = 0;
    let from: Vec<Part> = tables
        .new
        .iter()
        .take_while(|part| {
            let is_first = size == 0;
            size += part.table.blocks();
            // Those with another start have not been merged as far as the first ones.
            part.start == *start && (is_first || size <= limits.new_together)
        })
        .cloned()
        .collect();
    let deeper = tables.levels.get(level).map_or(&[][..], Vec::as_slice);
    make_step(from, None, deeper, level, limits)
}

/// The table that is worth it most: it moves much, and little has to be written again.
fn step_from_level(
    tables: &Tables,
    limits: &Limits,
    level: usize,
    sizes: &Sizes<'_>,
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
    let mut best: Vec<_> = (0..parts.len()).map(|at| (gain(at), at)).collect();
    best.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    best.into_iter()
        .find_map(|(_, at)| make_step(vec![parts[at].clone()], end(at), deeper, level - 1, limits))
}

/// `end` is where the last part of `from` ends. Gives `None` if a table is damaged.
fn make_step(
    from: Vec<Part>,
    end: Option<&Bound>,
    deeper: &[Part],
    level: usize,
    limits: &Limits,
) -> Option<Step> {
    let range = overlap(deeper, &from[0].start, end);
    let mut size = 0;
    let count = deeper[range.clone()]
        .iter()
        .take_while(|part| {
            let is_first = size == 0;
            size += part.table.blocks();
            is_first || size <= limits.step
        })
        .count();
    let into = &deeper[range.start..range.start + count];
    if from.iter().chain(into).any(|part| part.table.is_damaged()) {
        return None;
    }
    Some(Step {
        end: (count < range.len()).then(|| deeper[range.start + count].start.clone()),
        from,
        into: into.to_vec(),
        level,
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
    /// Merges the tables and gives those that take their place. They are flushed, but
    /// nobody knows about them yet.
    ///
    /// It uses one thread for each open file, as far as there is enough to do.
    pub fn run(
        &self,
        pages: &Pages,
        hasher: &KeyHasher,
        files: &mut [PageFile],
        table_blocks: u32,
        is_closing: &AtomicBool,
    ) -> Result<Vec<Part>, Failure> {
        let mut first_commit = CommitNo(u64::MAX);
        for part in self.from.iter().chain(&self.into) {
            first_commit = first_commit.min(part.table.first_commit(&mut files[0])?);
        }
        let merge = |slice: &Slice, file: &mut PageFile| {
            let size = self.size_of(slice, file)?;
            // All tables get about the same size, instead of a small one at the end.
            let tables = (size + table_blocks / 2) / table_blocks;
            let output = Output {
                pages,
                has_filter: self.level > 0,
                table_blocks: size / tables.max(1),
                first_commit,
                first_start: slice.start.clone(),
                building: None,
                finished: Vec::new(),
            };
            self.merge(slice, output, hasher, file, is_closing)
        };

        let whole = Slice {
            start: self.start().clone(),
            end: self.end.clone(),
        };
        let most = self.size_of(&whole, &mut files[0])? / table_blocks;
        let slices = whole.split(files.len().min(most as usize));
        let results: Vec<_> = if let [slice] = &slices[..] {
            vec![merge(slice, &mut files[0])]
        } else {
            thread::scope(|scope| {
                let merge = &merge;
                let start = |(slice, file)| scope.spawn(move || merge(slice, file));
                let threads: Vec<_> = slices.iter().zip(files).map(start).collect();
                let join = |thread: ScopedJoinHandle<'_, _>| match thread.join() {
                    Ok(result) => result,
                    Err(panic) => resume_unwind(panic),
                };
                threads.into_iter().map(join).collect()
            })
        };
        let mut finished = Vec::new();
        for result in results {
            finished.extend(result?);
        }
        let (starts, tables): (Vec<_>, Vec<_>) = finished.into_iter().unzip();
        let tables = Unflushed::flush(tables, pages).map_err(Failure::Write)?;
        let parts = starts.into_iter().zip(tables).map(|(start, table)| Part {
            table: Arc::new(table),
            start,
        });
        Ok(parts.collect())
    }

    /// Merges one slice on its own.
    fn merge(
        &self,
        slice: &Slice,
        mut output: Output<'_>,
        hasher: &KeyHasher,
        file: &mut PageFile,
        is_closing: &AtomicBool,
    ) -> Result<Vec<(Bound, Unflushed)>, Failure> {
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
            // Nothing is below the deepest level, so a deleted key can be forgotten.
            if cursor.entry().kind != Kind::Delete || !is_deepest {
                output.add(cursor)?;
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
    pub fn changes(&self, finished: &[Part]) -> Vec<Change> {
        let level = u8::try_from(self.level + 1).expect("there are only a few levels");
        let owners = self.into.iter().map(|part| part.table.owner());
        let from = self.from.iter().map(|part| {
            let owner = part.table.owner();
            match &self.end {
                None => Change::RemoveTable(owner),
                Some(end) => Change::TableStart(owner, end.clone()),
            }
        });
        let added = finished
            .iter()
            .map(|part| Change::AddTable(part.table.info(level, part.start.clone())));
        // The new tables can start where the old ones did, so those have to go first.
        owners
            .map(Change::RemoveTable)
            .chain(from)
            .chain(added)
            .collect()
    }

    /// Makes the same changes to the tables in memory.
    pub fn apply(self, tables: &mut Tables, finished: Vec<Part>) {
        let is_one_of = |parts: &[Part], part: &Part| {
            let mut parts = parts.iter();
            parts.any(|other| Arc::ptr_eq(&other.table, &part.table))
        };
        for parts in std::iter::once(&mut tables.new).chain(&mut tables.levels) {
            parts.retain_mut(|part| {
                if is_one_of(&self.from, part) {
                    if let Some(end) = &self.end {
                        part.start = end.clone();
                        return true;
                    }
                    return false;
                }
                !is_one_of(&self.into, part)
            });
        }
        let level = tables.level_mut(self.level);
        let at = level.partition_point(|part| {
            let first = finished.first();
            first.is_some_and(|first| part.start < first.start)
        });
        level.splice(at..at, finished);
        while tables.levels.last().is_some_and(Vec::is_empty) {
            tables.levels.pop();
        }
    }
}

/// A range of keys that one thread merges.
struct Slice {
    start: Bound,
    end: Option<Bound>,
}

impl Slice {
    /// Cuts it into this many slices, or fewer. Hashes are spread evenly, so each has about
    /// as many objects, unless most of them are in one large key group.
    fn split(self, count: usize) -> Vec<Self> {
        let first = self.start.hash.0;
        let last = self.end.as_ref().map_or(u64::MAX, |end| end.hash.0);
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
struct Run<'a> {
    later: slice::Iter<'a, Part>,
    /// Nothing before this is read.
    start: &'a Bound,
    /// It is `None` at the end.
    cursor: Option<Cursor>,
}

impl<'a> Run<'a> {
    fn open(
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

    fn advance(&mut self, hasher: &KeyHasher, file: &mut PageFile) -> Result<(), Error> {
        if let Some(cursor) = &mut self.cursor
            && !cursor.advance(hasher, file)?
        {
            self.next_table(hasher, file)?;
        }
        Ok(())
    }

    fn is_at_same_key(&self, other: &Self) -> bool {
        match (&self.cursor, &other.cursor) {
            (Some(a), Some(b)) => a.compare(b) == Ordering::Equal,
            _ => false,
        }
    }
}

/// The run with the next key, or `None` at the end of all of them. If several have the
/// same key, it is the one with the newest change.
fn next_object(runs: &[Run<'_>]) -> Option<usize> {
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
    finished: Vec<(Bound, Unflushed)>,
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
                let start = if self.finished.is_empty() {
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
            self.finished.push((start, builder.finish()?));
        }
        Ok(())
    }
}
