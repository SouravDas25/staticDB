//! The hash of a key. It decides which shard the key belongs to, and where it is sorted.

use std::hash::Hasher;

use siphasher::sip::SipHasher24;
use siphasher::sip128;

use crate::bytes::{Input, Problem};

/// The hash of a key. Shards are ranges of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct KeyHash(pub u64);

/// Stands for one key. With 128 bits and a secret, no two keys ever have the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyId(pub u128);

/// Hashes keys with the database's own secret, so that nobody can choose keys that
/// all land on one shard.
#[derive(Debug, Clone)]
pub struct KeyHasher {
    secret: [u8; 16],
}

impl KeyHasher {
    pub const fn new(secret: [u8; 16]) -> Self {
        Self { secret }
    }

    pub fn hash(&self, key: &str) -> KeyHash {
        KeyHash(self.hash_text(hashed_part(key)))
    }

    pub fn with_hashes<'a>(&self, key: &'a str) -> HashedKey<'a> {
        let part = hashed_part(key);
        let hash = self.hash_text(part);
        HashedKey {
            key,
            hash: KeyHash(hash),
            whole: if part.len() == key.len() {
                hash
            } else {
                self.hash_text(key)
            },
        }
    }

    /// The id of the whole key.
    pub fn id(&self, key: &str) -> KeyId {
        let hasher = sip128::SipHasher24::new_with_key(&self.secret);
        KeyId(hasher.hash(key.as_bytes()).into())
    }

    fn hash_text(&self, text: &str) -> u64 {
        let mut hasher = SipHasher24::new_with_key(&self.secret);
        hasher.write(text.as_bytes());
        hasher.finish()
    }
}

/// A key and its hashes.
#[derive(Debug, Clone, Copy)]
pub struct HashedKey<'a> {
    pub key: &'a str,
    /// Decides the shard and the place in the sort order. It is the same for all keys of
    /// a group.
    pub hash: KeyHash,
    /// The hash of the whole key, for filters.
    pub whole: u64,
}

/// A point in the sort order: just before this key, or before all keys with this hash if
/// there is no key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bound {
    pub hash: KeyHash,
    pub key: Option<Box<str>>,
}

impl Bound {
    /// Before every key.
    pub const START: Self = Self {
        hash: KeyHash(0),
        key: None,
    };

    /// Whether this key comes after the bound.
    pub fn is_before(&self, hash: KeyHash, key: &str) -> bool {
        (self.hash, self.key.as_deref()) <= (hash, Some(key))
    }
}

/// A key is never empty, so a length of 0 means that there is none.
pub fn write_bound(out: &mut Vec<u8>, bound: &Bound) {
    let key = bound.key.as_deref().unwrap_or_default();
    let length = u16::try_from(key.len()).expect("keys are checked when they are set");
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&bound.hash.0.to_le_bytes());
    out.extend_from_slice(key.as_bytes());
}

/// Reads what [`write_bound`] wrote.
pub fn read_bound(input: &mut Input<'_>) -> Result<Bound, Problem> {
    const SHORT: Problem = "the start of a table is cut off";
    let length = u16::from_le_bytes(input.array().ok_or(SHORT)?);
    let hash = KeyHash(input.u64().ok_or(SHORT)?);
    let key = str::from_utf8(input.take(length.into()).ok_or(SHORT)?);
    let key = key.map_err(|_| "a key is not UTF-8")?;
    Ok(Bound {
        hash,
        key: (!key.is_empty()).then(|| key.into()),
    })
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

    #[test]
    fn bounds_are_between_keys() {
        let bound = |hash, key: Option<&str>| Bound {
            hash: KeyHash(hash),
            key: key.map(Into::into),
        };
        let sorted = [
            Bound::START,
            bound(5, None),
            bound(5, Some("a")),
            bound(5, Some("b")),
            bound(6, None),
        ];
        assert!(sorted.is_sorted());
        for (key, after) in [((4, "z"), 1), ((5, "a"), 3), ((5, "aa"), 3), ((6, "a"), 5)] {
            let is_before = |bound: &&Bound| bound.is_before(KeyHash(key.0), key.1);
            assert_eq!(sorted.iter().take_while(is_before).count(), after);
            assert_eq!(sorted.iter().filter(is_before).count(), after);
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

        let key = hasher.with_hashes("{user1}a");
        assert_eq!(key.hash, hasher.hash("user1"));
        assert_ne!(key.whole, hasher.with_hashes("{user1}b").whole);
        let key = hasher.with_hashes("user1");
        assert_eq!(key.hash, KeyHash(key.whole));

        // The same for the longer version.
        let expected = [
            0xa3, 0x81, 0x7f, 0x04, 0xba, 0x25, 0xa8, 0xe6, 0x6d, 0xf6, 0x72, 0x14, 0xc7, 0x55,
            0x02, 0x93,
        ];
        assert_eq!(hasher.id("").0.to_le_bytes(), expected);
        assert_ne!(hasher.id("{user1}a"), hasher.id("{user1}b"));
    }
}
