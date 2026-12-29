//! Structs that can be saved, and their bytes.

use crate::keys::{Address, Keys};
use serde::Serialize;
use serde::de::DeserializeOwned;
use staticdb_store::Error;

/// A struct that can be saved in a [`Collection`](crate::Collection).
///
/// `#[derive(Record)]` writes this. One field needs `#[key]`. If one has `#[partition_key]` too, all
/// objects with the same partition key are on the same SSD and can be changed together, and a key only
/// has to be unique among them. Both have to be text or bytes, like `String`, `Vec<u8>` or
/// `[u8; 16]`:
///
/// ```
/// #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// struct User {
///     #[key]
///     name: String,
///     age: u32,
/// }
/// ```
///
/// A number cannot be a key:
///
/// ```compile_fail,E0277
/// #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// struct User {
///     #[key]
///     name: u32,
///     age: u32,
/// }
/// ```
///
/// Fields can have every type that serde knows. A `Vec<u8>` is saved as a list of numbers, which takes
/// up to twice as much room, so large ones are better in [`Files`](crate::Files).
///
/// # When a struct changes
///
/// An object is saved as MessagePack with the names of its fields. So the struct can change later:
///
/// - Fields that the struct does not have any more are ignored.
/// - A new field needs `#[serde(default)]`, unless it is an `Option`. Older objects do not have it.
/// - With another name or type, a field does not fit any more. Reading such an object gives
///   [`Error::Struct`]. A larger type of number fits, and so does every number that is not too large
///   for a smaller one.
/// - The keys have to stay the same fields, because the address of an object never changes.
pub trait Record: Serialize + DeserializeOwned {
    /// Whether it has a partition key.
    const KEYS: Keys;

    /// Where it is in its collection.
    fn address(&self) -> Address<'_>;
}

pub(crate) fn to_bytes(record: &impl Record) -> Result<Vec<u8>, Error> {
    let bytes = rmp_serde::to_vec_named(record);
    bytes.map_err(|error| Error::Struct(error.to_string().into()))
}

pub(crate) fn from_bytes<T: Record>(bytes: &[u8]) -> Result<T, Error> {
    let record = rmp_serde::from_slice(bytes);
    record.map_err(|error| Error::Struct(error.to_string().into()))
}
