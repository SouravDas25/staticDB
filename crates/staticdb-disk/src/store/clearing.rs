//! Clears out what the layer above no longer needs. See [`crate::clearing`].
//!
//! Three things work together:
//!
//! 1. Whoever writes a table leaves out what is not needed: saving a memory table, merging, and
//!    copying partitions.
//! 2. If something unneeded can be in memory, the memory table is saved early.
//! 3. Each table that was not written since is read once. Dead large values are freed right away.
//!    Only if a tenth of the table or more is not needed, it is written again.
//!
//! The cache is left alone. Nobody asks for what is not needed, so it goes when there is no more room.
//!
//! [`Shared::cleared`] goes by the marks of everything that can have objects. A mark is raised only in
//! the same change of the manifest that makes it true.

use std::io;
use std::sync::{Arc, PoisonError};

use super::commits::Store;
use super::layers::Layers;
use super::shared::{Shared, lock};
use crate::clearing::{Clearing, IsNeeded, Marks, look_through, write_again};
use crate::compaction::{Borders, Failure};
use crate::large::LargeId;
use crate::levels::{Part, Tables};
use crate::manifest::Change;
use staticdb_files::{PageFile, Place};
use staticdb_types::ClearingNo;

/// A table that has to be looked at.
pub(super) struct Next<'a> {
    part: &'a Part,
    /// Counted from the deepest one, or `None` if it is not in a level.
    level: Option<usize>,
    /// The table before it is damaged. Then nothing could be merged into its range any more if it
    /// was gone.
    is_after_damage: bool,
}

impl Store {
    /// From now on, only objects for which this function gives `true` are needed. All others are
    /// removed in the background, together with what is known about deleted keys. The number has to be
    /// higher than all before, or nothing happens.
    ///
    /// Whoever calls this promises for each key that is not needed:
    ///
    /// - It is never needed again, not even with a higher number. See [`Shared::cleared`].
    /// - No commit from after this call changes it, and nobody asks for it any more.
    /// - Every later opening is told the same number or a higher one. See
    ///   [`Opening::clearing`](super::Opening::clearing).
    pub fn clear_out(&mut self, number: ClearingNo, is_needed: IsNeeded) {
        let clearing = self.shared.clearing.write();
        let mut clearing = clearing.unwrap_or_else(PoisonError::into_inner);
        if number <= clearing.number {
            return;
        }
        if self.recent_is_empty() {
            self.recent.set_cleared(number);
        }
        *clearing = Arc::new(Clearing::new(number, is_needed));
    }
}

impl Shared {
    pub fn clearing(&self) -> Arc<Clearing> {
        let clearing = self.clearing.read();
        Arc::clone(&clearing.unwrap_or_else(PoisonError::into_inner))
    }

    /// Nothing that was not needed at this number can be on the disk any more. That stays true, also
    /// after a crash, and if a copy arrives that another store made before. Once all stores say it,
    /// it no longer matters what the function says about those keys.
    ///
    /// Something can hold it back for long: a table with too little to write it again, a damaged one,
    /// or a copy from another store that nobody uses yet.
    pub fn cleared(&self) -> ClearingNo {
        // A failed flush can have saved more than anybody knows here.
        if self.is_stopped() {
            return ClearingNo(0);
        }
        let number = self.clearing().number;
        // While this is locked, nothing goes from one place to another.
        let layers = self.layers.read().unwrap_or_else(PoisonError::into_inner);
        let copies = lock(&self.copies);
        let tables = layers.tables.all().map(|part| part.marks.cleared);
        let memory = layers.full.iter().map(|full| &full.recent);
        let memory = memory.chain([&layers.recent]);
        let copies = copies.values().map(|copy| copy.cleared);
        let all = tables.chain(memory.map(|recent| recent.cleared()));
        all.chain(copies).fold(number, ClearingNo::min)
    }

    /// Whether the newest memory table has to be saved, so that what is not needed can go.
    pub(super) fn has_unneeded_in_memory(&self, layers: &Layers) -> bool {
        let number = self.clearing().number;
        // Before its commit is saved, a table from another store is not in the manifest, and nobody
        // can write it again.
        let mut taken = layers.tables.taken.iter();
        layers.recent.cleared() < number || taken.any(|part| part.marks.read < number)
    }

    /// Reads the next table to find out what is not needed in it, and writes it again if that is
    /// worth it. Gives `false` if there is none.
    pub(super) fn clear_next(
        &self,
        tables: &Tables,
        borders: &Borders,
        everything: bool,
        file: &mut PageFile,
    ) -> io::Result<bool> {
        let clearing = &*borders.clearing;
        let Some(next) = next_to_clear(tables, clearing, everything) else {
            return Ok(false);
        };
        self.check_running()?;
        let owner = next.part.table.owner();
        match self.clear(&next, clearing, everything, file) {
            Ok(true) => {}
            // Others can still be cleared.
            Ok(false) | Err(Failure::Read(_)) => {
                lock(&clearing.aside).given_up.insert(owner);
            }
            Err(failure) => {
                let error = self.step_failed(failure);
                let is_full = error.kind() == io::ErrorKind::StorageFull;
                // The others may make room.
                if !(is_full && lock(&clearing.aside).waiting.insert(owner)) {
                    return Err(error);
                }
            }
        }
        Ok(true)
    }

