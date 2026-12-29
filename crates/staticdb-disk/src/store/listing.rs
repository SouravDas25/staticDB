//! Lists what is on a disk, in parts.
//!
//! Each part takes the layers as they are when it begins, and merges them like [`crate::compaction`]. The
//! next one goes on after the last key, with the layers of that moment. Nothing is held between two
//! parts, so a slow reader never keeps old tables on the disk.
//!
//! The cache is left alone. It does not know which objects are missing in it, and a long list would push
//! out what is read often.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;
use std::sync::Arc;
use std::vec;

use super::shared::{Shared, Value};
use crate::compaction::{Run, next_object, overlap};
use crate::manifest::MANIFEST;
use crate::memtable::{Memtable, Place, Target};
use crate::stored::Stored;
use staticdb_files::PageFile;
use staticdb_types::{Bound, CommitNo, Error, Key, KeyHash, KeyHasher, Version, split_key};

/// How many keys are copied from a memory table at once. Commits wait meanwhile.
const AT_ONCE: usize = 64;
/// Going through an object takes some time even if it is tiny, so each one counts for this many bytes
/// more.
const EACH: usize = 64;

/// What to list.
#[derive(Clone)]
pub enum Listing {
    /// Everything that begins with these bytes. They have to contain the whole first field of the keys,
    /// see [`staticdb_types::key_with_field`]. So all of it is in one place, and nothing else is read.
    Prefix(Key),
    /// Everything for which this function gives `true`. The whole disk is read for that.
    Only(IsWanted),
}

/// Says for the bytes of a key whether its object belongs into a list.
pub type IsWanted = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// What a list says about an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedValue {
    /// The whole value.
    Small(Arc<[u8]>),
    /// Only the size of a value that has a place of its own.
    Large(u64),
}

/// A part of a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListPart {
    /// In the order of the disk: by the hash of the first field, then by the bytes of the key.
    pub objects: Vec<(Key, ListedValue)>,
    /// The next part comes after this key, or there is none. A part can be empty although there is more.
    pub next: Option<Key>,
}

/// When a part of a list ends. Each of them can be passed by one object.
#[derive(Debug, Clone, Copy)]
pub struct ListLimits {
    pub objects: usize,
    /// How many bytes the keys and values in it have.
    pub bytes: usize,
    /// How many bytes it goes through, also of what is deleted or not wanted. So no part takes long.
    pub read: usize,
}

/// Something that has each key once, in order.
enum Source<'a> {
    Memory {
        table: &'a Memtable,
        limit: CommitNo,
        /// The next few keys. It is only empty at the end.
        loaded: vec::IntoIter<(Place, Option<Stored>)>,
    },
    Tables(Run<'a>),
}

impl<'a> Source<'a> {
    fn memory(table: &'a Memtable, start: &Bound, limit: CommitNo) -> Self {
        let loaded = table.newest_from(start, limit, AT_ONCE).into_iter();
        Self::Memory {
            table,
            limit,
            loaded,
        }
    }

    fn target(&self) -> Option<Target<'_>> {
        match self {
            Self::Memory { loaded, .. } => {
                let (place, _) = loaded.as_slice().first()?;
                Some((place.hash, &place.key, place.commit_no))
            }
            Self::Tables(run) => run.target(),
        }
    }

    fn stored(&self) -> Option<Stored> {
        match self {
            Self::Memory { loaded, .. } => loaded.as_slice().first()?.1.clone(),
            Self::Tables(run) => run.cursor.as_ref()?.entry().stored(),
        }
    }

    /// Moves on to the next key, and gives how many bytes it went through.
    fn advance(&mut self, hasher: &KeyHasher, file: &mut PageFile) -> Result<usize, Error> {
        let mut size = EACH;
        match self {
            Self::Memory {
                table,
                limit,
                loaded,
            } => {
                if let Some((place, stored)) = loaded.next() {
                    size += place.key.len() + stored.as_ref().map_or(0, Stored::memory);
                    if loaded.as_slice().is_empty() {
                        let start = after(place.hash, place.key);
                        *self = Self::memory(table, &start, *limit);
                    }
                }
            }
            Self::Tables(run) => {
                if let Some(cursor) = &run.cursor {
                    size += cursor.key().key.len() + cursor.entry().bytes.len();
                }
                run.advance(hasher, file)?;
            }
        }
        Ok(size)
    }
}

