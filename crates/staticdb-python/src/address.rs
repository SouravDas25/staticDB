//! Where an object is, as Python gives it.

use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::pybacked::{PyBackedBytes, PyBackedStr};
use pyo3::types::{PyBytes, PyString, PyTuple};

/// A key, or a tuple of a partition key and a key.
pub struct Address(Part, Option<Part>);

enum Part {
    Text(PyBackedStr),
    Bytes(PyBackedBytes),
}

impl AsRef<[u8]> for Part {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Bytes(bytes) => bytes,
        }
    }
}

impl FromPyObject<'_, '_> for Part {
    type Error = PyErr;

    fn extract(object: Borrowed<'_, '_, PyAny>) -> PyResult<Self> {
        if object.is_instance_of::<PyString>() {
            object.extract().map(Self::Text)
        } else if object.is_instance_of::<PyBytes>() {
            Ok(Self::Bytes(object.extract()?))
        } else {
            let name = object.get_type().name()?;
            let problem = format!("a key has to be str or bytes, not {name}");
            Err(PyTypeError::new_err(problem))
        }
    }
}

impl FromPyObject<'_, '_> for Address {
    type Error = PyErr;

    fn extract(object: Borrowed<'_, '_, PyAny>) -> PyResult<Self> {
        if object.is_instance_of::<PyTuple>() {
            let (partition_key, key) = object.extract()?;
            return Ok(Self(partition_key, Some(key)));
        }
        Ok(Self(object.extract()?, None))
    }
}

impl<'a> From<&'a Address> for staticdb_store::Address<'a> {
    fn from(Address(first, second): &'a Address) -> Self {
        let part = |part: &'a Part| staticdb_store::Part::Bytes(part.as_ref());
        match second {
            Some(second) => (part(first), part(second)).into(),
            None => part(first).into(),
        }
    }
}
