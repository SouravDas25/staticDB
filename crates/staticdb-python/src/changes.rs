//! Several changes at once.

use std::sync::{Mutex, MutexGuard, PoisonError};

use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::PyBytes;
use staticdb_store::Error;

use crate::address::{Address, for_store};
use crate::collection::{Collection, Input};
use crate::errors::to_python;
use crate::wait::wait;

const ENDED: Error = Error::Invalid("the transaction has ended, so nothing can be changed in it");

/// The changes of a transaction. They are gone once it has ended. So a thread that comes too late gets an
/// error, and its change is not lost silently.
#[pyclass(module = "staticdb", frozen)]
pub struct Changes(Mutex<Option<staticdb_store::Changes>>);

impl Changes {
    fn lock(&self) -> MutexGuard<'_, Option<staticdb_store::Changes>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(
        &self,
        py: Python<'_>,
        change: impl FnOnce(&mut staticdb_store::Changes) -> Result<(), Error>,
    ) -> PyResult<()> {
        let result = self.lock().as_mut().ok_or(ENDED).and_then(change);
        result.map_err(|error| to_python(py, &error))
    }

    /// All of them, to save them. This is the end of the transaction.
    pub fn take(&self) -> Result<staticdb_store::Changes, Error> {
        self.lock().take().ok_or(ENDED)
    }
}

#[pymethods]
impl Changes {
    #[new]
    fn new() -> Self {
        Self(Mutex::new(Some(staticdb_store::Changes::new())))
    }

    /// Saves bytes or a file, which is written to the disk right away. If it has to be new, one that is
    /// there already is noticed before that.
    #[pyo3(signature = (collection, address, value, size=None, *, is_new=false))]
    fn set(
        &self,
        py: Python<'_>,
        collection: &Collection,
        address: Address,
        value: Bound<'_, PyAny>,
        size: Option<u64>,
        is_new: bool,
    ) -> PyResult<()> {
        let (collection, address) = (&collection.0, for_store(&address));
        // The check comes first, here and in `replace`. So nothing is ever replaced without it.
        let check = |changes: &mut staticdb_store::Changes| match is_new {
            true => changes.check_new(collection, address),
            false => Ok(()),
        };
        if let Ok(bytes) = value.cast::<PyBytes>() {
            return self.change(py, |changes| {
                check(changes)?;
                changes.set(collection, address, bytes.as_bytes())
            });
        }
        let upload = wait(py, async {
            if is_new && collection.exists(address).await? {
                return Err(Error::Exists);
            }
            collection
                .upload(address, Input(value.unbind()), size)
                .await
        })?;
        self.change(py, |changes| {
            check(changes)?;
            changes.set_uploaded(collection, address, upload)
        })
    }

    fn replace(
        &self,
        py: Python<'_>,
        collection: &Collection,
        address: Address,
        bytes: PyBackedBytes,
        version: &Version,
    ) -> PyResult<()> {
        let (collection, address) = (&collection.0, for_store(&address));
        self.change(py, |changes| {
            changes.check(collection, address, version.0)?;
            changes.set(collection, address, &*bytes)
        })
    }

    fn delete(&self, py: Python<'_>, collection: &Collection, address: Address) -> PyResult<()> {
        self.change(py, |changes| {
            changes.delete(&collection.0, for_store(&address))
        })
    }

    /// Nothing of it is saved, unless that has happened before.
    fn end(&self) {
        *self.lock() = None;
    }
}

/// Which version of an object this is. No two versions of the same object are equal.
#[pyclass(module = "staticdb", frozen, eq, hash)]
#[derive(PartialEq, Eq, Hash)]
pub struct Version(pub staticdb_store::Version);
