//! The changes that make up a commit.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::handover::Handover;
use crate::stored::{MOST_SMALL, Pointer, Stored};
use staticdb_files::{Place, PlaceInfo};
use staticdb_types::{DataType, Error, Key, Object, check_key};

/// The most that the changes of one commit can take.
pub const MAX_CHANGES: usize = 64 << 20;
/// What comes before the key of each change.
pub const CHANGE_HEAD: usize = 8;

/// A value that was uploaded, but does not belong to a key yet. A large one is on the disk
/// already. Made with `Database::upload`, and used with
/// [`Changes::set_uploaded`].
///
/// If it is dropped without being committed, its space is free again.
#[derive(Debug)]
pub struct Upload(pub Uploaded);

#[derive(Debug)]
pub enum Uploaded {
    /// It turned out to be small, so it is saved together with its key.
    Small(Arc<[u8]>),
    Large(Arc<Place>),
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

/// Changes that are saved together or not at all.
///
/// Each key is held once, with its last change. Cloning does not copy the values,
/// so it is cheap to keep a copy for trying again.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    by_key: BTreeMap<Key, Change>,
    /// What it says about keys that move to another store, or come from one.
    handover: Option<Box<Handover>>,
    /// How many bytes the changes take in the WAL.
    size: usize,
}

/// What happens to a key.
#[derive(Debug, Clone)]
pub enum Change {
    Delete,
    Set(Object),
    SetLarge(DataType, Arc<Place>),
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

    /// Adds or replaces a value. The key can be text or any other bytes.
    ///
    /// Values over 256 KiB are written to the disk on their own before the commit. If they
    /// do not fit in memory, use `Database::upload` instead.
    ///
    /// # Errors
    ///
    /// Fails if the key is empty or over 65,535 bytes, or if the changes would
    /// add up to more than 64 MiB without the values over 256 KiB. The changes made so far
    /// are kept.
    pub fn set(
        &mut self,
        key: impl AsRef<[u8]>,
        value: impl Into<Arc<[u8]>>,
        data_type: DataType,
    ) -> Result<(), Error> {
        let bytes = value.into();
        self.change(key.as_ref(), Change::Set(Object { data_type, bytes }))
    }

