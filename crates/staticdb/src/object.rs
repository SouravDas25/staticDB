//! Objects, their data types, and the changes that make up a commit.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::error::Error;
use crate::format::{CHANGE_HEAD, MAX_CHANGES, MAX_KEY, MAX_LABEL, POINTER_HEAD, RANGE};
use crate::handover::Handover;
use crate::large::Large;
use crate::pages::{BLOCK_DATA, OwnerId};

/// What the bytes of an object are.
///
/// The store saves it and gives it back. It does not check the bytes against it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataType {
    /// Plain bytes.
    Block,
    /// Anything else, such as `image/png`. Made with [`DataType::label`].
    Label(Label),
}

/// The text of a [`DataType::Label`]: 1 to 255 characters of printable ASCII.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Label(Arc<str>);

impl DataType {
    /// A data type with this name. `block` gives [`DataType::Block`].
    ///
    /// # Errors
    ///
    /// Fails if the text is empty, over 255 characters or not printable ASCII.
    pub fn label(text: &str) -> Result<Self, Error> {
        if text == "block" {
            return Ok(Self::Block);
        }
        if text.is_empty() || text.len() > MAX_LABEL {
            return Err(Error::Invalid("a data type needs 1 to 255 characters"));
        }
        if !text.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
            return Err(Error::Invalid("a data type must be printable ASCII"));
        }
        Ok(Self::Label(Label(text.into())))
    }

    /// The name, such as `block` or `image/png`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Block => "block",
            Self::Label(Label(text)) => text,
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A value together with its data type. Cloning it does not copy the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// What the bytes are.
    pub data_type: DataType,
    /// The value, exactly as it was given.
    pub bytes: Arc<[u8]>,
}

/// What is saved for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stored {
    Small(Object),
    Large(Pointer),
}

/// Says which large value belongs to a key. Where it is on the disk is known elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pointer {
    pub data_type: DataType,
    pub owner: OwnerId,
    pub size: u64,
}

/// A value that was uploaded, but does not belong to a key yet. A large one is on the disk
/// already. Made with [`Database::upload`](crate::Database::upload), and used with
/// [`Changes::set_uploaded`].
///
/// If it is dropped without being committed, its space is free again.
#[derive(Debug)]
pub struct Upload(pub(crate) Uploaded);

#[derive(Debug)]
pub(crate) enum Uploaded {
    /// It turned out to be small, so it is saved together with its key.
    Small(Arc<[u8]>),
    Large(Arc<Large>),
}

impl Upload {
    /// How many bytes the value has.
    #[must_use]
    pub fn size(&self) -> u64 {
        match &self.0 {
            Uploaded::Small(bytes) => bytes.len() as u64,
            Uploaded::Large(large) => large.size(),
        }
    }
}

/// The number of a commit. The first one is 1, and each one is 1 higher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitNo(pub(crate) u64);

impl CommitNo {
    /// The number itself.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Changes that are saved together or not at all.
///
/// Each key is held once, with its last change. Cloning does not copy the values,
/// so it is cheap to keep a copy for trying again.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    by_key: BTreeMap<String, Change>,
    /// A range of keys that moves to another store, or comes from one.
    handover: Option<Handover>,
    /// How many bytes the changes take in the WAL.
    size: usize,
}

/// Values up to this size are saved in sorted tables, next to their key. It is also how
/// much of a large value is read or written at once: 64 blocks, or nearly 256 KiB.
pub(crate) const MOST_SMALL: usize = 64 * BLOCK_DATA;

/// What happens to a key.
#[derive(Debug, Clone)]
pub(crate) enum Change {
    Delete,
    Set(Object),
    SetLarge(DataType, Arc<Large>),
}

impl Change {
    /// What has to be remembered for the key.
    pub fn stored(&self) -> Option<Stored> {
        match self {
            Self::Delete => None,
            Self::Set(object) => Some(Stored::Small(object.clone())),
            Self::SetLarge(data_type, large) => Some(Stored::Large(Pointer {
                data_type: data_type.clone(),
                owner: large.owner(),
                size: large.size(),
            })),
        }
    }
}

