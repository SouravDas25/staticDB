//! Keys, as Python gives them.

use pyo3::prelude::*;
use pyo3::pybacked::{PyBackedBytes, PyBackedStr};
use pyo3::types::{PyBytes, PyString};

/// A partition key, if the collection has them, and an ID. The Python half has checked their types.
pub type Address = (Option<Part>, Part);

pub enum Part {
    Text(PyBackedStr),
    Number(i64),
    Bytes(PyBackedBytes),
}

impl FromPyObject<'_, '_> for Part {
    type Error = PyErr;

    fn extract(object: Borrowed<'_, '_, PyAny>) -> PyResult<Self> {
        if object.is_instance_of::<PyString>() {
            object.extract().map(Self::Text)
        } else if object.is_instance_of::<PyBytes>() {
            Ok(Self::Bytes(object.extract()?))
        } else {
            object.extract().map(Self::Number)
        }
    }
}

impl<'a> From<&'a Part> for staticdb_store::Part<'a> {
    fn from(part: &'a Part) -> Self {
        match part {
            Part::Text(text) => Self::Text(text),
            Part::Number(number) => Self::Number(*number),
            Part::Bytes(bytes) => Self::Bytes(bytes),
        }
    }
}

pub fn for_store((partition_key, id): &Address) -> staticdb_store::Address<'_> {
    let id = staticdb_store::Part::from(id);
    match partition_key {
        Some(partition_key) => (partition_key, id).into(),
        None => id.into(),
    }
}
