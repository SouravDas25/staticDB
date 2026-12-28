//! Leaves out the objects that the layer above no longer needs.
//!
//! The disk does not know why they are not needed. It only gets a function that says it for the
//! bytes of a key, and a number that goes up each time that the answers change. Whoever merges,
//! saves or copies objects asks the function and leaves out what is not needed. Tables that are not
//! merged anyway are read once for each number.
//!
//! [`Marks`] say for each table what is certain about it. The rule for them is simple: a table is
//! cleared up to a number only if the function of that number was asked for all of its keys.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::compaction::Failure;
use crate::large::LargeId;
use crate::levels::Part;
use crate::memtable::Memtable;
use crate::table::{Builder, Cursor, Table, UnflushedTable};
use staticdb_files::{OwnerId, PageFile, Pages};
use staticdb_types::{ClearingNo, Input, KeyHasher, Problem};

/// Says for the bytes of a key whether its object is still needed.
pub type IsNeeded = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// What is needed from one moment on. The number and the function always go together.
#[derive(Default)]
pub struct Clearing {
    pub number: ClearingNo,
    /// There is none as long as everything is needed. Then nobody has to ask.
    is_needed: Option<IsNeeded>,
    pub aside: Mutex<Aside>,
}

/// Tables that could not be cleared. All of this is only in memory, so after the next opening they
/// are tried again, and with the next number as well.
#[derive(Default)]
pub struct Aside {
    /// They stay as they are: they cannot be read, or the function fails for one of their keys.
    pub given_up: HashSet<OwnerId>,
    /// There was no room to write them again. All others come first.
    pub waiting: HashSet<OwnerId>,
}

impl Clearing {
    pub fn new(number: ClearingNo, is_needed: IsNeeded) -> Self {
        Self {
            number,
            is_needed: Some(is_needed),
            aside: Mutex::default(),
        }
    }

    /// For a piece of work in which every key is asked for. It is certain already that nothing in it
    /// was unneeded at the number `before`.
    pub fn ask(&self, before: ClearingNo) -> Questions<'_> {
        Questions {
            number: self.number.max(before),
            before,
            is_needed: self.is_needed.as_ref().filter(|_| before < self.number),
            has_failed: AtomicBool::new(false),
        }
    }

    /// Asks for everything in a memory table that was read back from the WAL, and gives its mark.
    pub fn in_memory(&self, memory: &Memtable) -> ClearingNo {
        let questions = self.ask(ClearingNo(0));
        let result = memory.each_newest(|key, _, _| match questions.is_needed(key) {
            true => Ok(()),
            false => Err(()),
        });
        // It is saved soon if something in it is not needed.
        result.map_or(ClearingNo(0), |()| questions.cleared())
    }

    /// Asks for one key alone. If nobody can tell, it is needed.
    pub fn is_needed(&self, key: &[u8]) -> bool {
        self.ask(ClearingNo(0)).is_needed(key)
    }
}

/// Asks the function for each key of a piece of work, such as a table. Several threads can share it.
pub struct Questions<'a> {
    number: ClearingNo,
    before: ClearingNo,
    /// There is none if the answers are known already.
    is_needed: Option<&'a IsNeeded>,
    has_failed: AtomicBool,
}

impl Questions<'_> {
    /// Whether the object of this key has to stay.
    pub fn is_needed(&self, key: &[u8]) -> bool {
        let Some(is_needed) = self.is_needed else {
            return true;
        };
        // After a panic, it is not asked again. In doubt, everything stays.
        self.has_failed()
            || catch_unwind(AssertUnwindSafe(|| is_needed(key))).unwrap_or_else(|_| {
                self.has_failed.store(true, Ordering::Relaxed);
                true
            })
    }

    /// Whether the function panicked. Then nobody knows about the keys that came after that.
    pub fn has_failed(&self) -> bool {
        self.has_failed.load(Ordering::Relaxed)
    }

    /// Up to which number all that was kept is certain to be needed, now that every key was asked for.
    pub fn cleared(&self) -> ClearingNo {
        match self.has_failed() {
            true => self.before,
            false => self.number,
        }
    }
}

