//! StaticDB: a small, file-based JSON store.
//!
//! The storage engine is not written yet. See `docs/rust-engine-design.md` for
//! the design and the order of work.

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
