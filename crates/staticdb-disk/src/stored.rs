//! What a store keeps for a key.

use std::sync::Arc;

use staticdb_files::{OwnerId, PIECE};

/// Values up to this size are saved in sorted tables, next to their key. It is also how
/// much of a large value is read or written at once: 64 pieces, or nearly 256 KiB.
pub const MOST_SMALL: usize = 64 * PIECE;

/// What is saved for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Small(Arc<[u8]>),
    /// The number of the large value that belongs to this key. Where it is on the disk is known
    /// elsewhere.
    Large(OwnerId),
}

impl Stored {
    /// How much memory the value takes. Others can use the same memory, because cloning does not
    /// copy it.
    pub fn memory(&self) -> usize {
        match self {
            Self::Small(bytes) => bytes.len(),
            Self::Large(_) => 0,
        }
    }
}