    /// Adds or replaces a value that was uploaded before.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn set_uploaded(
        &mut self,
        key: impl AsRef<[u8]>,
        value: Upload,
        data_type: DataType,
    ) -> Result<(), Error> {
        match value.0 {
            Uploaded::Small(bytes) => self.set(key, bytes, data_type),
            Uploaded::Large(large) => self.change(key.as_ref(), Change::SetLarge(data_type, large)),
        }
    }

    /// Deletes a key. Deleting a key that does not exist is not an error.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> Result<(), Error> {
        self.change(key.as_ref(), Change::Delete)
    }

    /// What one store saves when keys move.
    #[doc(hidden)]
    pub fn handing_over(handover: Handover) -> Result<Self, Error> {
        let size = CHANGE_HEAD + handover.encode().len();
        if size > MAX_CHANGES {
            return Err(Error::TooLarge("one step has too many large values"));
        }
        Ok(Self {
            by_key: BTreeMap::new(),
            handover: Some(Box::new(handover)),
            size,
        })
    }

    #[doc(hidden)]
    pub fn handover(&self) -> Option<&Handover> {
        self.handover.as_deref()
    }

    /// Adds a change that was in another commit before.
    #[doc(hidden)]
    pub fn add(&mut self, key: Key, change: Change) {
        self.size += change_size(&key, &change);
        let before = self.by_key.insert(key, change);
        assert!(before.is_none(), "each key is only in one of them");
    }

    /// Splits a commit by what this says about each key.
    #[doc(hidden)]
    pub fn split(self, part_of: impl Fn(&[u8]) -> usize) -> Vec<(usize, Self)> {
        let mut parts = BTreeMap::<usize, Self>::new();
        for (key, change) in self.by_key {
            parts.entry(part_of(&key)).or_default().add(key, change);
        }
        parts.into_iter().collect()
    }

    /// Puts a commit together again that was split.
    #[doc(hidden)]
    pub fn join(parts: Vec<(usize, Self)>) -> Self {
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
    #[doc(hidden)]
    pub fn uploaded_elsewhere(&self, is_here: impl Fn(&Place) -> bool) -> Vec<(Key, Arc<Place>)> {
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

    #[doc(hidden)]
    pub const fn size(&self) -> usize {
        self.size
    }

    #[doc(hidden)]
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Change)> {
        self.by_key.iter().map(|(key, change)| (&**key, change))
    }

    /// Whether there are values that need room, other than those that are on the disk
    /// already.
    #[doc(hidden)]
    pub fn needs_room(&self) -> bool {
        let mut changes = self.by_key.values();
        changes.any(|change| matches!(change, Change::Set(_)))
    }

    /// Whether there are values that were uploaded before.
    #[doc(hidden)]
    pub fn has_uploaded(&self) -> bool {
        self.uploaded().next().is_some()
    }

    #[doc(hidden)]
    pub fn uploaded(&self) -> impl Iterator<Item = &Place> {
        self.by_key.values().filter_map(|change| match change {
            Change::SetLarge(_, large) => Some(&**large),
            _ => None,
        })
    }

    /// The size of the largest value that is not on the disk yet.
    #[doc(hidden)]
    #[must_use]
    pub fn largest(&self) -> u64 {
        let sizes = self.by_key.values().map(|change| match change {
            Change::Set(object) => object.bytes.len() as u64,
            Change::Delete | Change::SetLarge(..) => 0,
        });
        sizes.max().unwrap_or(0)
    }

    /// The keys that are changed.
    #[doc(hidden)]
    pub fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.by_key.keys().map(|key| &**key)
    }

    /// The values that are too large for sorted tables, but not on the disk yet.
    #[doc(hidden)]
    pub fn large(&self, most_small: usize) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.by_key
            .iter()
            .filter_map(move |(key, change)| match change {
                Change::Set(object) if object.bytes.len() > most_small => {
                    Some((&**key, &object.bytes[..]))
                }
                _ => None,
            })
    }

    /// Puts a value that is on the right disk now in the place of the one from before.
    #[doc(hidden)]
    pub fn set_large(&mut self, key: &[u8], large: Place) -> Result<(), Error> {
        let data_type = match self.by_key.get(key) {
            Some(Change::Set(object)) => object.data_type.clone(),
            Some(Change::SetLarge(data_type, _)) => data_type.clone(),
            Some(Change::Delete) | None => unreachable!("the changes stay the same meanwhile"),
        };
        // Its place can be in many parts, and then what is saved about it is long.
        self.change(key, Change::SetLarge(data_type, Arc::new(large)))
    }

    fn change(&mut self, key: &[u8], change: Change) -> Result<(), Error> {
        check_key(key)?;
        let replaced = self.by_key.get(key).map_or(0, |old| change_size(key, old));
        let size = self.size - replaced + change_size(key, &change);
        if size > MAX_CHANGES {
            return Err(Error::TooLarge("one commit can hold at most 64 MiB"));
        }
        self.size = size;
        self.by_key.insert(key.into(), change);
        Ok(())
    }
}

fn change_size(key: &[u8], change: &Change) -> usize {
    let label = |data_type: &DataType| match data_type {
        DataType::Block => 0,
        label @ DataType::Label(_) => label.as_str().len(),
    };
    let rest = match change {
        Change::Delete => 0,
        // Whatever is over the limit is moved somewhere else before the commit.
        Change::Set(object) if object.bytes.len() > MOST_SMALL => {
            label(&object.data_type) + PlaceInfo::SHORTEST
        }
        Change::Set(object) => label(&object.data_type) + object.bytes.len(),
        Change::SetLarge(data_type, large) => label(data_type) + large.info_length(),
    };
    CHANGE_HEAD + key.len() + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_checked() {
        let mut changes = Changes::new();
        assert!(matches!(changes.delete(""), Err(Error::Invalid(_))));
        assert!(changes.delete("k".repeat(65_535)).is_ok());
        assert!(matches!(
            changes.delete("k".repeat(65_536)),
            Err(Error::TooLarge(_))
        ));
        assert_eq!(changes.len(), 1);
    }

    /// Text is only another way to write the same bytes.
    #[test]
    fn keys_can_be_text_or_bytes() {
        let mut changes = Changes::new();
        let value = || (*b"value", DataType::Block);
        changes.set("schlüssel", value().0, value().1).unwrap();
        changes.delete(String::from("schlüssel")).unwrap();
        changes.delete("schlüssel".as_bytes()).unwrap();
        changes.delete(Vec::from("schlüssel")).unwrap();
        assert_eq!(changes.len(), 1);
        changes.delete(b"schl\xFCssel").unwrap();
        let upload = Upload(Uploaded::Small(value().0.into()));
        changes.set_uploaded([0xFF, 0], upload, value().1).unwrap();
        let keys: Vec<_> = changes.keys().collect();
        let expected = ["schlüssel".as_bytes(), b"schl\xFCssel", b"\xFF\0"];
        assert_eq!(keys, expected);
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
