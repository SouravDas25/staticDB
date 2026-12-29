//! Where an object is, and the key that the disk gets for it. Only this module knows how that key is
//! put together:
//!
//! | Field | Size |
//! |---|---|
//! | Length of the next field | 2 |
//! | Partition key, or the key itself if the collection has no partition keys | |
//! | Number of the collection | 4 |
//! | Key, if there is a partition key | |
//!
//! No two addresses ever give the same bytes, because every part can be read back: the length says
//! where the first field ends, the number always has 4 bytes, and the key is all that is left. If
//! nothing is left, the collection has no partition keys, because a key is never empty.
//!
//! The disk hashes the first field. So all objects with the same partition key are together, in all
//! collections, and a plain key counts as its own partition key.

use crate::collections::{Entry, Keys};
use staticdb_types::{Error, Key, MAX_KEY, key_with_field};

/// The most bytes that both parts of an address can have together. The length and the number have to
/// fit in the key too.
const LONGEST: usize = MAX_KEY - 2 - 4;

/// Where an object is in its collection. If the collection has partition keys, it is made from two
/// parts like `("user1", "order-17")`. Otherwise, it is just the key. Each part can be text or any
/// other bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address<'a> {
    /// The partition key, or the key if there is only one part.
    first: &'a [u8],
    /// The key, if there is a partition key.
    second: Option<&'a [u8]>,
}

impl<'a, K: AsRef<[u8]> + ?Sized> From<&'a K> for Address<'a> {
    fn from(key: &'a K) -> Self {
        Self {
            first: key.as_ref(),
            second: None,
        }
    }
}

impl<'a, P, K> From<(&'a P, &'a K)> for Address<'a>
where
    P: AsRef<[u8]> + ?Sized,
    K: AsRef<[u8]> + ?Sized,
{
    fn from((partition_key, key): (&'a P, &'a K)) -> Self {
        Self {
            first: partition_key.as_ref(),
            second: Some(key.as_ref()),
        }
    }
}

impl<'a> Address<'a> {
    /// Decides on which disk the object is.
    pub(crate) const fn partition_key(self) -> &'a [u8] {
        self.first
    }

    /// The key for the disk. Fails if there can be no such object in this collection.
    pub(crate) fn key_in(self, collection: &Entry) -> Result<Key, Error> {
        let key = match (collection.keys, self.second) {
            (Keys::Plain, None) => &[],
            (Keys::WithPartition, Some(key)) => key,
            (Keys::Plain, Some(_)) => {
                let problem = "this collection has no partition keys, only keys";
                return Err(Error::Invalid(problem));
            }
            (Keys::WithPartition, None) => {
                let problem = "this collection needs a partition key and a key";
                return Err(Error::Invalid(problem));
            }
        };
        if self.first.is_empty() || self.second.is_some_and(<[u8]>::is_empty) {
            let problem = "a key or partition key cannot be empty";
            return Err(Error::Invalid(problem));
        }
        if self.first.len() + key.len() > LONGEST {
            let problem = "a key can have at most 65,529 bytes, partition key included";
            return Err(Error::TooLarge(problem));
        }
        let number = collection.number.0.to_le_bytes();
        Ok(key_with_field(self.first, &[&number, key]))
    }
}

