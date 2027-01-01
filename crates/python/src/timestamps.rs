use crate::optional_index;
use hebbian_mcap::reader::{Recording, TimestampIndex as NativeIndex};
use pyo3::{exceptions::PyRuntimeError, prelude::*, types::PyBytes};
use std::{path::PathBuf, sync::Mutex};

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<TimestampIndex>()?;
    module.add_function(wrap_pyfunction!(open_timestamp_index, module)?)
}

/// Open one indexed recording for repeated timestamp lookups.
#[pyfunction]
fn open_timestamp_index(python: Python<'_>, path: PathBuf) -> PyResult<Option<TimestampIndex>> {
    python.detach(move || {
        let recording = optional_index(Recording::open(path, crate::INDEXED_READ_LIMIT_BYTES))?;
        Ok(recording
            .and_then(Recording::timestamp_index)
            .map(|index| TimestampIndex(Mutex::new(index))))
    })
}

#[pyclass(frozen, module = "hebbian_mcap")]
struct TimestampIndex(Mutex<NativeIndex>);

#[pymethods]
impl TimestampIndex {
    /// Sorted native uint64 log times without reading payloads, or None for incomplete indexes.
    fn log_times<'py>(
        &self,
        python: Python<'py>,
        channel_id: u16,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let times = python.detach(|| {
            let mut index = self
                .0
                .lock()
                .map_err(|_| PyRuntimeError::new_err("timestamp index lock poisoned"))?;
            optional_index(index.log_times(channel_id))
        })?;
        times
            .map(|values| crate::timestamps(python, &values))
            .transpose()
    }
}
