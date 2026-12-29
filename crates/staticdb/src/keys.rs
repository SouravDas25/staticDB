//! What the keys of a collection are made of, and where an object is.

use staticdb_store::{Holds, KeyField, KeyType, Kind, Part};

/// What the keys of a collection are made of. That never changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keys {
    /// Just a key. It alone decides on which SSD the object is.
    Plain,
    /// A partition key and a key. All objects of a collection with the same partition key are on
    /// the same SSD, and a key only has to be unique among them.
    WithPartition,
}

impl Keys {
    /// What the store has to know. Programs can open structs as files and the other way round, so both
    /// are the same there.
    pub(crate) fn kind(self) -> Kind {
        let field = |name: &str| KeyField {
            name: name.into(),
            ty: KeyType::Bytes,
        };
        Kind {
            holds: Holds::Objects,
            partition_key: (self == Self::WithPartition).then(|| field("partition_key")),
            id: field("key"),
        }
    }

    pub(crate) const fn of(collection: &staticdb_store::Collection) -> Self {
        match collection.kind().partition_key {
            Some(_) => Self::WithPartition,
            None => Self::Plain,
        }
    }
}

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

impl<'a> From<Address<'a>> for staticdb_store::Address<'a> {
    fn from(Address { first, second }: Address<'a>) -> Self {
        match second {
            Some(second) => (first, second).into(),
            None => Part::Bytes(first).into(),
        }
    }
}
