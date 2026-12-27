//! Which shard a key belongs to.
//!
//! For now there is one shard that holds every key. The hash is already used to
//! sort keys, because its value is part of the format.

use std::hash::Hasher;

use siphasher::sip::SipHasher24;

/// The number of a shard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShardId(pub u64);

/// The only shard, until a store can hold several.
pub(crate) const ONLY_SHARD: ShardId = ShardId(1);

/// The hash of a key. Shards are ranges of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct KeyHash(pub u64);

/// Hashes keys with the database's own secret, so that nobody can choose keys that
/// all land on one shard.
#[derive(Debug, Clone)]
pub(crate) struct KeyHasher {
    secret: [u8; 16],
}

impl KeyHasher {
    pub const fn new(secret: [u8; 16]) -> Self {
        Self { secret }
    }

    pub fn hash(&self, key: &str) -> KeyHash {
        let mut hasher = SipHasher24::new_with_key(&self.secret);
        hasher.write(hashed_part(key).as_bytes());
        KeyHash(hasher.finish())
    }
}

/// The part of a key that decides its shard: the text in the first pair of braces,
/// or the whole key if there is none or it is empty.
fn hashed_part(key: &str) -> &str {
    key.split_once('{')
        .and_then(|(_, rest)| rest.split_once('}'))
        .map(|(group, _)| group)
        .filter(|group| !group.is_empty())
        .unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn braces_pick_the_group() {
        for (key, part) in [
            ("user1", "user1"),
            ("{user1}profile", "user1"),
            ("a{user1}b{user2}", "user1"),
            ("{}user1", "{}user1"),
            ("{user1", "{user1"),
            ("}{user1}", "user1"),
            ("}user1{", "}user1{"),
            ("{{user1}}", "{user1"),
        ] {
            assert_eq!(hashed_part(key), part, "{key}");
        }
    }

    /// The hash is part of the format, so it must never change. The expected values
    /// come from the official SipHash-2-4 test vectors.
    #[test]
    fn the_hash_is_siphash_2_4() {
        let secret = std::array::from_fn(|i| u8::try_from(i).unwrap());
        let hasher = KeyHasher::new(secret);
        let input: String = (0..15_u8).map(char::from).collect();
        assert_eq!(hasher.hash(&input), KeyHash(0xa129_ca61_49be_45e5));
        assert_eq!(hasher.hash(""), KeyHash(0x726f_db47_dd0e_0e31));
    }
}
