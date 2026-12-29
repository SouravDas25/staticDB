//! The keys of objects, and their versions.

use crate::error::Error;

/// A key that belongs to whoever has it. Everybody else uses `&[u8]`.
///
/// Only this line says what it is made of. It is always made from a slice, so it takes no more
/// memory than its length says.
pub type Key = Vec<u8>;

/// The longest key, in bytes.
pub const MAX_KEY: usize = u16::MAX as usize;

/// The number of a commit. In each store, the first one is 1, and each one is 1 higher.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommitNo(pub u64);

/// Stands for a moment from which on some objects are no longer needed. It goes up each time that more
/// of them are not needed any more, and means the same on all disks. With 0, everything is needed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClearingNo(pub u64);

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
}
