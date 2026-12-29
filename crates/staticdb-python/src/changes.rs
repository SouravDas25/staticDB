//! Several changes at once.

use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;

use crate::address::Address;
use crate::collection::Collection;
use crate::errors::{InvalidError, to_python};

#[pyclass(module = "staticdb")]
pub struct Changes(pub staticdb_store::Changes);

#[pymethods]
impl Changes {
    #[new]
    fn new() -> Self {
        Self(staticdb_store::Changes::new())
    }

    fn set(
        &mut self,
        py: Python<'_>,
        collection: &Collection,
        address: Address,
        bytes: PyBackedBytes,
    ) -> PyResult<()> {
        let result = self.0.set(&collection.0, &address, &*bytes);
        result.map_err(|error| to_python(py, &error))
    }

    fn set_uploaded(
        &mut self,
        py: Python<'_>,
        collection: &Collection,
        address: Address,
        upload: &mut Upload,
    ) -> PyResult<()> {
        let used = || InvalidError::new_err("this upload was used before");
        let upload = upload.0.take().ok_or_else(used)?;
        let result = self.0.set_uploaded(&collection.0, &address, upload);
        result.map_err(|error| to_python(py, &error))
    }

    fn delete(
        &mut self,
        py: Python<'_>,
        collection: &Collection,
        address: Address,
    ) -> PyResult<()> {
        let result = self.0.delete(&collection.0, &address);
        result.map_err(|error| to_python(py, &error))
    }

    fn check(
        &mut self,
        py: Python<'_>,
        collection: &Collection,
        address: Address,
        version: &Version,
    ) -> PyResult<()> {
        let result = self.0.check(&collection.0, &address, version.0);
        result.map_err(|error| to_python(py, &error))
    }
}

/// Which version of an object this is. No two versions of the same object are equal.
#[pyclass(module = "staticdb", frozen, eq, hash)]
#[derive(PartialEq, Eq, Hash)]
pub struct Version(pub staticdb_store::Version);

/// A file that was uploaded, but nobody can see it yet. Made with `Files.upload`, and used once with
/// `Changes.set`. If it is not used, its space is free again.
#[pyclass(module = "staticdb")]
pub struct Upload(pub Option<staticdb_store::Upload>);
