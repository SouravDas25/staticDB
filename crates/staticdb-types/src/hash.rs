//! What is hashed in a key. The hash decides which partition the key belongs to, and where it is
//! sorted.

use std::hash::Hasher;

use siphasher::sip::SipHasher24;
use siphasher::sip128;

use crate::bytes::{Input, Problem};
use crate::object::Key;

/// The hash of a key. Partitions are ranges of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct KeyHash(pub u64);

/// Stands for one key. With 128 bits and a secret, no two keys ever have the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyId(pub u128);

/// Hashes keys with the database's own secret, so that nobody can choose keys that
/// all land in one partition.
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

    /// The hash of every key that starts with this field, which is not empty.
    pub fn hash_field(&self, field: &[u8]) -> KeyHash {
        KeyHash(self.hash_bytes(field))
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
    /// Decides the partition and the place in the sort order. It is the same for all keys of
    /// a group, which are those with the same first field.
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

/// Makes a key that starts with this field, which can have 1 to 65,535 bytes. Everything else comes
/// after it. Only the field is hashed, so all keys that start with it are together.
///
/// In front is the length of the field, in 2 bytes. Nobody else has to know that: [`split_key`]
/// takes the key apart again.
pub fn key_with_field(field: &[u8], rest: &[&[u8]]) -> Key {
    let length = u16::try_from(field.len()).expect("whoever makes a key checks its length");
    let length = length.to_le_bytes();
    let rest_length: usize = rest.iter().map(|part| part.len()).sum();
    let mut key = Key::with_capacity(length.len() + field.len() + rest_length);
    key.extend_from_slice(&length);
    key.extend_from_slice(field);
    for part in rest {
        key.extend_from_slice(part);
    }
    key
}

/// The first field of a key and what comes after it. A key does not have to start with a field. If
/// the length is 0 or does not fit, this gives `None`.
pub fn split_key(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = key.split_first_chunk()?;
    let parts = rest.split_at_checked(u16::from_le_bytes(*length).into())?;
    (!parts.0.is_empty()).then_some(parts)
}

/// The part of a key that is hashed: its first field, or the whole key if it has none. There is an
/// answer for any bytes, because keys also come from damaged files.
fn hashed_part(key: &[u8]) -> &[u8] {
    split_key(key).map_or(key, |(field, _)| field)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::MAX_KEY;
    use crate::testing::{ODD_GROUP, all_kinds_of_keys, in_group, odd_key};

    #[test]
    fn the_first_field_is_hashed() {
        for (key, part) in [
            (&b"\x05\0user1profile"[..], &b"user1"[..]),
            (b"\x05\0user1", b"user1"),
            // The length does not fit, is 0, or is cut off.
            (b"\x05\0user", b"\x05\0user"),
            (b"\0\0user1", b"\0\0user1"),
            (b"\x05\x01user1", b"\x05\x01user1"),
            (b"user1", b"user1"),
            (b"\x01\0", b"\x01\0"),
            (b"\x01", b"\x01"),
            (b"", b""),
            // The field does not have to be text.
            (b"\x02\0\0\xFF\xC3", b"\0\xFF"),
            (b"\x01\0\0", b"\0"),
        ] {
            assert_eq!(hashed_part(key), part, "{}", key.escape_ascii());
        }
    }

    /// Any field can be followed by anything. It always comes back, and only the field is hashed.
    #[test]
    fn a_key_is_made_and_taken_apart() {
        let hasher = KeyHasher::new([7; 16]);
        let long = [MAX_KEY - 3, MAX_KEY - 2].map(|length| vec![0xFE; length]);
        let fields = (0..300).map(odd_key).chain(long);
        for field in fields.chain([ODD_GROUP.to_vec()]) {
            for rest in [&b""[..], b"\0", b"a", b"\x01\0a"] {
                let key = key_with_field(&field, &[rest]);
                assert_eq!(key.len(), 2 + field.len() + rest.len());
                assert_eq!(key.capacity(), key.len());
                assert_eq!(split_key(&key), Some((&field[..], rest)));
                assert_eq!(hasher.hash(&key), hasher.hash_field(&field));
                let hashed = hasher.with_hashes(&key);
                assert_eq!(hashed.hash, hasher.hash_field(&field));
                assert_ne!(hashed.whole, hashed.hash.0);
                assert_eq!(key_with_field(&field, &[&rest[..0], rest, b""]), key);
            }
        }
    }

    /// Damaged bytes can say anything. Cutting a key off anywhere gives an answer too.
    #[test]
    fn there_is_a_hash_for_any_bytes() {
        let key = in_group(ODD_GROUP, b"abc");
        for cut in 0..=key.len() {
            let part = hashed_part(&key[..cut]);
            let is_complete = cut >= 2 + ODD_GROUP.len();
            assert_eq!(part, if is_complete { ODD_GROUP } else { &key[..cut] });
        }
        for length in 0..=u16::MAX {
            let bytes = [&length.to_le_bytes()[..], &[7; 300]].concat();
            let part = hashed_part(&bytes);
            let expected = match length {
                1..=300 => usize::from(length),
                _ => bytes.len(),
            };
            assert_eq!(part.len(), expected);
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
                key,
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

        let keys = [b"a", b"b"].map(|rest| in_group("user1", rest));
        let key = hasher.with_hashes(&keys[0]);
        assert_eq!(key.hash, hasher.hash(b"user1"));
        assert_ne!(key.whole, hasher.with_hashes(&keys[1]).whole);
        let key = hasher.with_hashes(b"user1");
        assert_eq!(key.hash, KeyHash(key.whole));

        // The same for the longer version.
        let expected = [
            0xa3, 0x81, 0x7f, 0x04, 0xba, 0x25, 0xa8, 0xe6, 0x6d, 0xf6, 0x72, 0x14, 0xc7, 0x55,
            0x02, 0x93,
        ];
        assert_eq!(hasher.id(b"").0.to_le_bytes(), expected);
        assert_ne!(hasher.id(&keys[0]), hasher.id(&keys[1]));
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
