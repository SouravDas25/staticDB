//! Where an object is, and the key that the disk gets for it. Only this module knows how that key is
//! put together:
//!
//! | Field | Size |
//! |---|---|
//! | Length of the next field | 2 |
//! | Partition key, or the ID if the collection has no partition keys | |
//! | Number of the collection | 4 |
//! | ID, if there is a partition key | |
//!
//! No two addresses ever give the same bytes, because every part can be read back: the length says
//! where the first field ends, the number always has 4 bytes, and the ID is all that is left. If
//! nothing is left, the collection has no partition keys, because an ID is never empty.
//!
//! A partition key or ID that is a number has 8 bytes, highest first, with the top bit flipped. So the
//! order of the bytes is the order of the numbers.
//!
//! The disk hashes the first field. So all objects with the same partition key are together, in all
//! collections, and an ID without a partition key counts as one.

use crate::collections::{CollectionNo, Entry, KeyType, Kind};
use staticdb_types::{Error, Key, MAX_KEY, key_with_field, split_key};

/// The most bytes that both parts of an address can have together. The length and the number have to
/// fit in the key too.
const LONGEST: usize = MAX_KEY - 2 - 4;

const NO_PARTITION_KEYS: Error = Error::Invalid("this collection has no partition keys, only keys");

/// A partition key or an ID. It needs the type that its collection has for it, see
/// [`Kind`](crate::Kind).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(missing_docs, reason = "the names say it")]
pub enum Part<'a> {
    Text(&'a str),
    Number(i64),
    Bytes(&'a [u8]),
}

/// The same with a copy of the text or bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(missing_docs, reason = "the names say it")]
pub enum OwnedPart {
    Text(String),
    Number(i64),
    Bytes(Vec<u8>),
}

impl From<Part<'_>> for OwnedPart {
    fn from(part: Part<'_>) -> Self {
        match part {
            Part::Text(text) => Self::Text(text.to_owned()),
            Part::Number(number) => Self::Number(number),
            Part::Bytes(bytes) => Self::Bytes(bytes.to_owned()),
        }
    }
}

impl<'a> From<&'a str> for Part<'a> {
    fn from(text: &'a str) -> Self {
        Self::Text(text)
    }
}

impl<'a> From<&'a String> for Part<'a> {
    fn from(text: &'a String) -> Self {
        Self::Text(text)
    }
}

impl From<i64> for Part<'_> {
    fn from(number: i64) -> Self {
        Self::Number(number)
    }
}

impl<'a> From<&'a [u8]> for Part<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Self::Bytes(bytes)
    }
}

impl<'a> From<&'a Vec<u8>> for Part<'a> {
    fn from(bytes: &'a Vec<u8>) -> Self {
        Self::Bytes(bytes)
    }
}

impl<'a, const N: usize> From<&'a [u8; N]> for Part<'a> {
    fn from(bytes: &'a [u8; N]) -> Self {
        Self::Bytes(bytes)
    }
}

impl<'a> Part<'a> {
    /// Its bytes in a key. Those of a number are put into `number`.
    fn bytes<'b>(self, ty: KeyType, number: &'b mut [u8; 8]) -> Result<&'b [u8], Error>
    where
        'a: 'b,
    {
        let bytes = match (self, ty) {
            (Self::Text(text), KeyType::Text) => text.as_bytes(),
            (Self::Number(value), KeyType::Number) => {
                *number = (value ^ i64::MIN).to_be_bytes();
                number
            }
            (Self::Bytes(bytes), KeyType::Bytes) => bytes,
            _ => {
                let problem = "a key or partition key has another type than in this collection";
                return Err(Error::Invalid(problem));
            }
        };
        match bytes.is_empty() {
            true => Err(Error::Invalid("a key or partition key cannot be empty")),
            false => Ok(bytes),
        }
    }

    /// The part of this type that has these bytes in a key. There is none if they do not fit.
    pub(crate) fn read(bytes: &'a [u8], ty: KeyType) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        Some(match ty {
            KeyType::Text => Self::Text(str::from_utf8(bytes).ok()?),
            KeyType::Number => Self::Number(i64::from_be_bytes(bytes.try_into().ok()?) ^ i64::MIN),
            KeyType::Bytes => Self::Bytes(bytes),
        })
    }
}