/// What is known about objects in a table that are not needed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Marks {
    /// It has nothing that was not needed at this number.
    pub cleared: ClearingNo,
    /// It was read to find out for this number. If it is higher than the other one, there was something
    /// that is not needed, but too little to write all the rest again.
    pub read: ClearingNo,
}

impl Marks {
    /// It is certain that everything in the table was needed at this number.
    pub const fn cleared(number: ClearingNo) -> Self {
        Self {
            cleared: number,
            read: number,
        }
    }

    pub fn write(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.cleared.0.to_le_bytes());
        out.extend_from_slice(&self.read.0.to_le_bytes());
    }

    /// Reads what [`Marks::write`] wrote.
    pub fn from_input(input: &mut Input<'_>) -> Result<Self, Problem> {
        const SHORT: Problem = "the marks of a table are cut off";
        let mut number = || input.u64().map(ClearingNo).ok_or(SHORT);
        let marks = Self {
            cleared: number()?,
            read: number()?,
        };
        match marks.cleared <= marks.read {
            true => Ok(marks),
            false => Err("a table was cleared without reading it"),
        }
    }
}

/// What is not needed in a table.
#[derive(Default)]
pub struct Unneeded {
    /// How many bytes the keys and values of all objects take, and of those that are not needed.
    pub all_bytes: u64,
    pub bytes: u64,
    /// The large values among them.
    pub large: Vec<LargeId>,
}

impl Unneeded {
    /// Whether it is so much that the table should be written again: a tenth.
    pub const fn is_much(&self) -> bool {
        self.bytes > 0 && self.bytes * 10 >= self.all_bytes
    }
}

/// Reads this part of a table, and finds out what is not needed in it.
pub fn look_through(
    part: &Part,
    questions: &Questions<'_>,
    hasher: &KeyHasher,
    file: &mut PageFile,
    is_closing: &AtomicBool,
) -> Result<Unneeded, Failure> {
    let mut found = Unneeded::default();
    each_object(part, hasher, file, is_closing, |cursor| {
        let (key, entry) = (cursor.key(), cursor.entry());
        let bytes = (key.key.len() + entry.bytes.len()) as u64;
        found.all_bytes += bytes;
        if !questions.is_needed(key.key) {
            found.bytes += bytes;
            let owner = entry.large_value();
            found
                .large
                .extend(owner.map(|owner| (hasher.id(key.key), owner)));
        }
        // Nothing that comes after a panic would count.
        Ok(!questions.has_failed())
    })?;
    Ok(found)
}

/// Writes this part of a table again without what is not needed. Gives `None` if nothing is left.
pub fn write_again(
    part: &Part,
    has_filter: bool,
    questions: &Questions<'_>,
    pages: &Pages,
    hasher: &KeyHasher,
    file: &mut PageFile,
    is_closing: &AtomicBool,
) -> Result<Option<Table>, Failure> {
    let first_commit = part.table.first_commit();
    let mut builder = None;
    each_object(part, hasher, file, is_closing, |cursor| {
        let key = cursor.key();
        if questions.is_needed(key.key) {
            builder
                .get_or_insert_with(|| Builder::new(pages, first_commit, has_filter))
                .add(&key, cursor.commit_no(), cursor.entry())?;
        }
        Ok(true)
    })?;
    let table = builder.map(Builder::finish).transpose()?;
    let tables = UnflushedTable::flush(table.into_iter().collect(), pages);
    Ok(tables.map_err(Failure::Write)?.pop())
}

/// Passes on all objects in this part of a table, in order, until it gives `false`.
fn each_object(
    part: &Part,
    hasher: &KeyHasher,
    file: &mut PageFile,
    is_closing: &AtomicBool,
    mut use_object: impl FnMut(&Cursor) -> Result<bool, Failure>,
) -> Result<(), Failure> {
    let Some(mut cursor) = Cursor::open(&part.table, &part.start, hasher, file)? else {
        return Ok(());
    };
    loop {
        if is_closing.load(Ordering::Relaxed) {
            return Err(Failure::Interrupted);
        }
        if !use_object(&cursor)? || !cursor.advance(hasher, file)? {
            return Ok(());
        }
    }
}