/// What the key of an object on a disk says: the collection and the two parts of the address.
#[cfg(test)]
pub(crate) fn read_back(key: &[u8]) -> Option<(crate::collections::CollectionNo, Address<'_>)> {
    let (first, rest) = staticdb_types::split_key(key)?;
    let (number, key) = rest.split_first_chunk()?;
    let address = Address {
        first,
        second: (!key.is_empty()).then_some(key),
    };
    let number = crate::collections::CollectionNo(u32::from_le_bytes(*number));
    Some((number, address))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::collections::CollectionNo;
    use staticdb_types::testing::{all_kinds_of_keys, odd_key};
    use staticdb_types::{KeyHasher, check_key};

    fn collection(number: u32, keys: Keys) -> Entry {
        Entry {
            number: CollectionNo(number),
            keys,
            name: "name".into(),
        }
    }

    #[test]
    fn the_layout_never_changes() {
        let plain = collection(0x0102_0304, Keys::Plain);
        let both = collection(5, Keys::WithPartition);
        let key = Address::from("abc").key_in(&plain).unwrap();
        assert_eq!(key, b"\x03\0abc\x04\x03\x02\x01");
        let key = Address::from(("abc", b"\xFF\0")).key_in(&both).unwrap();
        assert_eq!(key, b"\x03\0abc\x05\0\0\0\xFF\0");
        let long = vec![7; 0x0102];
        let key = Address::from(&long).key_in(&plain).unwrap();
        assert_eq!(key[..3], [2, 1, 7]);
    }

    /// Text, bytes, owned or not: they all mean the same address.
    #[test]
    fn an_address_can_be_written_in_many_ways() {
        let (user, order) = (String::from("user1"), Vec::from("order"));
        let expected = Address {
            first: b"user1",
            second: Some(b"order"),
        };
        for address in [
            Address::from(("user1", "order")),
            (&user, &order).into(),
            (b"user1", "order").into(),
            (&b"user1"[..], &*order).into(),
        ] {
            assert_eq!(address, expected);
        }
        for address in [Address::from("user1"), (&user).into(), b"user1".into()] {
            assert_eq!((address.first, address.second), (&b"user1"[..], None));
        }
    }

    #[test]
    fn both_parts_are_checked() {
        let plain = collection(1, Keys::Plain);
        let both = collection(2, Keys::WithPartition);
        let bytes = |count: usize| vec![0xFF; count];
        for (parts, collection, is_good) in [
            // One part each at its limits.
            ((1, None), &plain, Some(true)),
            ((65_529, None), &plain, Some(true)),
            ((65_530, None), &plain, None),
            ((65_536, None), &plain, None),
            ((0, None), &plain, Some(false)),
            // Two parts, alone and together.
            ((1, Some(1)), &both, Some(true)),
            ((1, Some(65_528)), &both, Some(true)),
            ((65_528, Some(1)), &both, Some(true)),
            ((30_000, Some(35_529)), &both, Some(true)),
            ((30_000, Some(35_530)), &both, None),
            ((1, Some(65_529)), &both, None),
            ((65_529, Some(1)), &both, None),
            ((70_000, Some(70_000)), &both, None),
            ((0, Some(1)), &both, Some(false)),
            ((1, Some(0)), &both, Some(false)),
            ((0, Some(0)), &both, Some(false)),
            // The wrong number of parts.
            ((1, Some(1)), &plain, Some(false)),
            ((1, Some(0)), &plain, Some(false)),
            ((1, None), &both, Some(false)),
        ] {
            let (first, second) = (bytes(parts.0), parts.1.map(bytes));
            let address = Address {
                first: &first,
                second: second.as_deref(),
            };
            let key = address.key_in(collection);
            match is_good {
                Some(true) => {
                    let key = key.unwrap();
                    assert_eq!(key.len(), 6 + parts.0 + parts.1.unwrap_or(0));
                    assert_eq!(key.capacity(), key.len());
                    check_key(&key).unwrap();
                }
                Some(false) => assert!(matches!(key, Err(Error::Invalid(_))), "{parts:?}"),
                None => assert!(matches!(key, Err(Error::TooLarge(_))), "{parts:?}"),
            }
        }
    }

    /// Addresses that look alike are the dangerous ones: parts that are divided in another place, that
    /// look like a length or a number, or that are the same in several collections.
    #[test]
    fn no_two_addresses_have_the_same_key() {
        let collections = [
            collection(1, Keys::Plain),
            collection(2, Keys::WithPartition),
            collection(256, Keys::Plain),
            collection(0x6262_6262, Keys::WithPartition),
            collection(u32::MAX, Keys::WithPartition),
        ];
        let mut parts: Vec<_> = (0..60).map(odd_key).collect();
        for part in ["a", "ab", "abc", "bc", "c", "b", "bbbb", "bbbbb"] {
            parts.push(part.into());
        }
        for number in [1_u32, 2, 256] {
            parts.push(number.to_le_bytes().into());
            parts.push([&b"a"[..], &number.to_le_bytes()].concat());
            parts.push([&number.to_le_bytes()[..], b"a"].concat());
        }
        parts.sort();
        parts.dedup();
        let (mut keys, mut count) = (HashSet::new(), 0);
        for collection in &collections {
            for first in &parts {
                let seconds: Vec<_> = match collection.keys {
                    Keys::Plain => vec![None],
                    Keys::WithPartition => parts.iter().map(|part| Some(&**part)).collect(),
                };
                for second in seconds {
                    let address = Address { first, second };
                    let key = address.key_in(collection).unwrap();
                    assert_eq!(read_back(&key), Some((collection.number, address)));
                    assert!(keys.insert(key), "{address:?}");
                    count += 1;
                }
            }
        }
        assert!(count > 10_000 && keys.len() == count);
    }

    /// The same partition key means the same place, in all collections and for plain keys too.
    #[test]
    fn a_partition_key_is_together_everywhere() {
        let hasher = KeyHasher::new([3; 16]);
        let plain = collection(7, Keys::Plain);
        let both = [8, 9].map(|number| collection(number, Keys::WithPartition));
        for first in all_kinds_of_keys().iter().filter(|key| key.len() < 60_000) {
            let expected = hasher.hash_field(first);
            let key = Address::from(first).key_in(&plain).unwrap();
            assert_eq!(hasher.hash(&key), expected);
            for (collection, second) in both.iter().zip([&b"x"[..], b"\0"]) {
                let address = Address::from((first, second));
                assert_eq!(address.partition_key(), first);
                let key = address.key_in(collection).unwrap();
                assert_eq!(hasher.hash(&key), expected);
            }
        }
    }
}
