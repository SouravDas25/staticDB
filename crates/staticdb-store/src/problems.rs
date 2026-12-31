//! Errors of the whole database.

use std::io;
use std::sync::Arc;

use staticdb_types::Error;

pub(crate) const VALUE_TOO_LARGE: Error = Error::TooLarge("the value is too large");

/// The error if a thread was gone before it gave an answer. What it should have saved may be
/// there or not.
pub(crate) fn no_answer() -> Error {
    Error::ResultUnknown {
        store: None,
        error: Arc::new(io::Error::other("a thread of the database stopped")),
    }
}
