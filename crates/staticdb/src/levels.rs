//! Which sorted tables a store has, and which of them can hold a key.
//!
//! New tables come from memory, and any of them can hold any key. Merging moves their
//! objects into levels. In a level, each key is in one table at most. The deepest level
//! has the oldest data, and holds most of it.

use std::sync::Arc;

use crate::manifest::TableInfo;
use crate::object::CommitNo;
use crate::shard::{Bound, HashedKey};
use crate::table::Table;

/// A table from `start` on. What comes before that has been merged into other tables.
///
/// In a level, a part ends where the next one starts.
#[derive(Clone)]
pub(crate) struct Part {
    pub table: Arc<Table>,
    pub start: Bound,
    /// It has nothing from ranges that were given away with this commit or before.
    pub clean: CommitNo,
}

impl Part {
    /// What the manifest has to know.
    pub fn info(&self, level: u8) -> TableInfo {
        TableInfo {
            clean: self.clean,
            ..self.table.info(level, self.start.clone())
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Tables {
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

    /// How many tables there are.
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.taken.len() + self.new.len() + self.levels.iter().map(Vec::len).sum::<usize>()
    }
}
