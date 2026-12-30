//! Keeps the indexes and filters of tables in memory, up to a limit.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use super::{Head, Table};
use staticdb_files::PageFile;
use staticdb_types::Error;

pub struct Heads {
    /// The most bytes of memory they can take together.
    limit: usize,
    /// Goes up each time a head is loaded. Tables remember when they were last used, so
    /// that the ones used least can be dropped.
    clock: AtomicU64,
    loaded: Mutex<Loaded>,
}

#[derive(Default)]
struct Loaded {
    /// The tables with their head in memory, and its size.
    tables: Vec<(Weak<Table>, usize)>,
    memory: usize,
}

impl Heads {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            clock: AtomicU64::new(0),
            loaded: Mutex::default(),
        }
    }

    /// The head of this table, from memory or from the disk. It has no filter if that is damaged.
    pub fn get(&self, table: &Arc<Table>, file: &mut PageFile) -> Result<Arc<Head>, Error> {
        let now = self.clock.load(Ordering::Relaxed);
        table.last_used.store(now, Ordering::Relaxed);
        if let Some(head) = loaded(table) {
            return Ok(head);
        }
        let head = match Head::read(table, true, file) {
            // A filter only rules keys out, so everything is still found without it. Other errors
            // can go away, and must not leave a head without a filter in memory.
            Err(Error::Damaged { .. }) => Head::read(table, false, file),
            result => result,
        };
        let head = Arc::new(head?);
        self.keep(table, &head);
        Ok(head)
    }

    fn keep(&self, table: &Arc<Table>, head: &Arc<Head>) {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        let Loaded { tables, memory } = &mut *loaded;
        {
            let mut place = table.head.write().unwrap_or_else(PoisonError::into_inner);
            if place.is_some() {
                return; // Another thread was faster.
            }
            *place = Some(Arc::clone(head));
        }
        let now = self.clock.fetch_add(1, Ordering::Relaxed) + 1;
        table.last_used.store(now, Ordering::Relaxed);

        // Tables that no longer exist have freed their memory already.
        tables.retain(|(table, size)| {
            let exists = table.strong_count() > 0;
            *memory -= if exists { 0 } else { *size };
            exists
        });
        tables.push((Arc::downgrade(table), head.memory()));
        *memory += head.memory();
        while *memory > self.limit {
            let last_used = |(table, _): &(Weak<Table>, usize)| {
                let table = table.upgrade()?;
                Some(table.last_used.load(Ordering::Relaxed))
            };
            let least = (0..tables.len())
                .min_by_key(|&at| last_used(&tables[at]))
                .expect("something takes this memory");
            let (table, size) = tables.swap_remove(least);
            *memory -= size;
            if let Some(table) = table.upgrade() {
                *table.head.write().unwrap_or_else(PoisonError::into_inner) = None;
            }
        }
    }

    /// How many bytes of memory they take now.
    #[cfg(test)]
    pub fn memory(&self) -> usize {
        let loaded = self.loaded.lock().unwrap();
        let sizes = loaded.tables.iter().filter_map(|(table, size)| {
            let head = self::loaded(&*table.upgrade()?)?;
            assert_eq!(head.memory(), *size);
            Some(size)
        });
        sizes.sum()
    }
}

/// The head of this table if it is in memory.
pub fn loaded(table: &Table) -> Option<Arc<Head>> {
    table
        .head
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}
