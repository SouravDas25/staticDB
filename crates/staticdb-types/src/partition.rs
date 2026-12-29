//! Which keys are always on the same disk.

use crate::hash::KeyHash;

/// All keys whose hash starts with these 16 bits. It is always in one store as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Partition(pub u16);

impl Partition {
    /// How many there are.
    pub const COUNT: usize = 1 << u16::BITS;

    /// The partition that a key with this hash is in.
    pub const fn of(hash: KeyHash) -> Self {
        let [.., low, high] = hash.0.to_le_bytes();
        Self(u16::from_le_bytes([low, high]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partition_is_the_start_of_the_hash() {
        for (hash, partition) in [
            (0, 0),
            ((1 << 48) - 1, 0),
            (1 << 48, 1),
            (0x1234_5678_9ABC_DEF0, 0x1234),
            (u64::MAX, u16::MAX),
        ] {
            assert_eq!(Partition::of(KeyHash(hash)), Partition(partition));
        }
        assert_eq!(Partition::COUNT, usize::from(u16::MAX) + 1);
    }
}
