//! Reads a table from front to back.

use std::cmp::Ordering;
use std::sync::Arc;

use super::{ObjectHead, Objects, PIECE, PUT, Table};
use crate::error::Error;
use crate::object::{CommitNo, DataType};
use crate::pages::Reader;
use crate::shard::{Bound, HashedKey, KeyHash, KeyHasher};

/// How many blocks are read at once: 256 KiB.
const AHEAD: u32 = 64;
/// How many bytes that were used already are kept until they are dropped.
const KEPT: usize = AHEAD as usize * PIECE;

/// A place in a table. It always stands on an object, whose key and value are in memory.
pub(crate) struct Cursor {
    objects: Objects,
    now: Now,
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
        reader: &mut Reader,
    ) -> Result<Option<Self>, Error> {
        let result = Self::try_open(table, start, hasher, reader);
        result.inspect_err(|error| table.mark_damaged(error))
    }

    fn try_open(
        table: &Arc<Table>,
        start: &Bound,
        hasher: &KeyHasher,
        reader: &mut Reader,
    ) -> Result<Option<Self>, Error> {
        let head = table.head(reader)?;
        let key = start.key.as_deref().unwrap_or_default();
        // If this is before all of them, the first object is the first one that counts.
        let block = head.index.find(start.hash, key).unwrap_or(0);
        let mut objects = Objects::from_block(Arc::clone(table), head, reader, block, AHEAD)?;
        let mut next = Self::read(&mut objects, hasher, reader)?;
        while let Some(now) = &next {
            if start.is_before(now.hash, key_of(&objects, now)) {
                break;
            }
            objects.at += now.head.key_length + now.head.value_length;
            next = Self::read(&mut objects, hasher, reader)?;
        }
        Ok(next.map(|now| Self { objects, now }))
    }

    /// Reads the object at `at`, or gives `None` at the end of the table.
    fn read(
        objects: &mut Objects,
        hasher: &KeyHasher,
        reader: &mut Reader,
    ) -> Result<Option<Now>, Error> {
        let used = objects.at.min(objects.bytes.len()) / PIECE;
        if used * PIECE >= KEPT {
            objects.bytes.drain(..used * PIECE);
            objects.at -= used * PIECE;
            objects.first_block += u32::try_from(used).expect("tables have fewer blocks");
        }
        let position = u64::from(objects.first_block) * PIECE as u64 + objects.at as u64;
        if position == objects.head.objects_size {
            return Ok(None);
        }
        let head = objects.next_head(reader)?;
        objects.need(reader, head.key_length + head.value_length)?;
        let key = &objects.bytes[objects.at..objects.at + head.key_length];
        let key = str::from_utf8(key).map_err(|_| objects.damaged("a key is not UTF-8"))?;
        let HashedKey { hash, whole, .. } = hasher.with_hashes(key);
        Ok(Some(Now { head, hash, whole }))
    }

    /// Moves on to the next object. Gives `false` at the end of the table.
    pub fn advance(&mut self, hasher: &KeyHasher, reader: &mut Reader) -> Result<bool, Error> {
        let result = self.try_advance(hasher, reader);
        result.inspect_err(|error| self.objects.table.mark_damaged(error))
    }

    fn try_advance(&mut self, hasher: &KeyHasher, reader: &mut Reader) -> Result<bool, Error> {
        self.objects.at += self.now.head.key_length + self.now.head.value_length;
        let Some(next) = Self::read(&mut self.objects, hasher, reader)? else {
            return Ok(false);
        };
        self.now = next;
        Ok(true)
    }

    pub fn key(&self) -> HashedKey<'_> {
        HashedKey {
            key: key_of(&self.objects, &self.now),
            hash: self.now.hash,
            whole: self.now.whole,
        }
    }

    /// Which of two objects comes first in the sort order.
    pub fn compare(&self, other: &Self) -> Ordering {
        let key = |cursor: &Self| {
            let start = cursor.objects.at;
            start..start + cursor.now.head.key_length
        };
        // The keys are needed only for the same hash, which is rare.
        self.now
            .hash
            .cmp(&other.now.hash)
            .then_with(|| self.objects.bytes[key(self)].cmp(&other.objects.bytes[key(other)]))
    }

    pub const fn commit_no(&self) -> CommitNo {
        self.now.head.commit_no
    }

    /// The data type and the value, or `None` if the key was deleted.
    pub fn object(&self) -> Option<(&DataType, &[u8])> {
        let head = &self.now.head;
        let start = self.objects.at + head.key_length;
        let bytes = &self.objects.bytes[start..start + head.value_length];
        (head.kind == PUT).then(|| (self.objects.data_type(head), bytes))
    }
}

fn key_of<'a>(objects: &'a Objects, now: &Now) -> &'a str {
    let key = &objects.bytes[objects.at..objects.at + now.head.key_length];
    str::from_utf8(key).expect("it was checked when it was read")
}
