//! Objects, their data types, and the changes that make up a commit.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::error::Error;
use crate::format::{CHANGE_HEAD, MAX_CHANGES, MAX_KEY, MAX_LABEL};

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
    /// `None` deletes the key.
    by_key: BTreeMap<String, Option<Object>>,
    /// How many bytes the changes take in the WAL.
    size: usize,
}

impl Changes {
    /// No changes yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces a value.
    ///
    /// # Errors
    ///
    /// Fails if the key is empty or over 65,535 bytes, or if the changes would
    /// add up to more than 64 MiB. The changes made so far are kept.
    pub fn set(
        &mut self,
        key: &str,
        value: impl Into<Arc<[u8]>>,
        data_type: DataType,
    ) -> Result<(), Error> {
        let bytes = value.into();
        self.change(key, Some(Object { data_type, bytes }))
    }

    /// Deletes a key. Deleting a key that does not exist is not an error.
    ///
    /// # Errors
    ///
    /// The same as for [`Changes::set`].
    pub fn delete(&mut self, key: &str) -> Result<(), Error> {
        self.change(key, None)
    }

    /// How many keys are changed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Whether there is nothing to save.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    pub(crate) const fn size(&self) -> usize {
        self.size
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, Option<&Object>)> {
        self.by_key
            .iter()
            .map(|(key, object)| (key.as_str(), object.as_ref()))
    }

    fn change(&mut self, key: &str, object: Option<Object>) -> Result<(), Error> {
        check_key(key)?;
        let replaced = self
            .by_key
            .get(key)
            .map_or(0, |old| change_size(key, old.as_ref()));
        let size = self.size - replaced + change_size(key, object.as_ref());
        if size > MAX_CHANGES {
            return Err(Error::TooLarge("one commit can hold at most 64 MiB"));
        }
        self.size = size;
        self.by_key.insert(key.to_owned(), object);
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

fn change_size(key: &str, object: Option<&Object>) -> usize {
    let object = object.map_or(0, |object| {
        let label = match &object.data_type {
            DataType::Block => 0,
            DataType::Label(Label(text)) => text.len(),
        };
        label + object.bytes.len()
    });
    CHANGE_HEAD + key.len() + object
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
        let most = MAX_CHANGES - CHANGE_HEAD - 1;
        changes.set("a", vec![1; most], DataType::Block).unwrap();
        assert_eq!(changes.size(), MAX_CHANGES);
        assert!(matches!(changes.delete("b"), Err(Error::TooLarge(_))));
        assert!(matches!(
            changes.set("a", vec![1; most + 1], DataType::Block),
            Err(Error::TooLarge(_))
        ));
        assert_eq!((changes.len(), changes.size()), (1, MAX_CHANGES));

        // Replacing the large value makes room again.
        changes.set("a", *b"small", DataType::Block).unwrap();
        changes.delete("b").unwrap();
        assert_eq!(changes.size(), 2 * (CHANGE_HEAD + 1) + 5);
    }
}
