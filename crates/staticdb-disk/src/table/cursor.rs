//! Reads a table from front to back.

use std::cmp::Reverse;
use std::sync::Arc;

use super::{Entry, Head, Heads, OBJECTS, ObjectHead, Objects, Table};
use crate::memtable::Target;
use staticdb_files::PageFile;
use staticdb_types::{Bound, CommitNo, Error, HashedKey, KeyHash, KeyHasher};

/// How many blocks are read at once: 256 KiB.
const AHEAD: u32 = 64;
/// How many a list reads at first. It may need only a few objects of each table. Each time it needs
/// more, it reads twice as many.
const FIRST_AHEAD: u32 = 4;
/// How many bytes that were used already are kept until they are dropped.
const KEPT: usize = AHEAD as usize * OBJECTS;

/// A place in a table. It always stands on an object, whose key and value are in memory.
pub struct Cursor {
    objects: Objects,
    now: Now,
    is_for_list: bool,
}

struct Now {
    head: ObjectHead,
    hash: KeyHash,
    whole: u64,
}

impl Cursor {
    /// Starts at the first object after `start`. Gives `None` if there is none.
    pub fn open(
        table: &Arc<Table>,
        start: &Bound,
        hasher: &KeyHasher,
        file: &mut PageFile,
    ) -> Result<Option<Self>, Error> {
        let head = table.head(file);
        let result = head.and_then(|head| Self::try_open(table, head, start, hasher, file, AHEAD));
        result.inspect_err(|error| table.mark_damaged(error))
    }

    /// The same for a list. Like every read, it keeps the head of the table in memory, and does not mark
    /// damage. See [`Table::mark_damaged`].
    pub fn open_for_list(
        table: &Arc<Table>,
        start: &Bound,
        heads: &Heads,
        hasher: &KeyHasher,
        file: &mut PageFile,
    ) -> Result<Option<Self>, Error> {
        let head = heads.get(table, file)?;
        let cursor = Self::try_open(table, head, start, hasher, file, FIRST_AHEAD)?;
        Ok(cursor.map(|cursor| Self {
            is_for_list: true,
            ..cursor
        }))
    }

    /// The first key after `start`, without reading more than necessary.
    pub fn first_key(
        table: &Arc<Table>,
        start: &Bound,
        hasher: &KeyHasher,
        file: &mut PageFile,
    ) -> Result<Option<Bound>, Error> {
        let head = table.head(file);
        let cursor = head.and_then(|head| Self::try_open(table, head, start, hasher, file, 1));
        let cursor = cursor.inspect_err(|error| table.mark_damaged(error))?;
        Ok(cursor.map(|cursor| {
            let key = cursor.key();
            Bound {
                hash: key.hash,
                key: Some(key.key.into()),
            }
        }))
    }

    fn try_open(
        table: &Arc<Table>,
        head: Arc<Head>,
        start: &Bound,
        hasher: &KeyHasher,
        file: &mut PageFile,
        ahead: u32,
    ) -> Result<Option<Self>, Error> {
        let key = start.key.as_deref().unwrap_or_default();
        // If this is before all of them, the first object is the first one that counts.
        let block = head.index.find(start.hash, key).unwrap_or(0);
        let mut objects = Objects::from_block(Arc::clone(table), head, file, block, ahead)?;
        let mut next = Self::read(&mut objects, hasher, file)?;
        while let Some(now) = &next {
            if start.is_before(now.hash, key_of(&objects, now)) {
                break;
            }
            objects.at += now.head.key_length + now.head.value_length;
            next = Self::read(&mut objects, hasher, file)?;
        }
        Ok(next.map(|now| Self {
            objects,
            now,
            is_for_list: false,
        }))
    }

    /// Reads the object at `at`, or gives `None` at the end of the table.
    fn read(
        objects: &mut Objects,
        hasher: &KeyHasher,
        file: &mut PageFile,
    ) -> Result<Option<Now>, Error> {
        let used = objects.at.min(objects.bytes.len()) / OBJECTS;
        if used * OBJECTS >= KEPT {
            objects.bytes.drain(..used * OBJECTS);
            objects.at -= used * OBJECTS;
            objects.first_block += u32::try_from(used).expect("tables have fewer blocks");
        }
        let position = u64::from(objects.first_block) * OBJECTS as u64 + objects.at as u64;
        if position == objects.head.objects_size {
            return Ok(None);
        }
        let head = objects.next_head(file)?;
        objects.need(file, head.key_length + head.value_length)?;
        let key = &objects.bytes[objects.at..objects.at + head.key_length];
        let HashedKey { hash, whole, .. } = hasher.with_hashes(key);
        Ok(Some(Now { head, hash, whole }))
    }

    /// Moves on to the next object. Gives `false` at the end of the table.
    pub fn advance(&mut self, hasher: &KeyHasher, file: &mut PageFile) -> Result<bool, Error> {
        let result = self.try_advance(hasher, file);
        result.inspect_err(|error| {
            if !self.is_for_list {
                self.objects.table.mark_damaged(error);
            }
        })
    }

    fn try_advance(&mut self, hasher: &KeyHasher, file: &mut PageFile) -> Result<bool, Error> {
        let loaded = self.objects.next_block;
        self.objects.at += self.now.head.key_length + self.now.head.value_length;
        let Some(next) = Self::read(&mut self.objects, hasher, file)? else {
            return Ok(false);
        };
        self.now = next;
        if self.objects.next_block > loaded {
            self.objects.ahead = (2 * self.objects.ahead).min(AHEAD);
        }
        Ok(true)
    }

    pub fn key(&self) -> HashedKey<'_> {
        HashedKey {
            key: key_of(&self.objects, &self.now),
            hash: self.now.hash,
            whole: self.now.whole,
        }
    }

    /// Where the object is sorted among those of other tables and of memory.
    pub fn target(&self) -> Target<'_> {
        let key = key_of(&self.objects, &self.now);
        (self.now.hash, key, Reverse(self.commit_no()))
    }

    pub const fn commit_no(&self) -> CommitNo {
        self.now.head.commit_no
    }

    pub fn entry(&self) -> Entry<'_> {
        let start = self.objects.at + self.now.head.key_length;
        self.objects.entry(&self.now.head, start)
    }
}

fn key_of<'a>(objects: &'a Objects, now: &Now) -> &'a [u8] {
    &objects.bytes[objects.at..objects.at + now.head.key_length]
}
