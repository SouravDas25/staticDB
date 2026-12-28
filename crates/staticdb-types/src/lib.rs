//! What all parts of StaticDB talk about: keys and their hashes, ranges of keys and which store
//! has them, objects, and errors.
//!
//! Nothing here touches a file. Only `staticdb` is meant for programs. This crate can change at
//! any time.

#![allow(
    missing_docs,
    reason = "only other crates of StaticDB use it, and most names say enough"
)]

mod bytes;
mod error;
mod hash;
mod object;
mod ranges;
mod territory;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use bytes::{Input, Problem, write_short};
pub use error::Error;
pub use hash::{
    Bound, HashedKey, KeyHash, KeyHasher, KeyId, key_with_field, read_bound, split_key, write_bound,
};
pub use object::{ClearingNo, CommitNo, DataType, Key, Label, MAX_KEY, Object, Version, check_key};
pub use ranges::{HashRange, Partition, Ranges, read_range, write_range};
pub use territory::{Leaving, MoveNo, Moving, Territory};
