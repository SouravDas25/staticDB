//! The errors of the store as Python exceptions.

use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;

macro_rules! errors {
    ($($name:ident: $doc:literal,)*) => {
        $(create_exception!(staticdb, $name, Error, $doc);)*
    };
}

create_exception!(
    staticdb,
    Error,
    PyException,
    "Everything that can go wrong in the database."
);
errors! {
    InvalidError: "Something that was given is not allowed, such as a key, name, size or limit. Also if the \
        collection was deleted.",
    ConfigError: "The config file cannot be used. The text says where and why.",
    TooLargeError: "The key, value or commit is over its limit.",
    StructError: "An object and its bytes do not fit together: a field has a value of another type than \
        the dataclass says, or the collection has other objects. Nothing changed.",
    NotSavedError: "Writing failed and nothing changed. It is safe to try again.",
    ResultUnknownError: "It may or may not have been saved. Opening the database again settles that.",
    ChangedError: "Somebody has saved or deleted the object since this version of it was read. Nothing \
        changed.",
    ExistsError: "There is one with the same keys already, so it cannot be inserted. Nothing changed.",
    NotFoundError: "There is none with these keys, so it cannot be updated. Nothing changed.",
    UnavailableError: "The database is closed, a folder is missing, or the database has to be opened \
        again because a flush failed. Nothing changed.",
    StoreFullError: "There is no room for more in this folder. Nothing changed. Deleting makes room.",
    MissingError: "A folder of the database was not given.",
    LockedError: "Another program, or another part of this one, has the database open.",
    DamagedError: "A file does not contain what was written to it.",
    IoError: "Opening, reading or compacting failed because of the operating system or the disk.",
}

pub fn to_python(py: Python<'_>, error: &staticdb_store::Error) -> PyErr {
    use staticdb_store::Error as E;
    let new = match error {
        // The file of the program could not be read. It gets its own exception back.
        E::Input(input) => {
            let inner = input.get_ref().and_then(|error| error.downcast_ref());
            return inner.map_or_else(
                || IoError::new_err(error.to_string()),
                |e: &PyErr| e.clone_ref(py),
            );
        }
        E::Invalid(_) => InvalidError::new_err,
        E::Config(_) => ConfigError::new_err,
        E::TooLarge(_) => TooLargeError::new_err,
        E::Struct(_) => StructError::new_err,
        E::NotSaved { .. } => NotSavedError::new_err,
        E::ResultUnknown { .. } => ResultUnknownError::new_err,
        E::Changed => ChangedError::new_err,
        E::Exists => ExistsError::new_err,
        E::NotFound => NotFoundError::new_err,
        E::Unavailable => UnavailableError::new_err,
        E::StoreFull(_) => StoreFullError::new_err,
        E::Missing(_) => MissingError::new_err,
        E::Locked => LockedError::new_err,
        E::Damaged { .. } => DamagedError::new_err,
        E::Io { .. } => IoError::new_err,
        _ => Error::new_err,
    };
    new(error.to_string())
}
