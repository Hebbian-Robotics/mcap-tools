use hebbian_mcap::reader::{
    ReadError, Recording,
    batches::{self, BatchOptions},
};
use pyo3::{
    exceptions::{PyBufferError, PyValueError},
    prelude::*,
    pybacked::PyBackedBytes,
    types::PyBytes,
};
use std::{io::ErrorKind, path::PathBuf};

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<BatchReader>()?;
    module.add_function(wrap_pyfunction!(open_batches, module)?)
}

#[pyclass(module = "hebbian_mcap")]
struct BatchReader {
    reader: batches::BatchReader<PythonBytes>,
    /// Whether iteration validates schema and channel records in selected chunks.
    #[pyo3(get)]
    validates_definitions: bool,
}

struct PythonBytes;

impl batches::PayloadStorage for PythonBytes {
    type Bytes = PyBackedBytes;

    fn with_copier<T>(visit: impl FnOnce(&dyn Fn(&[u8]) -> Self::Bytes) -> T) -> T {
        Python::attach(|python| visit(&|data| PyBytes::new(python, data).into()))
    }
}

type Batch<'py> = (
    u16,
    String,
    Bound<'py, PyBytes>,
    Bound<'py, PyBytes>,
    Vec<PyBackedBytes>,
);

#[pymethods]
impl BatchReader {
    fn __iter__(iterator: PyRef<'_, Self>) -> PyRef<'_, Self> {
        iterator
    }

    fn __next__<'py>(&mut self, python: Python<'py>) -> PyResult<Option<Batch<'py>>> {
        let result = python.detach(|| self.reader.next_batch());
        let Some(batch) = result.map_err(|error| match error {
            ReadError::BufferLimit(_) => PyBufferError::new_err(error.to_string()),
            ReadError::Io(cause) if cause.kind() != ErrorKind::UnexpectedEof => cause.into(),
            _ => PyValueError::new_err(error.to_string()),
        })?
        else {
            return Ok(None);
        };
        Ok(Some((
            batch.channel_id,
            batch.topic,
            crate::timestamps(python, &batch.log_times)?,
            crate::timestamps(python, &batch.publish_times)?,
            batch.payloads,
        )))
    }
}

/// Stream per-channel batches in `[start_ns, end_ns)`. `None` indicates that
/// the index cannot safely serve the request within the configured bound.
#[pyfunction]
#[pyo3(signature=(path, *, channel_ids=None, topics=None, start_ns=None, end_ns=None, max_messages=1024, max_bytes=33_554_432, validate_crcs=false, maximum_chunk_bytes=268_435_456))]
#[allow(clippy::too_many_arguments)]
fn open_batches(
    python: Python<'_>,
    path: PathBuf,
    channel_ids: Option<Vec<u16>>,
    topics: Option<Vec<String>>,
    start_ns: Option<u64>,
    end_ns: Option<u64>,
    max_messages: usize,
    max_bytes: usize,
    validate_crcs: bool,
    maximum_chunk_bytes: usize,
) -> PyResult<Option<BatchReader>> {
    python.detach(move || {
        let Some(recording) = crate::optional_index(Recording::open(path, maximum_chunk_bytes))?
        else {
            return Ok(None);
        };
        let options = BatchOptions {
            topics: topics.map(|names| names.into_iter().collect()),
            channel_ids: channel_ids.map(|ids| ids.into_iter().collect()),
            start_ns: start_ns.unwrap_or_default(),
            end_ns,
            max_messages,
            max_bytes,
            validate_crcs,
        };
        Ok(recording
            .batches_with::<PythonBytes>(options)
            .map(|reader| BatchReader {
                reader,
                validates_definitions: validate_crcs,
            }))
    })
}