/// Where an object is in its collection. If the collection has partition keys, it is made from two
/// parts like `("user1", 17)`. Otherwise, it is just the ID. Each part can be text, an `i64` or bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address<'a> {
    pub(crate) partition_key: Option<Part<'a>>,
    pub(crate) id: Part<'a>,
}

impl<'a, I: Into<Part<'a>>> From<I> for Address<'a> {
    fn from(id: I) -> Self {
        Self {
            partition_key: None,
            id: id.into(),
        }
    }
}

impl<'a, P: Into<Part<'a>>, I: Into<Part<'a>>> From<(P, I)> for Address<'a> {
    fn from((partition_key, id): (P, I)) -> Self {
        Self {
            partition_key: Some(partition_key.into()),
            id: id.into(),
        }
    }
}

impl Address<'_> {
    /// The key for the disk. Fails if there can be no such object in this collection.
    pub(crate) fn key_in(self, collection: &Entry) -> Result<Key, Error> {
        let (kind, number) = (&collection.kind, collection.number);
        let id_type = kind.id.ty;
        let [mut first, mut second] = [[0; 8]; 2];
        match (&kind.partition_key, self.partition_key) {
            (None, None) => put_together(self.id.bytes(id_type, &mut first)?, number, &[]),
            (Some(field), Some(partition_key)) => {
                let partition_key = partition_key.bytes(field.ty, &mut first)?;
                put_together(partition_key, number, self.id.bytes(id_type, &mut second)?)
            }
            (None, Some(_)) => Err(NO_PARTITION_KEYS),
            (Some(_), None) => {
                let problem = "this collection needs a partition key and a key";
                Err(Error::Invalid(problem))
            }
        }
    }
}

fn put_together(first: &[u8], number: CollectionNo, id: &[u8]) -> Result<Key, Error> {
    if first.len() + id.len() > LONGEST {
        let problem = "a key can have at most 65,529 bytes, partition key included";
        return Err(Error::TooLarge(problem));
    }
    Ok(key_with_field(first, &[&number.0.to_le_bytes(), id]))
}

/// What the keys of all objects with this partition key begin with, and no others.
pub(crate) fn prefix(partition_key: Part<'_>, collection: &Entry) -> Result<Key, Error> {
    let field = collection.kind.partition_key.as_ref();
    let ty = field.ok_or(NO_PARTITION_KEYS)?.ty;
    put_together(
        partition_key.bytes(ty, &mut [0; 8])?,
        collection.number,
        &[],
    )
}

/// The first field of a key that was made here. It decides on which disk the object is.
pub(crate) fn partition_key(key: &[u8]) -> &[u8] {
    split_key(key).expect("all of them begin with a field").0
}

/// The first field of a key, the number of the collection, and what comes after it.
pub(crate) fn split(key: &[u8]) -> Option<(&[u8], CollectionNo, &[u8])> {
    let (first, rest) = split_key(key)?;
    let (number, id) = rest.split_first_chunk()?;
    Some((first, CollectionNo(u32::from_le_bytes(*number)), id))
}

