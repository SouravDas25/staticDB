//! Which sorted tables a store has, and which of them can hold a key.
//!
//! New tables come from memory, and any of them can hold any key. Merging moves their
//! objects into levels. In a level, each key is in one table at most. The deepest level
//! has the oldest data, and holds most of it.

use std::sync::Arc;

use crate::clearing::Marks;
use crate::table::{Table, TableInfo};
use staticdb_types::{Bound, CommitNo, HashRange, HashedKey};

/// A table from `start` on. What comes before that has been merged into other tables.
///
/// In a level, a part ends where the next one starts.
#[derive(Clone)]
pub struct Part {
    pub table: Arc<Table>,
    pub start: Bound,
    /// It has nothing from ranges that were given away with this commit or before.
    pub clean: CommitNo,
    /// What is known about objects that are not needed.
    pub marks: Marks,
}

impl Part {
    /// What the manifest has to know.
    pub fn info(&self, level: u8) -> TableInfo {
        TableInfo {
            clean: self.clean,
            marks: self.marks,
            ..self.table.info(level, self.start.clone())
        }
    }

    /// Which hashes its keys can have. In a level, `end` is where the next part starts.
    pub fn hashes(&self, end: Option<&Bound>) -> HashRange {
        HashRange::between(&self.start, end)
    }

    /// Whether it can have old data from a range that was given away with this commit.
    pub fn may_have(&self, end: Option<&Bound>, range: HashRange, commit: CommitNo) -> bool {
        self.clean < commit
            && self.table.first_commit() <= commit
            && self.hashes(end).overlaps(range)
    }
}

/// The parts of a level, each with where it ends. The last one has no end.
pub fn with_ends(level: &[Part]) -> impl Iterator<Item = (&Part, Option<&Bound>)> {
    let ends = level.iter().skip(1).map(|next| Some(&next.start));
    level.iter().zip(ends.chain([None]))
}

#[derive(Clone, Default)]
pub struct Tables {
    /// Oldest first.
    pub new: Vec<Part>,
    /// Tables that came from other stores, but are not in the manifest yet. They are the
    /// only ones that can have their keys, apart from newer changes in memory.
    pub taken: Vec<Part>,
    /// The deepest level comes first. Each is sorted by where its parts start.
    pub levels: Vec<Vec<Part>>,
}

impl Tables {
    /// Adds a table from the manifest. The levels have to be sorted afterwards.
    pub fn add(&mut self, info: &TableInfo, table: Table) {
        let part = Part {
            table: Arc::new(table),
            start: info.start.clone(),
            clean: info.clean,
            marks: info.marks,
        };
        match usize::from(info.level).checked_sub(1) {
            None => self.new.push(part),
            Some(level) => self.level_mut(level).push(part),
        }
    }

    pub fn sort(&mut self) {
        for level in &mut self.levels {
            level.sort_by(|a, b| a.start.cmp(&b.start));
        }
    }

    /// A level, counted from the deepest one, which is 0. It is empty if it is new.
    pub fn level_mut(&mut self, level: usize) -> &mut Vec<Part> {
        if self.levels.len() <= level {
            self.levels.resize_with(level + 1, Vec::new);
        }
        &mut self.levels[level]
    }

    /// The tables that can have something that is not needed, also those from other stores.
    pub fn all(&self) -> impl Iterator<Item = &Part> {
        let new = self.taken.iter().chain(&self.new);
        self.levels.iter().flatten().chain(new)
    }

    /// Puts another table in the place of this one, or none if nothing is left of it.
    pub fn replace(&mut self, before: &Part, after: Option<Part>) {
        for parts in std::iter::once(&mut self.new).chain(&mut self.levels) {
            let mut all = parts.iter();
            if let Some(at) = all.position(|part| Arc::ptr_eq(&part.table, &before.table)) {
                parts.splice(at..=at, after);
                break;
            }
        }
        self.drop_empty_levels();
    }

    /// The highest level always has a table.
    pub fn drop_empty_levels(&mut self) {
        while self.levels.last().is_some_and(Vec::is_empty) {
            self.levels.pop();
        }
    }

    /// The tables that can hold this key, newest first.
    pub fn with_key(&self, key: &HashedKey<'_>) -> impl Iterator<Item = &Arc<Table>> {
        let new = self.taken.iter().chain(self.new.iter().rev());
        let new = new.filter(|part| part.start.is_before(key.hash, key.key));
        let levels = self.levels.iter().rev().filter_map(|level| {
            // Only the last part that starts before the key.
            let after = level.partition_point(|part| part.start.is_before(key.hash, key.key));
            level.get(after.checked_sub(1)?)
        });
        new.chain(levels).map(|part| &part.table)
    }

    /// Whether a table in the manifest can have old data from a range that was given away with
    /// this commit. Those from other stores came later, and are not in the manifest yet.
    pub fn may_have(&self, range: HashRange, commit: CommitNo) -> bool {
        let new = self.new.iter().map(|part| (part, None));
        let mut all = new.chain(self.levels.iter().flat_map(|level| with_ends(level)));
        all.any(|(part, end)| part.may_have(end, range, commit))
    }

    /// How many tables there are.
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.taken.len() + self.new.len() + self.levels.iter().map(Vec::len).sum::<usize>()
    }
}
