//! The part of the Python package that is written in Rust. It gives bytes to `staticdb-store` and gets
//! bytes back. Everything that programs see is in `python/staticdb/__init__.py`.

mod address;
mod changes;
mod collection;
mod database;
mod errors;
mod wait;

#[pyo3::pymodule]
mod _native {
    #[pymodule_export]
    use crate::changes::{Changes, Version};
    #[pymodule_export]
    use crate::collection::{Collection, List, Stream};
    #[pymodule_export]
    use crate::database::{Database, Status, open};
    #[pymodule_export]
    use crate::errors::{
        ChangedError, ConfigError, DamagedError, Error, ExistsError, InvalidError, IoError,
        LockedError, MissingError, NotFoundError, NotSavedError, ResultUnknownError,
        StoreFullError, StructError, TooLargeError, UnavailableError,
    };
}
