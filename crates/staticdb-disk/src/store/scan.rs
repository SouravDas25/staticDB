//! Reads everything that a store has in a range of hashes, in order.

use std::cmp::Ordering;
use std::ops::ControlFlow;

use super::Shared;
use crate::compaction::{Run, next_object};
use crate::levels::Part;
use crate::memtable::Newest;
use crate::table::{Cursor, Entry, Kind};
use staticdb_files::PageFile;
use staticdb_types::{Bound, CommitNo, Error, HashRange, HashedKey, Key, KeyHash};

impl Shared {
    /// The same as [`Shared::scan_versions`] for whoever does not need the versions.
    pub fn scan(
        &self,
        range: HashRange,
        file: &mut PageFile,
        mut use_object: impl FnMut(&HashedKey<'_>, &Entry<'_>) -> Result<ControlFlow<()>, Error>,
    ) -> Result<Option<KeyHash>, Error> {
        self.scan_versions(range, file, |key, _, entry| use_object(key, entry))
    }

    /// Passes on the current object of each key in this range, with the commit that saved it. It
    /// gives the hash of the first key that was not passed on, if `use_object` ends it before the
    /// end.
    pub fn scan_versions(
        &self,
        range: HashRange,
        file: &mut PageFile,
        mut use_object: impl FnMut(
            &HashedKey<'_>,
            CommitNo,
            &Entry<'_>,
        ) -> Result<ControlFlow<()>, Error>,
    ) -> Result<Option<KeyHash>, Error> {
        let (layers, limit) = self.now();
        let start = Bound {
            hash: range.first,
            key: None,
        };
        let after = range.last.0.checked_add(1).map(|hash| Bound {
            hash: KeyHash(hash),
            key: None,
        });

        // Only the newest change to each key counts, wherever it is.
        let mut memory = Newest::new();
        let full = layers.full.iter().map(|full| &full.recent);
        for recent in full.chain([&layers.recent]) {
            recent.memory.newest_in(range, limit, &mut memory);
        }
        let mut memory = memory.into_iter().peekable();

        // In a level, the last part that starts before the range can reach into it.
        let in_range = |level: &'_ [Part]| {
            let first = level.partition_point(|part| part.start <= start);
            let end = |after: &Bound| level.partition_point(|part| part.start < *after);
            let end = after.as_ref().map_or(level.len(), end);
            first.saturating_sub(1)..end.max(first.saturating_sub(1))
        };
        let tables = &layers.tables;
        let alone = tables.taken.iter().chain(&tables.new);
        let alone = alone.map(std::slice::from_ref);
        let levels = tables.levels.iter().map(|level| &level[in_range(level)]);
        let count = tables.taken.len() + tables.new.len() + tables.levels.len();
        let mut runs = Vec::with_capacity(count);
        for parts in alone.chain(levels) {
            runs.push(Run::open(parts, &start, &self.hasher, file)?);
        }

        let mut place = [0; _];
        loop {
            let table = next_object(&runs).and_then(|at| {
                let cursor = runs[at].cursor()?;
                let is_inside = range.contains(cursor.key().hash);
                is_inside.then_some((at, cursor))
            });
            // What is in memory is always newer.
            let is_first = |cursor: &Cursor, next: &(KeyHash, Key)| {
                let key = cursor.key();
                (next.0, &*next.1).cmp(&(key.hash, key.key))
            };
            let order = match (&table, memory.peek()) {
                (None, None) => return Ok(None),
                (Some(_), None) => Ordering::Greater,
                (None, Some(_)) => Ordering::Less,
                (Some((_, cursor)), Some((next, _))) => is_first(cursor, next),
            };
            let (hash, flow) = if order == Ordering::Greater {
                let (_, cursor) = table.expect("it comes first");
                let (key, entry) = (cursor.key(), cursor.entry());
                let flow = match entry.kind {
                    Kind::Delete => ControlFlow::Continue(()),
                    Kind::Put | Kind::PutLarge => use_object(&key, cursor.commit_no(), &entry)?,
                };
                (key.hash, flow)
            } else {
                let ((_, key), (commit_no, stored)) = memory.peek().expect("it comes first");
                let key = self.hasher.with_hashes(key);
                let flow = match stored {
                    None => ControlFlow::Continue(()),
                    Some(stored) => {
                        let entry = Entry::new(Some(stored), &mut place);
                        use_object(&key, *commit_no, &entry)?
                    }
                };
                (key.hash, flow)
            };
            if flow.is_break() {
                return Ok(Some(hash));
            }
            // Older versions of the same key are skipped.
            if let Some((at, _)) = table
                && order != Ordering::Less
            {
                for other in 0..runs.len() {
                    if other != at && runs[other].is_at_same_key(&runs[at]) {
                        runs[other].advance(&self.hasher, file)?;
                    }
                }
                runs[at].advance(&self.hasher, file)?;
            }
            if order != Ordering::Greater {
                memory.next();
            }
        }
    }
}
