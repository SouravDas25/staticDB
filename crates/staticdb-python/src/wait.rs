//! Runs async code of the store for Python, which waits.

use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake};
use std::thread::{self, Thread};
use std::time::Duration;

use pyo3::prelude::*;
use staticdb_store::Error;

use crate::errors::to_python;

/// How often a waiting thread looks if somebody pressed Ctrl+C.
const LOOK: Duration = Duration::from_millis(100);

struct Waiting(Thread);

impl Wake for Waiting {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Waits for the result. Other Python threads go on meanwhile. The work itself is done by the threads
/// of the store, so nothing is ever held up by the lock of Python.
pub fn wait<T>(py: Python<'_>, work: impl Future<Output = Result<T, Error>>) -> PyResult<T> {
    let waker = Arc::new(Waiting(thread::current())).into();
    let mut context = Context::from_waker(&waker);
    let mut work = pin!(work);
    loop {
        if let Poll::Ready(result) = work.as_mut().poll(&mut context) {
            return result.map_err(|error| to_python(py, &error));
        }
        py.detach(|| thread::park_timeout(LOOK));
        py.check_signals()?;
    }
}
