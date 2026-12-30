//! Structs that can be saved, and their bytes.

use serde::Serialize;
use serde::de::DeserializeOwned;
use staticdb_store::{Address, Error, Holds, KeyType, Kind, Part};

use crate::key::KeyName;

/// A struct that can be saved in a [`Collection`](crate::Collection).
///
/// `#[derive(Record)]` writes this. One field needs `#[id]`. If one has `#[partition_key]` too, all
/// objects with the same partition key are on the same SSD, can be listed quickly and can be changed
/// together, and an ID only has to be unique among them. Both can be text, whole numbers or bytes, see
/// [`AsKey`](crate::AsKey):
///
/// ```
/// #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// struct User {
///     #[id]
///     name: String,
///     age: u32,
/// }
/// ```
///
/// A fraction cannot be an ID:
///
/// ```compile_fail,E0277
/// #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// struct User {
///     #[id]
///     name: f64,
///     age: u32,
/// }
/// ```
///
/// Fields can have every type that serde knows. A `Vec<u8>` is saved as a list of numbers, which takes
/// up to twice as much room, so large ones are better in [`Files`](crate::Files). Python reads it as `bytes`
/// if it is a field of the struct itself. Deeper inside, like in a list or in another struct, that needs the
/// crate `serde_bytes`.
///
/// # When a struct changes
///
/// An object is saved as MessagePack with the names of its fields. So the struct can change later:
///
/// - Fields that the struct does not have any more are ignored. They are gone once the object is saved
///   again, also by an [update](crate::Collection::update).
/// - A new field needs `#[serde(default)]`, unless it is an `Option`. Older objects do not have it.
/// - With another name or type, a field does not fit any more. Reading such an object gives
///   [`Error::Struct`]. A larger type of number fits, and so does every number that is not too large
///   for a smaller one.
/// - The partition key and the ID have to keep their names, and stay text, numbers or bytes. The
///   collection knows them. So they are always saved under the name of their field.
pub trait Record: Serialize + DeserializeOwned {
    /// The partition key as it is written for a [list](crate::Collection::list), like `&str`. Without one,
    /// it is [`NoPartitionKey`](crate::NoPartitionKey).
    type PartitionKey<'a>;
    /// Where an object is in its collection: a pair of its partition key and its ID, like `(&str, u64)`,
    /// or only its ID.
    type Address<'a>;

    /// The name and the type of the partition key.
    const PARTITION_KEY: Option<(&'static str, KeyType)>;
    /// The name and the type of the ID.
    const ID: (&'static str, KeyType);

    /// Where it is in its collection.
    fn address(&self) -> Self::Address<'_>;

    #[doc(hidden)]
    fn in_store(address: Self::Address<'_>) -> Result<Address<'_>, Error>;

    #[doc(hidden)]
    fn part(partition_key: Self::PartitionKey<'_>) -> Result<Part<'_>, Error>;
}

/// What the store has to know about a collection of these structs.
pub(crate) fn kind<T: Record>() -> Kind {
    Kind {
        holds: Holds::Objects,
        partition_key: T::PARTITION_KEY.map(KeyName::field),
        id: T::ID.field(),
    }
}

pub(crate) fn to_bytes(record: &impl Record) -> Result<Vec<u8>, Error> {
    let bytes = rmp_serde::to_vec_named(record);
    bytes.map_err(|error| Error::Struct(error.to_string().into()))
}

pub(crate) fn from_bytes<T: Record>(bytes: &[u8]) -> Result<T, Error> {
    let record = rmp_serde::from_slice(bytes);
    record.map_err(|error| Error::Struct(error.to_string().into()))
}