/// The address of the object with this key. There is none if the key cannot be from a collection of
/// this kind.
pub(crate) fn read_back<'a>(key: &'a [u8], kind: &Kind) -> Option<Address<'a>> {
    let (first, _, id) = split(key)?;
    let (partition_key, id) = match &kind.partition_key {
        Some(field) => (Some(Part::read(first, field.ty)?), id),
        None if id.is_empty() => (None, first),
        None => return None,
    };
    Some(Address {
        partition_key,
        id: Part::read(id, kind.id.ty)?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::collections::testing::{TYPES, all_kinds, kind};
    use staticdb_types::testing::{all_kinds_of_keys, odd_key};
    use staticdb_types::{KeyHasher, check_key};

    const TEXT: KeyType = KeyType::Text;
    const NUMBER: KeyType = KeyType::Number;
    const BYTES: KeyType = KeyType::Bytes;

    fn collection(number: u32, partition_key: Option<KeyType>, id: KeyType) -> Entry {
        Entry::new(CollectionNo(number), kind(partition_key, id), "name")
    }

    /// The address can be read back from its key.
    fn key_of<'a>(address: impl Into<Address<'a>>, collection: &Entry) -> Key {
        let address = address.into();
        let key = address.key_in(collection).unwrap();
        assert_eq!(read_back(&key, &collection.kind), Some(address));
        assert_eq!(split(&key).unwrap().1, collection.number);
        check_key(&key).unwrap();
        assert_eq!(key.capacity(), key.len());
        key
    }

    fn is_invalid<T>(result: &Result<T, Error>) -> bool {
        matches!(result, Err(Error::Invalid(_)))
    }

    #[test]
    fn the_layout_never_changes() {
        let key = key_of("abc", &collection(0x0102_0304, None, TEXT));
        assert_eq!(key, b"\x03\0abc\x04\x03\x02\x01");
        let both = collection(5, Some(TEXT), BYTES);
        let key = key_of(("abc", b"\xFF\0"), &both);
        assert_eq!(key, b"\x03\0abc\x05\0\0\0\xFF\0");
        let long = vec![7; 0x0102];
        assert_eq!(key_of(&long, &collection(1, None, BYTES))[..3], [2, 1, 7]);
        let key = key_of(0x0102, &collection(5, None, NUMBER));
        assert_eq!(key, b"\x08\0\x80\0\0\0\0\0\x01\x02\x05\0\0\0");
        let key = key_of((-1, 1), &collection(5, Some(NUMBER), NUMBER));
        let expected = b"\x08\0\x7F\xFF\xFF\xFF\xFF\xFF\xFF\xFF\x05\0\0\0\x80\0\0\0\0\0\0\x01";
        assert_eq!(key, expected);
    }

    #[test]
    fn an_address_can_be_written_in_many_ways() {
        let (user, order) = (String::from("user1"), Vec::from("order"));
        let one = |id| Address {
            partition_key: None,
            id,
        };
        let both = |partition_key, id| Address {
            partition_key: Some(partition_key),
            id,
        };
        let (text, bytes) = (Part::Text("user1"), Part::Bytes(b"order"));
        for (address, expected) in [
            (Address::from("user1"), one(text)),
            ((&user).into(), one(text)),
            (17.into(), one(Part::Number(17))),
            (b"order".into(), one(bytes)),
            ((&order).into(), one(bytes)),
            ((&order[..]).into(), one(bytes)),
            (text.into(), one(text)),
            (("user1", b"order").into(), both(text, bytes)),
            ((&user, &order).into(), both(text, bytes)),
            ((text, &order[..]).into(), both(text, bytes)),
            ((&order, &user).into(), both(bytes, text)),
            ((-1, i64::MAX).into(), both((-1).into(), i64::MAX.into())),
        ] {
            assert_eq!(address, expected);
        }
        let owned = [text, bytes, Part::Number(-5)].map(OwnedPart::from);
        let expected = [
            OwnedPart::Text(user),
            OwnedPart::Bytes(order),
            OwnedPart::Number(-5),
        ];
        assert_eq!(owned, expected);
    }

    /// The disk sorts bytes. That has to be the order of the numbers.
    #[test]
    fn numbers_are_in_order() {
        let mut numbers = vec![i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX, 0];
        for power in 0..63 {
            let number = 1_i64 << power;
            numbers.extend([number - 1, number, number + 1, -number, 1 - number]);
        }
        numbers.sort_unstable();
        numbers.dedup();
        let (plain, both) = (
            collection(1, None, NUMBER),
            collection(2, Some(NUMBER), NUMBER),
        );
        let keys_of = |make: &dyn Fn(i64) -> Key| {
            let keys: Vec<_> = numbers.iter().map(|number| make(*number)).collect();
            assert!(keys.is_sorted_by(|a, b| a < b));
        };
        keys_of(&|number| key_of(number, &plain));
        keys_of(&|number| key_of((7, number), &both));
        keys_of(&|number| key_of((number, 7), &both));
    }

    /// Each part needs the type of its field, whatever the bytes are.
    #[test]
    fn every_part_needs_its_type() {
        // All of these have the same bytes.
        let number = i64::from_be_bytes(*b"12345678") ^ i64::MIN;
        let parts = [
            Part::Text("12345678"),
            Part::Number(number),
            Part::Bytes(b"12345678"),
        ];
        let parts = || TYPES.into_iter().zip(parts);
        for kind in all_kinds() {
            let entry = Entry::new(CollectionNo(1), kind.clone(), "name");
            let partition_type = kind.partition_key.as_ref().map(|field| field.ty);
            for (ty, id) in parts() {
                let is_good = partition_type.is_none() && ty == kind.id.ty;
                let key = Address::from(id).key_in(&entry);
                assert_eq!(is_invalid(&key), !is_good, "{id:?} {kind:?}");
                for (first, partition_key) in parts() {
                    let has_type = partition_type == Some(first);
                    let key = Address::from((partition_key, id)).key_in(&entry);
                    let is_good = has_type && ty == kind.id.ty;
                    assert_eq!(is_invalid(&key), !is_good, "{first:?} {ty:?} {kind:?}");
                    assert_eq!(is_invalid(&prefix(partition_key, &entry)), !has_type);
                }
            }
        }
    }

    #[test]
    fn both_parts_are_checked() {
        let plain = collection(1, None, BYTES);
        let both = collection(2, Some(BYTES), BYTES);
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
            let address = match &second {
                Some(second) => Address::from((&first, second)),
                None => (&first).into(),
            };
            match is_good {
                Some(true) => {
                    let length = key_of(address, collection).len();
                    assert_eq!(length, 6 + parts.0 + parts.1.unwrap_or(0));
                }
                Some(false) => assert!(is_invalid(&address.key_in(collection)), "{parts:?}"),
                None => {
                    let key = address.key_in(collection);
                    assert!(matches!(key, Err(Error::TooLarge(_))), "{parts:?}");
                }
            }
        }
        // Empty text is refused too.
        for address in [("", "a").into(), ("a", "").into(), Address::from("")] {
            let text = collection(3, address.partition_key.map(|_| TEXT), TEXT);
            assert!(is_invalid(&address.key_in(&text)));
        }
        for (length, is_good) in [(1, true), (65_529, true), (65_530, false), (70_000, false)] {
            let prefix = prefix((&bytes(length)).into(), &both);
            match is_good {
                true => check_key(&prefix.unwrap()).unwrap(),
                false => assert!(matches!(prefix, Err(Error::TooLarge(_)))),
            }
        }
        assert!(is_invalid(&prefix(b"".into(), &both)));
    }

    /// Addresses that look alike are the dangerous ones: parts that are divided in another place, that
    /// look like a length or a number, or that are the same in several collections.
    #[test]
    fn no_two_addresses_have_the_same_key() {
        let collections = [
            collection(1, None, BYTES),
            collection(2, Some(BYTES), BYTES),
            collection(256, None, TEXT),
            collection(257, None, NUMBER),
            collection(0x6262_6262, Some(BYTES), TEXT),
            collection(0x6262_6263, Some(TEXT), NUMBER),
            collection(0x6262_6264, Some(NUMBER), BYTES),
            collection(u32::MAX, Some(BYTES), BYTES),
        ];
        let mut parts: Vec<_> = (0..60).map(odd_key).collect();
        for part in [
            "a", "ab", "abc", "bc", "c", "b", "bbbb", "bbbbb", "bbbbbbbb",
        ] {
            parts.push(part.into());
        }
        for number in [1_u32, 2, 256] {
            parts.push(number.to_le_bytes().into());
            parts.push([&b"a"[..], &number.to_le_bytes()].concat());
            parts.push([&number.to_le_bytes()[..], b"a"].concat());
            parts.push(u64::from(number).to_le_bytes().into());
        }
        parts.sort();
        parts.dedup();
        let of_type = |ty| -> Vec<Part<'_>> {
            let parts = parts.iter();
            parts.filter_map(|bytes| Part::read(bytes, ty)).collect()
        };
        let (mut keys, mut count) = (HashSet::new(), 0);
        for collection in &collections {
            let kind = &collection.kind;
            let ids = of_type(kind.id.ty);
            let Some(field) = &kind.partition_key else {
                for id in &ids {
                    assert!(keys.insert(key_of(*id, collection)), "{id:?}");
                }
                count += ids.len();
                continue;
            };
            for first in of_type(field.ty) {
                for id in &ids {
                    let key = key_of((first, *id), collection);
                    assert!(keys.insert(key), "{first:?} {id:?}");
                    count += 1;
                }
            }
        }
        assert!(count > 10_000 && keys.len() == count);
        // Lists take whatever begins like this.
        let prefixes = collections.iter().filter_map(|collection| {
            let ty = collection.kind.partition_key.as_ref()?.ty;
            let first = of_type(ty)[1];
            Some((collection, first, prefix(first, collection).unwrap()))
        });
        for (collection, first, prefix) in prefixes {
            let found = keys.iter().filter(|key| key.starts_with(&prefix));
            let mut found_count = 0;
            for key in found {
                let address = read_back(key, &collection.kind).unwrap();
                assert_eq!(address.partition_key, Some(first));
                assert_eq!(split(key).unwrap().1, collection.number);
                found_count += 1;
            }
            assert_eq!(found_count, of_type(collection.kind.id.ty).len());
        }
    }

    /// A list has to notice a key that nobody can have saved.
    #[test]
    fn keys_of_another_kind_cannot_be_read() {
        for (first, id, partition_type, id_type, is_good) in [
            (&b"a"[..], &b"b"[..], Some(TEXT), TEXT, true),
            (b"\xFF", b"b", Some(TEXT), TEXT, false),
            (b"a", b"\xFF", Some(TEXT), TEXT, false),
            (b"\xFF", b"\xFF", Some(BYTES), BYTES, true),
            // The ID is missing, or there should be none.
            (b"a", b"", Some(TEXT), TEXT, false),
            (b"a", b"", Some(BYTES), BYTES, false),
            (b"a", b"b", None, BYTES, false),
            (b"a", b"", None, BYTES, true),
            (b"\xFF", b"", None, TEXT, false),
            // Numbers have eight bytes.
            (b"12345678", b"12345678", Some(NUMBER), NUMBER, true),
            (b"1234567", b"12345678", Some(NUMBER), NUMBER, false),
            (b"12345678", b"1234567", Some(NUMBER), NUMBER, false),
            (b"12345678", b"123456789", Some(NUMBER), NUMBER, false),
            (b"12345678", b"", Some(NUMBER), NUMBER, false),
            (b"123456789", b"", None, NUMBER, false),
        ] {
            let key = key_with_field(first, &[&[5, 0, 0, 0], id]);
            assert_eq!(split(&key), Some((first, CollectionNo(5), id)));
            let address = read_back(&key, &kind(partition_type, id_type));
            assert_eq!(address.is_some(), is_good, "{first:?} {id:?}");
        }
        for bad in [
            &b""[..],
            b"\x03",
            b"\x03\0ab",
            b"\x01\0a\x05\0\0",
            b"\0\0\x05\0\0\0",
        ] {
            assert_eq!(split(bad), None);
            assert_eq!(read_back(bad, &kind(None, BYTES)), None);
        }
    }

    /// The same partition key means the same place, in all collections and for plain IDs too.
    #[test]
    fn a_partition_key_is_together_everywhere() {
        let hasher = KeyHasher::new([3; 16]);
        for first in all_kinds_of_keys().iter().filter(|key| key.len() < 60_000) {
            let expected = hasher.hash_field(first);
            for (ty, part) in TYPES.map(|ty| (ty, Part::read(first, ty))) {
                let Some(part) = part else {
                    assert!(ty != BYTES);
                    continue;
                };
                for key in [
                    key_of(part, &collection(7, None, ty)),
                    key_of((part, b"x"), &collection(8, Some(ty), BYTES)),
                    key_of((part, 5), &collection(9, Some(ty), NUMBER)),
                    prefix(part, &collection(8, Some(ty), BYTES)).unwrap(),
                ] {
                    assert_eq!(partition_key(&key), first);
                    assert_eq!(hasher.hash(&key), expected);
                }
            }
        }
    }
}
