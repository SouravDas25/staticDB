//! The hash of a key. It decides which shard the key belongs to, and where it is sorted.

use std::hash::Hasher;

use siphasher::sip::SipHasher24;
use siphasher::sip128;

use crate::bytes::{Input, Problem};
use crate::object::Key;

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

    pub fn hash(&self, key: &[u8]) -> KeyHash {
        KeyHash(self.hash_bytes(hashed_part(key)))
    }

    pub fn with_hashes<'a>(&self, key: &'a [u8]) -> HashedKey<'a> {
        let part = hashed_part(key);
        let hash = self.hash_bytes(part);
        HashedKey {
            key,
            hash: KeyHash(hash),
            whole: if part.len() == key.len() {
                hash
            } else {
                self.hash_bytes(key)
            },
        }
    }

    /// The id of the whole key.
    pub fn id(&self, key: &[u8]) -> KeyId {
        let hasher = sip128::SipHasher24::new_with_key(&self.secret);
        KeyId(hasher.hash(key).into())
    }

    fn hash_bytes(&self, bytes: &[u8]) -> u64 {
        let mut hasher = SipHasher24::new_with_key(&self.secret);
        hasher.write(bytes);
        hasher.finish()
    }
}

/// A key and its hashes.
#[derive(Debug, Clone, Copy)]
pub struct HashedKey<'a> {
    pub key: &'a [u8],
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
    pub key: Option<Key>,
}

impl Bound {
    /// Before every key.
    pub const START: Self = Self {
        hash: KeyHash(0),
        key: None,
    };

    /// Whether this key comes after the bound.
    pub fn is_before(&self, hash: KeyHash, key: &[u8]) -> bool {
        (self.hash, self.key.as_deref()) <= (hash, Some(key))
    }
}

/// A key is never empty, so a length of 0 means that there is none.
pub fn write_bound(out: &mut Vec<u8>, bound: &Bound) {
    let key = bound.key.as_deref().unwrap_or_default();
    let length = u16::try_from(key.len()).expect("keys are checked when they are set");
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&bound.hash.0.to_le_bytes());
    out.extend_from_slice(key);
}

/// Reads what [`write_bound`] wrote.
pub fn read_bound(input: &mut Input<'_>) -> Result<Bound, Problem> {
    const SHORT: Problem = "the start of a table is cut off";
    let length = u16::from_le_bytes(input.array().ok_or(SHORT)?);
    let hash = KeyHash(input.u64().ok_or(SHORT)?);
    let key = input.take(length.into()).ok_or(SHORT)?;
    Ok(Bound {
        hash,
        key: (!key.is_empty()).then(|| key.into()),
    })
}

/// The part of a key that decides its shard: the bytes in the first pair of braces,
/// or the whole key if there is none or it is empty.
fn hashed_part(key: &[u8]) -> &[u8] {
    let find = |bytes: &[u8], brace| bytes.iter().position(|&byte| byte == brace);
    let after = find(key, b'{').map(|open| &key[open + 1..]);
    after
        .and_then(|after| Some(&after[..find(after, b'}')?]))
        .filter(|group| !group.is_empty())
        .unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::all_kinds_of_keys;

    #[test]
    fn braces_pick_the_group() {
        for (key, part) in [
            (&b"user1"[..], &b"user1"[..]),
            (b"{user1}profile", b"user1"),
            (b"a{user1}b{user2}", b"user1"),
            (b"{}user1", b"{}user1"),
            (b"{user1", b"{user1"),
            (b"}{user1}", b"user1"),
            (b"}user1{", b"}user1{"),
            (b"{{user1}}", b"{user1"),
            // They do not have to be text.
            (b"\xFF{\0\xFF}\xC3", b"\0\xFF"),
            (b"{\0}", b"\0"),
            (b"\xFF{}\0", b"\xFF{}\0"),
            (b"\xC3{\xFF", b"\xC3{\xFF"),
            (b"", b""),
        ] {
            assert_eq!(hashed_part(key), part, "{}", key.escape_ascii());
        }
    }

    #[test]
    fn bounds_are_between_keys() {
        let bound = |hash, key: Option<&[u8]>| Bound {
            hash: KeyHash(hash),
            key: key.map(Into::into),
        };
        let sorted = [
            Bound::START,
            bound(5, None),
            bound(5, Some(b"a")),
            bound(5, Some(b"b")),
            bound(5, Some(b"\xFF")),
            bound(6, None),
        ];
        assert!(sorted.is_sorted());
        for (key, after) in [
            ((4, &b"z"[..]), 1),
            ((5, b"\0"), 2),
            ((5, b"a"), 3),
            ((5, b"a\0"), 3),
            ((5, b"aa"), 3),
            ((5, b"\xFE\xFF"), 4),
            ((5, b"\xFF\0"), 5),
            ((6, b"a"), 6),
        ] {
            let is_before = |bound: &&Bound| bound.is_before(KeyHash(key.0), key.1);
            assert_eq!(sorted.iter().take_while(is_before).count(), after);
            assert_eq!(sorted.iter().filter(is_before).count(), after);
        }
    }

    #[test]
    fn bounds_come_back_with_any_key() {
        let keys = all_kinds_of_keys().into_iter().map(Some);
        for key in keys.chain([None]) {
            let bound = Bound {
                hash: KeyHash(u64::MAX - 5),
                key: key.map(Into::into),
            };
            let mut out = Vec::new();
            write_bound(&mut out, &bound);
            for cut in [0, 1, 9, out.len() - 1] {
                assert!(read_bound(&mut Input(&out[..cut])).is_err());
            }
            out.push(7);
            let mut input = Input(&out);
            assert_eq!(read_bound(&mut input), Ok(bound));
            assert_eq!(input.0, [7]);
        }
    }

    /// The hash is part of the format, so it must never change. The expected values
    /// come from the official SipHash-2-4 test vectors.
    #[test]
    fn the_hash_is_siphash_2_4() {
        let secret = std::array::from_fn(|i| u8::try_from(i).unwrap());
        let hasher = KeyHasher::new(secret);
        let input: Vec<u8> = (0..15).collect();
        assert_eq!(hasher.hash(&input), KeyHash(0xa129_ca61_49be_45e5));
        assert_eq!(hasher.hash(b""), KeyHash(0x726f_db47_dd0e_0e31));

        let key = hasher.with_hashes(b"{user1}a");
        assert_eq!(key.hash, hasher.hash(b"user1"));
        assert_ne!(key.whole, hasher.with_hashes(b"{user1}b").whole);
        let key = hasher.with_hashes(b"user1");
        assert_eq!(key.hash, KeyHash(key.whole));

        // The same for the longer version.
        let expected = [
            0xa3, 0x81, 0x7f, 0x04, 0xba, 0x25, 0xa8, 0xe6, 0x6d, 0xf6, 0x72, 0x14, 0xc7, 0x55,
            0x02, 0x93,
        ];
        assert_eq!(hasher.id(b"").0.to_le_bytes(), expected);
        assert_ne!(hasher.id(b"{user1}a"), hasher.id(b"{user1}b"));
    }

    /// Keys that are not text are hashed as they are, so no two of them are ever mixed up.
    #[test]
    fn every_key_has_an_id_of_its_own() {
        let hasher = KeyHasher::new([7; 16]);
        let mut ids: Vec<_> = all_kinds_of_keys()
            .iter()
            .map(|key| hasher.id(key).0)
            .collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count);
    }
}