    /// Gives `false` if the table has to stay as it is.
    fn clear(
        &self,
        next: &Next<'_>,
        clearing: &Clearing,
        everything: bool,
        file: &mut PageFile,
    ) -> Result<bool, Failure> {
        let part = next.part;
        let (owner, before) = (part.table.owner(), part.marks.cleared);
        let questions = clearing.ask(before);
        let found = look_through(part, &questions, &self.hasher, file, &self.closing)?;
        if questions.has_failed() {
            return Ok(false);
        }
        let mut changes = Vec::with_capacity(found.large.len() + 1);
        let unneeded = self.without_large(&found.large, &mut changes);
        let level = next.level.map_or(0, |level| level + 1);
        let level = u8::try_from(level).expect("there are only a few levels");
        let replace = |after: &Part| Change::ReplaceTable(owner, after.info(level));

        let is_worth_it = found.is_much() || (everything && found.bytes > 0);
        if !is_worth_it {
            let mut after = part.clone();
            after.marks.read = clearing.number;
            if found.bytes == 0 {
                after.marks = Marks::cleared(clearing.number);
            }
            changes.push(replace(&after));
            self.record_cleared(&changes, &unneeded, Some((part, Some(after))))?;
            return Ok(true);
        }
        // Even without room for a new table, large values make some.
        if !changes.is_empty() {
            self.record_cleared(&changes, &unneeded, None)?;
        }
        let is_all = found.bytes == found.all_bytes;
        if is_all && next.is_after_damage {
            return Ok(false);
        }
        let table = match is_all {
            true => None,
            false => write_again(
                part,
                // The deepest level has no filters.
                next.level != Some(0),
                &questions,
                &self.pages,
                &self.hasher,
                file,
                &self.closing,
            )?,
        };
        let after = table.map(|table| Part {
            table: Arc::new(table),
            marks: Marks::cleared(questions.cleared()),
            ..part.clone()
        });
        let change = after.as_ref().map(replace);
        let change = change.unwrap_or(Change::RemoveTable(owner));
        self.record_cleared(&[change], &[], Some((part, after)))?;
        self.check_disk();
        Ok(true)
    }

    /// Saves these changes, and only then frees large values and puts one table in the place of
    /// another one.
    fn record_cleared(
        &self,
        changes: &[Change],
        unneeded: &[LargeId],
        replaced: Option<(&Part, Option<Part>)>,
    ) -> io::Result<()> {
        let mut freed = Vec::with_capacity(unneeded.len());
        self.record(changes, |layers, _| {
            self.take_large(unneeded, &mut freed);
            if let Some((before, after)) = replaced {
                layers.tables.replace(before, after);
            }
        })
    }

    /// Of these large values, gives those that are still the current ones of their keys, and adds to
    /// the changes that they are gone.
    pub(super) fn without_large(
        &self,
        unneeded: &[LargeId],
        changes: &mut Vec<Change>,
    ) -> Vec<LargeId> {
        let values = self.large.read().unwrap_or_else(PoisonError::into_inner);
        let is_current = |&(key, owner): &LargeId| values.get(key, owner).is_some();
        let current: Vec<_> = unneeded.iter().copied().filter(is_current).collect();
        changes.extend(
            current
                .iter()
                .map(|(key, _)| Change::LargeValue(*key, None)),
        );
        current
    }

    /// Takes these large values off the list. The manifest says already that they are gone. Whoever
    /// drops them frees their room, unless somebody still reads them.
    pub(super) fn take_large(&self, unneeded: &[LargeId], freed: &mut Vec<Arc<Place>>) {
        if !unneeded.is_empty() {
            let mut values = self.large.write().unwrap_or_else(PoisonError::into_inner);
            freed.extend(unneeded.iter().filter_map(|id| values.take(*id)));
        }
    }
}

/// The next table that was not read for this number yet. Deeper levels come first, because new tables
/// are often merged before it is their turn. With `everything`, all come in which something that is not
/// needed was left.
pub(super) fn next_to_clear<'a>(
    tables: &'a Tables,
    clearing: &Clearing,
    everything: bool,
) -> Option<Next<'a>> {
    let number = clearing.number;
    let is_wanted = |next: &Next<'_>| {
        let marks = next.part.marks;
        marks.read < number || (everything && marks.cleared < number)
    };
    let levels = tables.levels.iter().enumerate();
    let levels = levels.flat_map(|(level, parts)| {
        let before = std::iter::once(None).chain(parts.iter().map(Some));
        parts.iter().zip(before).map(move |(part, before)| Next {
            part,
            level: Some(level),
            is_after_damage: before.is_some_and(|before| before.table.is_damaged()),
        })
    });
    let new = tables.new.iter().map(|part| Next {
        part,
        level: None,
        is_after_damage: false,
    });
    let mut all = levels.chain(new).filter(is_wanted).peekable();
    // Usually there is nothing to do.
    all.peek()?;
    let aside = lock(&clearing.aside);
    let possible = all.filter(|next| {
        let is_given_up = aside.given_up.contains(&next.part.table.owner());
        !is_given_up && !next.part.table.is_damaged()
    });
    possible.min_by_key(|next| aside.waiting.contains(&next.part.table.owner()))
}
