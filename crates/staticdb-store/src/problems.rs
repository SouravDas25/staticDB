//! Errors of the whole database, and where the errors of a single store come from.

use std::io;
use std::sync::Arc;

use staticdb_types::Error;

pub(crate) const VALUE_TOO_LARGE: Error = Error::TooLarge("the value is too large");

pub(crate) fn wrong(problem: &'static str) -> Error {
    Error::damaged("MANIFEST", 0, problem)
}

/// The error if a thread was gone before it gave an answer. What it should have saved may be
/// there or not.
pub(crate) fn no_answer() -> Error {
    Error::ResultUnknown(Arc::new(io::Error::other(
        "a thread of the database stopped",
    )))
}

/// Says in which folder or store something was damaged.
pub(crate) fn name(error: Error, place: &str) -> Error {
    match error {
        Error::Damaged {
            file,
            position,
            problem,
        } => Error::Damaged {
            file: format!("{place}/{file}"),
            position,
            problem,
        },
        error => error,
    }
}

pub(crate) fn in_store(error: Error, store_no: u32) -> Error {
    name(error, &format!("store {store_no}"))
}
