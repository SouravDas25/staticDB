//! What a store keeps for a key.

use staticdb_files::{OwnerId, PIECE};
use staticdb_types::{DataType, Object};

/// Values up to this size are saved in sorted tables, next to their key. It is also how
/// much of a large value is read or written at once: 64 pieces, or nearly 256 KiB.
pub const MOST_SMALL: usize = 64 * PIECE;

/// What is saved for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Small(Object),
    Large(Pointer),
}

impl Stored {
    /// About how much memory the value and the name of its data type take. Others can use the same
    /// memory, because cloning does not copy them.
    pub fn memory(&self) -> usize {
        match self {
            Self::Small(object) => object.bytes.len() + object.data_type.as_str().len(),
            Self::Large(pointer) => pointer.data_type.as_str().len(),
        }
    }
}

/// Says which large value belongs to a key. Where it is on the disk is known elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    pub data_type: DataType,
    pub owner: OwnerId,
    pub size: u64,
}
