//! A collection of bytes.

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyBytes, PyInt, PyList, PyString, PyType};
use staticdb_store::{Holds, KeyField, KeyType, OwnedPart, ValueStream};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::Mutex;

use crate::address::{Address, Part, for_store};
use crate::changes::{Changes, Version};
use crate::errors::to_python;
use crate::wait::wait;

/// The most that is read from a stream at once.
const MOST_READ: usize = 256 << 10;

/// The name and the type of a partition key or an ID.
pub type Key<'py> = (String, Bound<'py, PyType>);

/// How Python calls the types of keys.
fn types(py: Python<'_>) -> [(KeyType, Bound<'_, PyType>); 3] {
    [
        (KeyType::Text, py.get_type::<PyString>()),
        (KeyType::Number, py.get_type::<PyInt>()),
        (KeyType::Bytes, py.get_type::<PyBytes>()),
    ]
}

pub fn key_field(py: Python<'_>, (name, wanted): Key<'_>) -> PyResult<KeyField> {
    let found = types(py).into_iter().find(|(_, ty)| wanted.is(ty));
    let wrong = || PyTypeError::new_err("a key has to be str, int or bytes");
    Ok(KeyField {
        name: name.into(),
        ty: found.ok_or_else(wrong)?.0,
    })
}

#[pyclass(module = "staticdb", frozen)]
pub struct Collection(pub staticdb_store::Collection);

#[pymethods]
impl Collection {
    #[getter]
    fn name(&self) -> &str {
        self.0.name()
    }

    #[getter]
    fn holds_files(&self) -> bool {
        self.0.kind().holds == Holds::Files
    }

    /// The partition key, if there is one, and the ID.
    #[getter]
    fn keys<'py>(&self, py: Python<'py>) -> (Option<Key<'py>>, Key<'py>) {
        let kind = self.0.kind();
        let key = |key: &KeyField| {
            let mut types = types(py).into_iter();
            let (_, ty) = types.find(|(ty, _)| *ty == key.ty).expect("it has all");
            (key.name.to_string(), ty)
        };
        (kind.partition_key.as_ref().map(key), key(&kind.id))
    }

    fn get<'py>(&self, py: Python<'py>, address: Address) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let found = wait(py, self.0.get(for_store(&address)))?;
        Ok(found.map(|bytes| PyBytes::new(py, &bytes)))
    }

    fn get_with_version<'py>(
        &self,
        py: Python<'py>,
        address: Address,
    ) -> PyResult<Option<(Bound<'py, PyBytes>, Version)>> {
        let found = wait(py, self.0.get_with_version(for_store(&address)))?;
        Ok(found.map(|(bytes, version)| (PyBytes::new(py, &bytes), Version(version))))
    }

    /// The same, but it is an error if there is none.
    fn get_to_change<'py>(
        &self,
        py: Python<'py>,
        address: Address,
    ) -> PyResult<(Bound<'py, PyBytes>, Version)> {
        let found = self.get_with_version(py, address)?;
        found.ok_or_else(|| to_python(py, &staticdb_store::Error::NotFound))
    }

    fn get_stream(&self, py: Python<'_>, address: Address) -> PyResult<Option<Stream>> {
        let found = wait(py, self.0.get_stream(for_store(&address)))?;
        Ok(found.map(|stream| Stream(Some(stream))))
    }

    fn delete(&self, py: Python<'_>, address: Address) -> PyResult<bool> {
        wait(py, self.0.delete(for_store(&address)))
    }

    #[pyo3(signature = (partition_key=None))]
    fn list(&self, py: Python<'_>, partition_key: Option<Part>) -> PyResult<List> {
        let list = self.0.list(partition_key.as_ref().map(Into::into));
        list.map(|list| List(Mutex::new(list)))
            .map_err(|error| to_python(py, &error))
    }

    fn commit(&self, py: Python<'_>, changes: &Changes) -> PyResult<()> {
        wait(py, async { self.0.commit(changes.take()?).await })
    }
}

/// What is in a collection. After an error, the next call goes on at the same place.
///
/// Threads that share it take turns. This lock lets other Python threads go on while one waits for it.
#[pyclass(module = "staticdb", frozen)]
pub struct List(Mutex<staticdb_store::List>);

#[pymethods]
impl List {
    fn __iter__(this: PyRef<'_, Self>) -> PyRef<'_, Self> {
        this
    }

    /// The bytes of an object, or the keys and the size of a file.
    fn __next__<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some(listed) = wait(py, async { self.0.lock().await.next().await })? else {
            return Ok(None);
        };
        if let Some(bytes) = listed.value {
            return Ok(Some(PyBytes::new(py, &bytes).into_any()));
        }
        let file = PyList::empty(py);
        for key in listed.partition_key.into_iter().chain([listed.id]) {
            match key {
                OwnedPart::Text(text) => file.append(text)?,
                OwnedPart::Number(number) => file.append(number)?,
                OwnedPart::Bytes(bytes) => file.append(PyBytes::new(py, &bytes))?,
            }
        }
        file.append(listed.size)?;
        Ok(Some(file.into_any()))
    }
}

/// A file of Python that the store reads from.
pub struct Input(pub Py<PyAny>);

impl AsyncRead for Input {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // The caller waits for this anyway, and Python lets other threads go on while it reads.
        Poll::Ready(Python::attach(|py| {
            let most = buffer.remaining();
            let bytes = self.0.call_method1(py, "read", (most,))?;
            let Ok(bytes) = bytes.extract::<PyBackedBytes>(py) else {
                let problem = "read() did not give bytes, so the file is not in binary mode";
                return Err(PyTypeError::new_err(problem).into());
            };
            if bytes.len() > most {
                return Err(PyValueError::new_err("read() gave more than was asked for").into());
            }
            buffer.put_slice(&bytes);
            Ok(())
        }))
    }
}

/// A file that is read bit by bit.
#[pyclass(module = "staticdb")]
pub struct Stream(Option<ValueStream>);

#[pymethods]
impl Stream {
    /// Gives at most this many bytes, and none only at the end.
    fn read<'py>(&mut self, py: Python<'py>, most: usize) -> PyResult<Bound<'py, PyBytes>> {
        let closed = || PyValueError::new_err("the stream is closed");
        let stream = self.0.as_mut().ok_or_else(closed)?;
        let mut bytes = vec![0; most.min(MOST_READ)];
        let mut buffer = ReadBuf::new(&mut bytes);
        let read = poll_fn(|context| Pin::new(&mut *stream).poll_read(context, &mut buffer));
        wait(py, async { Ok(read.await?) })?;
        Ok(PyBytes::new(py, buffer.filled()))
    }

    fn close(&mut self) {
        self.0 = None;
    }
}
