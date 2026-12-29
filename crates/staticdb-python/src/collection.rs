//! A collection of bytes.

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::PyBytes;
use staticdb_store::{Keys, ValueStream};
use tokio::io::{AsyncRead, ReadBuf};

use crate::address::Address;
use crate::changes::{Changes, Upload, Version};
use crate::wait::wait;

/// The most that is read from a stream at once.
const MOST_READ: usize = 256 << 10;

#[pyclass(module = "staticdb", frozen)]
pub struct Collection(pub staticdb_store::Collection);

#[pymethods]
impl Collection {
    #[getter]
    fn name(&self) -> &str {
        self.0.name()
    }

    #[getter]
    fn has_partition_key(&self) -> bool {
        self.0.keys() == Keys::WithPartition
    }

    fn get<'py>(&self, py: Python<'py>, address: Address) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let found = wait(py, self.0.get(&address))?;
        Ok(found.map(|bytes| PyBytes::new(py, &bytes)))
    }

    fn get_with_version<'py>(
        &self,
        py: Python<'py>,
        address: Address,
    ) -> PyResult<Option<(Bound<'py, PyBytes>, Version)>> {
        let found = wait(py, self.0.get_with_version(&address))?;
        Ok(found.map(|(bytes, version)| (PyBytes::new(py, &bytes), Version(version))))
    }

    fn get_stream(&self, py: Python<'_>, address: Address) -> PyResult<Option<Stream>> {
        let found = wait(py, self.0.get_stream(&address))?;
        Ok(found.map(|stream| Stream(Some(stream))))
    }

    fn upload(
        &self,
        py: Python<'_>,
        address: Address,
        file: Py<PyAny>,
        size: Option<u64>,
    ) -> PyResult<Upload> {
        let upload = wait(py, self.0.upload(&address, Input(file), size))?;
        Ok(Upload(Some(upload)))
    }

    /// The changes stay as they are, so they can be tried again.
    fn commit(&self, py: Python<'_>, changes: &Changes) -> PyResult<()> {
        wait(py, self.0.commit(changes.0.clone()))
    }
}

/// A file of Python that the store reads from.
struct Input(Py<PyAny>);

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
