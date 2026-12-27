//! Transport native numeric buffers without a runtime dependency on `NumPy` or Arrow.
use hebbian_mcap::{
    messages::joint_state::{JointStateBatch, JointStateColumn},
    reader::{JointStateChannel, ReadError, Recording},
};
use pyo3::{
    exceptions::{PyBufferError, PyValueError},
    prelude::*,
    pybacked::PyBackedBytes,
    types::PyBytes,
};
use std::path::PathBuf;

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Column>()?;
    module.add_class::<Batch>()?;
    module.add_class::<Channel>()?;
    module.add_function(wrap_pyfunction!(read_joint_state_channel, module)?)?;
    module.add_function(wrap_pyfunction!(decode_joint_states, module)?)
}

/// A ragged numeric array with native-endian int32 offsets and float64 values.
#[pyclass(name = "JointStateColumn", frozen, get_all, module = "hebbian_mcap")]
struct Column {
    offsets: Py<PyBytes>,
    values: Py<PyBytes>,
}

impl Column {
    fn from_native(python: Python<'_>, column: &JointStateColumn) -> Self {
        Self {
            offsets: PyBytes::new(python, column.offsets()).unbind(),
            values: PyBytes::new(python, column.values()).unbind(),
        }
    }
}

#[pyclass(name = "JointStateBatch", frozen, get_all, module = "hebbian_mcap")]
struct Batch {
    position: Py<Column>,
    velocity: Py<Column>,
    effort: Py<Column>,
}

fn decode(
    python: Python<'_>,
    payloads: impl Iterator<Item = impl AsRef<[u8]>> + Send,
) -> PyResult<Batch> {
    let decoded = python.detach(move || {
        let mut decoded = JointStateBatch::default();
        for (index, payload) in payloads.enumerate() {
            decoded.push(payload.as_ref()).map_err(|reason| {
                PyValueError::new_err(format!("JointState message {index}: {reason}"))
            })?;
        }
        Ok::<_, PyErr>(decoded)
    })?;
    let column = |source: &JointStateColumn| Py::new(python, Column::from_native(python, source));
    Ok(Batch {
        position: column(decoded.position())?,
        velocity: column(decoded.velocity())?,
        effort: column(decoded.effort())?,
    })
}

/// Decode the numeric sequences of standard ROS 2 `JointState` CDR payloads in input order.
#[pyfunction]
fn decode_joint_states(python: Python<'_>, payloads: Vec<PyBackedBytes>) -> PyResult<Batch> {
    decode(python, payloads.into_iter())
}

fn timestamps<'py>(python: Python<'py>, times: &[u64]) -> PyResult<Bound<'py, PyBytes>> {
    PyBytes::new_with(python, size_of_val(times), |output| {
        for (bytes, time) in output.as_chunks_mut::<8>().0.iter_mut().zip(times) {
            *bytes = time.to_ne_bytes();
        }
        Ok(())
    })
}

#[pyclass(name = "JointStateChannel", frozen, module = "hebbian_mcap")]
struct Channel(JointStateChannel);

#[pymethods]
impl Channel {
    fn __len__(&self) -> usize {
        self.0.payloads().len()
    }
    #[getter]
    fn log_times<'py>(&self, python: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        timestamps(python, self.0.log_times())
    }
    #[getter]
    fn publish_times<'py>(&self, python: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        timestamps(python, self.0.publish_times())
    }
    fn raw<'py>(&self, python: Python<'py>) -> Vec<Bound<'py, PyBytes>> {
        self.0
            .payloads()
            .iter()
            .map(|payload| PyBytes::new(python, payload))
            .collect()
    }
    fn decode(&self, python: Python<'_>) -> PyResult<Batch> {
        decode(python, self.0.payloads().iter())
    }
}

/// Read one channel in log-time order, with an exclusive end. Returns None
/// when its schema or encoding needs another decoder.
#[pyfunction]
#[pyo3(signature=(path, channel_id, *, start_ns=0, end_ns=None, maximum_chunk_bytes=268_435_456))]
fn read_joint_state_channel(
    python: Python<'_>,
    path: PathBuf,
    channel_id: u16,
    start_ns: u64,
    end_ns: Option<u64>,
    maximum_chunk_bytes: usize,
) -> PyResult<Option<Channel>> {
    python.detach(move || {
        Recording::open(path, maximum_chunk_bytes)
            .and_then(|recording| recording.joint_state_channel(channel_id, start_ns, end_ns))
            .map(|snapshot| snapshot.map(Channel))
            .map_err(|reason| {
                let message = format!("channel {channel_id}: {reason}");
                match reason {
                    ReadError::BufferLimit(_)
                    | ReadError::Format(hebbian_mcap::mcap::McapError::RecordTooLarge { .. }) => {
                        PyBufferError::new_err(message)
                    }
                    ReadError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        error.into()
                    }
                    _ => PyValueError::new_err(message),
                }
            })
    })
}