/// Just after this key. No other key can be between the two.
fn after(hash: KeyHash, mut key: Key) -> Bound {
    key.push(0);
    Bound {
        hash,
        key: Some(key),
    }
}

impl Shared {
    /// See [`crate::Store::list`].
    pub fn list(
        &self,
        listing: &Listing,
        last: Option<Key>,
        file: &mut PageFile,
    ) -> Result<ListPart, Error> {
        let mut start = match listing {
            Listing::Prefix(prefix) if split_key(prefix).is_none() => {
                let problem = "a list needs the whole first field of its keys";
                return Err(Error::Invalid(problem));
            }
            Listing::Prefix(prefix) => Bound {
                hash: self.hasher.hash(prefix),
                key: Some(prefix.clone()),
            },
            Listing::Only(_) => Bound::START,
        };
        if let Some(last) = last {
            start = start.max(after(self.hasher.hash(&last), last));
        }

        let (layers, limit) = self.now();
        let tables = &layers.tables;
        let memory = layers.memory().map(|recent| &recent.memory);
        let mut sources: Vec<_> = memory
            .map(|table| Source::memory(table, &start, limit))
            .collect();
        let new = tables.new.iter().map(slice::from_ref);
        let levels = tables.levels.iter();
        for parts in new.chain(levels.map(|level| &level[overlap(level, &start, None)])) {
            let run = Run::open(parts, &start, Some(&self.heads), &self.hasher, file)?;
            sources.push(Source::Tables(run));
        }

        let mut part = ListPart {
            objects: Vec::new(),
            next: None,
        };
        let (mut bytes, mut read) = (0, 0);
        // The key that all sources have passed.
        let mut last = Key::new();
        while let Some(newest) = next_object(sources.iter().map(Source::target)) {
            if self.is_closing() {
                return Err(Error::Unavailable);
            }
            let source = &sources[newest];
            let (hash, key, commit_no) = source.target().expect("it has the next key");
            let commit_no = commit_no.0;
            if commit_no > limit {
                let problem = "a table has a commit that does not exist yet";
                return Err(Error::damaged(MANIFEST, 0, problem));
            }
            let is_wanted = match listing {
                // All others that begin with it were before this one.
                Listing::Prefix(prefix) if !key.starts_with(prefix) => break,
                Listing::Prefix(_) => true,
                // A panic must not end the thread, because others need it.
                Listing::Only(is_wanted) => catch_unwind(AssertUnwindSafe(|| is_wanted(key)))
                    .map_err(|_| Error::Invalid("the function of a list has failed"))?,
            };
            let limits = &self.list_limits;
            if part.objects.len() >= limits.objects || bytes >= limits.bytes || read >= limits.read
            {
                part.next = Some(last);
                break;
            }
            last.clear();
            last.extend_from_slice(key);
            if is_wanted {
                let stored = source.stored().map(|stored| (stored, Version(commit_no)));
                if let Some((value, _)) = self.value_of(&last, stored, limit, file)? {
                    bytes += last.len();
                    let value = match value {
                        Value::Small(value) => {
                            bytes += value.len();
                            ListedValue::Small(value)
                        }
                        Value::Large(place) => ListedValue::Large(place.size()),
                    };
                    part.objects.push((last.clone(), value));
                }
            }
            // Older changes to the same key do not count.
            for source in &mut sources {
                let target = source.target();
                if target.is_some_and(|(other, key, _)| (other, key) == (hash, &last)) {
                    read += source.advance(&self.hasher, file)?;
                }
            }
        }
        Ok(part)
    }
}