impl Changes {
    /// No changes yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces a value.
    ///
    /// Values over 256 KiB are written to the disk on their own before the commit. If they
    /// do not fit in memory, use [`Database::upload`](crate::Database::upload) instead.
    ///
    /// # Errors
    ///
    /// Fails if the key is empty or over 65,535 bytes, or if the changes would
    /// add up to more than 64 MiB without the values over 256 KiB. The changes made so far
    /// are kept.
    pub fn set(
        &mut self,
        key: &str,
        value: impl Into<Arc<[u8]>>,
        data_type: DataType,
    ) -> Result<(), Error> {
        let bytes = value.into();
        self.change(key, Change::Set(Object { data_type, bytes }))
    }

    /// Adds or replaces a value that was uploaded before.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn set_uploaded(
        &mut self,
        key: &str,
        value: Upload,
        data_type: DataType,
    ) -> Result<(), Error> {
        match value.0 {
            Uploaded::Small(bytes) => self.set(key, bytes, data_type),
            Uploaded::Large(large) => self.change(key, Change::SetLarge(data_type, large)),
        }
    }

    /// Deletes a key. Deleting a key that does not exist is not an error.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn delete(&mut self, key: &str) -> Result<(), Error> {
        self.change(key, Change::Delete)
    }

    /// The part of one store when a range of keys moves.
    pub(crate) fn handing_over(handover: Handover) -> Result<Self, Error> {
        let size = CHANGE_HEAD + handover.encode().len();
        if size > MAX_CHANGES {
            return Err(Error::TooLarge("one step has too many large values"));
        }
        Ok(Self {
            by_key: BTreeMap::new(),
            handover: Some(handover),
            size,
        })
    }

    pub(crate) const fn handover(&self) -> Option<&Handover> {
        self.handover.as_ref()
    }

    /// Adds a change that was in another commit before.
    pub(crate) fn add(&mut self, key: String, change: Change) {
        self.size += change_size(&key, &change);
        let before = self.by_key.insert(key, change);
        assert!(before.is_none(), "each key is only in one of them");
    }

    /// Splits a commit by what this says about each key.
    pub(crate) fn split(self, part_of: impl Fn(&str) -> usize) -> Vec<(usize, Self)> {
        let mut parts = BTreeMap::<usize, Self>::new();
        for (key, change) in self.by_key {
            parts.entry(part_of(&key)).or_default().add(key, change);
        }
        parts.into_iter().collect()
    }

    /// Puts a commit together again that was split.
    pub(crate) fn join(parts: Vec<(usize, Self)>) -> Self {
        let mut all = Self::default();
        for (_, part) in parts {
            if all.by_key.is_empty() {
                all = part;
                continue;
            }
            for (key, change) in part.by_key {
                all.add(key, change);
            }
        }
        all
    }

    /// The keys whose value was uploaded, but not to this place.
    pub(crate) fn uploaded_elsewhere(
        &self,
        is_here: impl Fn(&Large) -> bool,
    ) -> Vec<(String, Arc<Large>)> {
        let mut elsewhere = Vec::new();
        for (key, change) in &self.by_key {
            if let Change::SetLarge(_, large) = change
                && !is_here(large)
            {
                elsewhere.push((key.clone(), Arc::clone(large)));
            }
        }
        elsewhere
    }

    /// How many keys are changed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Whether there is nothing to save.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty() && self.handover.is_none()
    }

    pub(crate) const fn size(&self) -> usize {
        self.size
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &Change)> {
        self.by_key
            .iter()
            .map(|(key, change)| (key.as_str(), change))
    }

    /// Whether there are values that need room, other than those that are on the disk
    /// already.
    pub(crate) fn needs_room(&self) -> bool {
        let mut changes = self.by_key.values();
        changes.any(|change| matches!(change, Change::Set(_)))
    }

    /// Whether there are values that were uploaded before.
    pub(crate) fn has_uploaded(&self) -> bool {
        self.uploaded().next().is_some()
    }

    pub(crate) fn uploaded(&self) -> impl Iterator<Item = &Large> {
        self.by_key.values().filter_map(|change| match change {
            Change::SetLarge(_, large) => Some(&**large),
            _ => None,
        })
    }

    /// The values that are too large for sorted tables, but not on the disk yet.
    pub(crate) fn large(&self, most_small: usize) -> impl Iterator<Item = (&str, &[u8])> {
        self.by_key
            .iter()
            .filter_map(move |(key, change)| match change {
                Change::Set(object) if object.bytes.len() > most_small => {
                    Some((key.as_str(), &object.bytes[..]))
                }
                _ => None,
            })
    }

    /// Puts a value that is on the right disk now in the place of the one from before.
    pub(crate) fn set_large(&mut self, key: &str, large: Arc<Large>) -> Result<(), Error> {
        let data_type = match self.by_key.get(key) {
            Some(Change::Set(object)) => object.data_type.clone(),
            Some(Change::SetLarge(data_type, _)) => data_type.clone(),
            Some(Change::Delete) | None => unreachable!("the changes stay the same meanwhile"),
        };
        // The slots can be scattered, and then the list of them is long.
        self.change(key, Change::SetLarge(data_type, large))
    }

    fn change(&mut self, key: &str, change: Change) -> Result<(), Error> {
        check_key(key)?;
        let replaced = self.by_key.get(key).map_or(0, |old| change_size(key, old));
        let size = self.size - replaced + change_size(key, &change);
        if size > MAX_CHANGES {
            return Err(Error::TooLarge("one commit can hold at most 64 MiB"));
        }
        self.size = size;
        self.by_key.insert(key.to_owned(), change);
        Ok(())
    }
}

