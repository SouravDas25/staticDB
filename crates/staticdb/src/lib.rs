//! StaticDB: a key-value store that never loses a confirmed commit.
//!
//! A [`Database`] is spread over one or more folders, usually one on each SSD. See
//! `docs/rust-engine-design.md` for the design and the order of work.
//!
//! This is the only crate that is meant for programs. The work is done in `staticdb-store`.

pub use staticdb_store::{
    Address, Changes, Collection, DataType, Database, Error, Fill, Folder, Keys, Label, Object,
    Options, Recovery, Status, Upload, ValueStream,
};

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
