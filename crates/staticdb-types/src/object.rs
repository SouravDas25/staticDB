//! Objects, their data types and keys.

use std::fmt;
use std::sync::Arc;

use crate::error::Error;

/// A key that belongs to whoever has it. Everybody else uses `&[u8]`.
///
/// Only this line says what it is made of. It is always made from a slice, so it takes no more
/// memory than its length says.
pub type Key = Vec<u8>;

/// The longest key, in bytes.
pub const MAX_KEY: usize = u16::MAX as usize;
/// The longest name of a data type.
const MAX_LABEL: usize = u8::MAX as usize;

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

/// The number of a commit. The first one is 1, and each one is 1 higher. Only a store that takes
/// over partitions can leave some out, so that it goes on above the store that had them before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitNo(pub u64);

/// Stands for a moment from which on some objects are no longer needed. It goes up each time that more
/// of them are not needed any more, and means the same on all disks. With 0, everything is needed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClearingNo(pub u64);

impl ClearingNo {
    /// For something without any objects.
    pub const MAX: Self = Self(u64::MAX);
}

/// Which version of an object this is: the number of the commit that saved it last. So no two
/// versions of the same key are ever equal.
///
/// Only this line says what it is made of. Versions can be compared, but nothing else can be
/// learned from them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Version(pub CommitNo);

/// Whether this can be a key.
#[doc(hidden)]
pub fn check_key(key: &[u8]) -> Result<(), Error> {
    if key.is_empty() {
        return Err(Error::Invalid("a key cannot be empty"));
    }
    if key.len() > MAX_KEY {
        return Err(Error::TooLarge("a key can have at most 65,535 bytes"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_bytes_can_be_a_key() {
        for key in crate::testing::all_kinds_of_keys() {
            assert!(check_key(&key).is_ok());
        }
        assert!(matches!(check_key(b""), Err(Error::Invalid(_))));
        let too_long = vec![0xFF; MAX_KEY + 1];
        assert!(matches!(check_key(&too_long), Err(Error::TooLarge(_))));
    }

    #[test]
    fn labels_are_checked() {
        assert_eq!(DataType::label("block").unwrap(), DataType::Block);
        assert_eq!(DataType::label("image/png").unwrap().as_str(), "image/png");
        assert!(DataType::label(&"x".repeat(255)).is_ok());
        for bad in ["", "two\nlines", "é", &"x".repeat(256)] {
            assert!(matches!(DataType::label(bad), Err(Error::Invalid(_))));
        }
    }
}