pub(crate) fn check_key(key: &str) -> Result<(), Error> {
    if key.is_empty() {
        return Err(Error::Invalid("a key cannot be empty"));
    }
    if key.len() > MAX_KEY {
        return Err(Error::TooLarge("a key can have at most 65,535 bytes"));
    }
    Ok(())
}

fn change_size(key: &str, change: &Change) -> usize {
    let label = |data_type: &DataType| match data_type {
        DataType::Block => 0,
        DataType::Label(Label(text)) => text.len(),
    };
    let rest = match change {
        Change::Delete => 0,
        // Whatever is over the limit is moved somewhere else before the commit.
        Change::Set(object) if object.bytes.len() > MOST_SMALL => {
            label(&object.data_type) + POINTER_HEAD + RANGE
        }
        Change::Set(object) => label(&object.data_type) + object.bytes.len(),
        Change::SetLarge(data_type, large) => {
            label(data_type) + POINTER_HEAD + RANGE * large.ranges().len()
        }
    };
    CHANGE_HEAD + key.len() + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_checked() {
        assert_eq!(DataType::label("block").unwrap(), DataType::Block);
        assert_eq!(DataType::label("image/png").unwrap().as_str(), "image/png");
        assert!(DataType::label(&"x".repeat(255)).is_ok());
        for bad in ["", "two\nlines", "é", &"x".repeat(256)] {
            assert!(matches!(DataType::label(bad), Err(Error::Invalid(_))));
        }
    }

    #[test]
    fn keys_are_checked() {
        let mut changes = Changes::new();
        assert!(matches!(changes.delete(""), Err(Error::Invalid(_))));
        assert!(changes.delete(&"k".repeat(65_535)).is_ok());
        assert!(matches!(
            changes.delete(&"k".repeat(65_536)),
            Err(Error::TooLarge(_))
        ));
        assert_eq!(changes.len(), 1);
    }

    #[test]
    fn a_refused_change_leaves_the_others_alone() {
        let mut changes = Changes::new();
        let value: Arc<[u8]> = vec![1; MOST_SMALL].into();
        let mut count = 0;
        while MAX_CHANGES - changes.size() >= CHANGE_HEAD + 3 + MOST_SMALL {
            let key = format!("{count:03}");
            changes.set(&key, value.clone(), DataType::Block).unwrap();
            count += 1;
        }
        let rest = MAX_CHANGES - changes.size() - CHANGE_HEAD - 1;
        changes.set("a", vec![1; rest], DataType::Block).unwrap();
        assert_eq!(changes.size(), MAX_CHANGES);
        assert!(matches!(changes.delete("b"), Err(Error::TooLarge(_))));
        assert!(matches!(
            changes.set("a", vec![1; rest + 1], DataType::Block),
            Err(Error::TooLarge(_))
        ));
        assert_eq!((changes.len(), changes.size()), (count + 1, MAX_CHANGES));

        // Replacing a value with a smaller one makes room again.
        changes.set("a", *b"small", DataType::Block).unwrap();
        changes.delete("b").unwrap();
        // A large one takes little room, because only its place is saved here.
        let large = vec![1; 2 * MAX_CHANGES];
        changes.set("c", large, DataType::Block).unwrap();
    }
}
