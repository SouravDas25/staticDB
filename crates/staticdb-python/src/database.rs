//! The database.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use pyo3::prelude::*;
use staticdb_store::{Error, Fill, Folder, Holds, Kind, Options};

use crate::changes::Changes;
use crate::collection::{Collection, Key, key_field};
use crate::errors::to_python;
use crate::wait::wait;

/// It is gone once it is closed, so that its memory is free.
#[pyclass(module = "staticdb", frozen)]
pub struct Database(Mutex<Option<Arc<staticdb_store::Database>>>);

impl Database {
    fn lock(&self) -> MutexGuard<'_, Option<Arc<staticdb_store::Database>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, py: Python<'_>) -> PyResult<Arc<staticdb_store::Database>> {
        let database = self.lock().clone();
        database.ok_or_else(|| to_python(py, &Error::Unavailable))
    }
}

#[pyfunction]
pub fn open(
    py: Python<'_>,
    folders: Vec<(PathBuf, Option<u64>)>,
    largest_value: Option<u64>,
    stream_memory: Option<usize>,
    stream_buffer: Option<usize>,
    cache_memory: Option<usize>,
    without_missing: bool,
) -> PyResult<Database> {
    let sizes = [stream_memory, stream_buffer, cache_memory];
    let is_normal = largest_value.is_none() && sizes == [None; 3] && !without_missing;
    // It can be a config file, which has all settings itself.
    if let ([(path, None)], true) = (&folders[..], is_normal) {
        let database = wait(py, staticdb_store::Database::open(path))?;
        return Ok(Database(Mutex::new(Some(Arc::new(database)))));
    }
    let mut options = Options::default();
    options.largest_value = largest_value.unwrap_or(options.largest_value);
    options.stream_memory = stream_memory.unwrap_or(options.stream_memory);
    options.stream_buffer = stream_buffer.unwrap_or(options.stream_buffer);
    options.cache_memory = cache_memory.unwrap_or(options.cache_memory);
    options.without_missing = without_missing;
    let folders = folders.into_iter();
    let folders = folders.map(|(path, limit)| {
        let mut folder = Folder::new(path);
        folder.limit = limit;
        folder
    });
    let database = wait(py, staticdb_store::Database::open_with(folders, options))?;
    Ok(Database(Mutex::new(Some(Arc::new(database)))))
}

#[pymethods]
impl Database {
    fn create_collection(
        &self,
        py: Python<'_>,
        name: &str,
        holds_files: bool,
        partition_key: Option<Key<'_>>,
        id: Key<'_>,
    ) -> PyResult<Collection> {
        let kind = Kind {
            holds: match holds_files {
                true => Holds::Files,
                false => Holds::Objects,
            },
            partition_key: partition_key.map(|key| key_field(py, key)).transpose()?,
            id: key_field(py, id)?,
        };
        let database = self.get(py)?;
        wait(py, database.create_collection(name, &kind)).map(Collection)
    }

    fn collection(&self, py: Python<'_>, name: &str) -> PyResult<Option<Collection>> {
        Ok(self.get(py)?.collection(name).map(Collection))
    }

    fn names(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        let all = self.get(py)?.collections();
        Ok(all.iter().map(|one| one.name().to_owned()).collect())
    }

    fn drop(&self, py: Python<'_>, name: &str) -> PyResult<bool> {
        let database = self.get(py)?;
        wait(py, database.delete_collection(name))
    }

    fn commit(&self, py: Python<'_>, changes: &Changes) -> PyResult<()> {
        let database = self.get(py)?;
        wait(py, async { database.commit(changes.take()?).await })
    }

    fn compact(&self, py: Python<'_>) -> PyResult<()> {
        let database = self.get(py)?;
        wait(py, database.compact())
    }

    fn set_limit(&self, py: Python<'_>, store: u32, limit: u64) -> PyResult<()> {
        let result = self.get(py)?.set_limit(store, limit);
        result.map_err(|error| to_python(py, &error))
    }

    fn stores(&self, py: Python<'_>) -> PyResult<Vec<Status>> {
        let all = self.get(py)?.stores();
        Ok(all.into_iter().map(Status::from).collect())
    }

    fn missing(&self, py: Python<'_>) -> PyResult<Vec<u32>> {
        Ok(self.get(py)?.missing().to_vec())
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let Some(database) = self.lock().clone() else {
            return Ok(());
        };
        wait(py, async {
            database.close().await;
            Ok(())
        })?;
        *self.lock() = None;
        Ok(())
    }
}

/// What a store is doing, for monitoring.
#[pyclass(module = "staticdb", frozen, get_all)]
pub struct Status {
    /// The number of the store. It never changes.
    store: u32,
    /// How many bytes the store may take.
    limit: u64,
    /// How many bytes it takes now.
    used: u64,
    /// How many bytes can still be written before new values are refused.
    free: u64,
    /// `"normal"`, `"warning"` when it is time to make room, or `"full"`.
    fill: &'static str,
    /// How many commits and uploads were refused because the store was full.
    refused: u64,
    /// How many files are over 256 KiB.
    large_values: usize,
    /// How many sorted tables wait to be merged. With more than 8, commits are slowed down.
    unmerged_tables: usize,
    /// How many times the store has tried to save commits. Those that wait at the same time are saved
    /// together.
    saves: u64,
    /// How long that took in total.
    save_time: Duration,
    /// Whether commits are refused until the database is opened again, because a flush failed.
    is_stopped: bool,
}

impl From<staticdb_store::Status> for Status {
    fn from(status: staticdb_store::Status) -> Self {
        Self {
            store: status.store,
            limit: status.limit,
            used: status.used,
            free: status.free,
            fill: match status.fill {
                Fill::Normal => "normal",
                Fill::Warning => "warning",
                Fill::Full => "full",
            },
            refused: status.refused,
            large_values: status.large_values,
            unmerged_tables: status.unmerged_tables,
            saves: status.saves,
            save_time: status.save_time,
            is_stopped: status.is_stopped,
        }
    }
}
