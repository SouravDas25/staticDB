//! What the engine keeps for a key.

use staticdb_disk::{BLOCK_DATA, OwnerId};
use staticdb_types::{DataType, Object};

/// Values up to this size are saved in sorted tables, next to their key. It is also how
/// much of a large value is read or written at once: 64 blocks, or nearly 256 KiB.
pub const MOST_SMALL: usize = 64 * BLOCK_DATA;

/// What is saved for a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Small(Object),
    Large(Pointer),
}

/// Says which large value belongs to a key. Where it is on the disk is known elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    pub data_type: DataType,
    pub owner: OwnerId,
    pub size: u64,
}
