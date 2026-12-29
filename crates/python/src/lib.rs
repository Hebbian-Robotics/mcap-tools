//! Thin Python transport adapter; all MCAP serialization lives in the Rust core.
mod batches;
mod camera;
mod integrity;
mod joint_state;
mod telemetry;
mod timestamps;
mod writer;
use hebbian_mcap::reader::ReadError;
use hebbian_mcap::{
    WriterOptions,
    messages::{self, MessageEncoding, MessageError},
};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PyModule},
};
use std::{io::ErrorKind, str::FromStr};

// Unsupported layouts and damaged indexes need a streaming reader. Real I/O
// errors must still reach the caller.
fn optional_index<T>(result: Result<T, ReadError>) -> PyResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ReadError::Io(cause)) if cause.kind() != ErrorKind::UnexpectedEof => Err(cause.into()),
        Err(_) => Ok(None),
    }
}

fn timestamps<'py>(python: Python<'py>, times: &[u64]) -> PyResult<Bound<'py, PyBytes>> {
    PyBytes::new_with(python, size_of_val(times), |output| {
        for (bytes, time) in output.as_chunks_mut::<8>().0.iter_mut().zip(times) {
            *bytes = time.to_ne_bytes();
        }
        Ok(())
    })
}

#[allow(clippy::needless_pass_by_value)]
fn message_error(error: MessageError) -> PyErr {
    PyValueError::new_err(error.to_string())
}

/// One decoded `CompressedVideo` message.
#[pyclass(frozen, get_all, module = "hebbian_mcap")]
struct CompressedVideo {
    /// `None` when the message carries no timestamp.
    timestamp_nanoseconds: Option<i128>,
    frame_id: String,
    data: Py<PyBytes>,
    format: String,
}

#[pyfunction]
#[pyo3(signature = (timestamp_nanoseconds, frame_id, data, format, message_encoding = "protobuf"))]
fn encode_compressed_video<'python>(
    python: Python<'python>,
    timestamp_nanoseconds: u64,
    frame_id: &str,
    data: &[u8],
    format: &str,
    message_encoding: &str,
) -> PyResult<Bound<'python, PyBytes>> {
    let encoding = MessageEncoding::from_str(message_encoding).map_err(message_error)?;
    let encoded = messages::CompressedVideo::stamped(timestamp_nanoseconds, frame_id, data, format)
        .encode_as(encoding)
        .map_err(message_error)?;
    Ok(PyBytes::new(python, &encoded))
}

/// H.264 facts from one encoded video message.
#[pyclass(frozen, get_all, module = "hebbian_mcap")]
struct H264Picture {
    is_keyframe: bool,
    has_parameter_sets: bool,
    reorder_depth: usize,
    repaired_message: Option<Py<PyBytes>>,
}

/// Reads and rewrites the `CompressedVideo` messages of one MCAP channel.
#[pyclass(frozen, module = "hebbian_mcap")]
struct CompressedVideoCodec(messages::CompressedVideoCodec);

#[pymethods]
impl CompressedVideoCodec {
    #[new]
    fn new(
        message_encoding: &str,
        schema_encoding: &str,
        schema_name: &str,
        schema_data: &[u8],
    ) -> PyResult<Self> {
        messages::CompressedVideoCodec::for_channel(
            message_encoding,
            schema_encoding,
            schema_name,
            schema_data,
        )
        .map(Self)
        .map_err(message_error)
    }

    fn decode(&self, python: Python<'_>, message: &[u8]) -> PyResult<CompressedVideo> {
        let video = self.0.decode_view(message).map_err(message_error)?;
        let timestamp_nanoseconds = video.timestamp.map(|timestamp| {
            i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanos)
        });
        Ok(CompressedVideo {
            timestamp_nanoseconds,
            frame_id: video.frame_id,
            data: PyBytes::new(python, video.data).unbind(),
            format: video.format,
        })
    }

    /// Validate one picture and return replacement bytes only for a missing delimiter.
    fn inspect_h264(&self, python: Python<'_>, message: &[u8]) -> PyResult<H264Picture> {
        let picture = self
            .0
            .inspect_h264(message)
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(H264Picture {
            is_keyframe: picture.is_keyframe,
            has_parameter_sets: picture.has_parameter_sets,
            reorder_depth: picture.reorder_depth,
            repaired_message: picture
                .repaired_message
                .map(|data| PyBytes::new(python, &data).unbind()),
        })
    }

    fn replace_data<'python>(
        &self,
        python: Python<'python>,
        message: &[u8],
        data: &[u8],
    ) -> PyResult<Bound<'python, PyBytes>> {
        let replaced = self.0.replace_data(message, data).map_err(message_error)?;
        Ok(PyBytes::new(python, &replaced))
    }
}

#[pyfunction]
#[pyo3(signature = (timestamp_nanoseconds, frame_id, names, positions, velocities = Vec::new(), efforts = Vec::new()))]
#[allow(clippy::needless_pass_by_value)]
fn encode_joint_state<'python>(
    python: Python<'python>,
    timestamp_nanoseconds: u64,
    frame_id: &str,
    names: Vec<String>,
    positions: Vec<f64>,
    velocities: Vec<f64>,
    efforts: Vec<f64>,
) -> PyResult<Bound<'python, PyBytes>> {
    let data = hebbian_mcap::messages::joint_state::encode(
        timestamp_nanoseconds,
        frame_id,
        &names,
        &positions,
        &velocities,
        &efforts,
    )
    .map_err(|error| PyValueError::new_err(error.to_string()))?;
    Ok(PyBytes::new(python, &data))
}

#[pymodule(name = "_native")]
fn native_module(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let defaults = WriterOptions::default();
    module.add("DEFAULT_CHUNK_SIZE_BYTES", defaults.chunk_size)?;
    module.add("DEFAULT_LIBRARY_IDENTIFIER", defaults.library)?;
    framekit_native::register(module)?;
    batches::register(module)?;
    camera::register(module)?;
    integrity::register(module)?;
    joint_state::register(module)?;
    telemetry::register(module)?;
    timestamps::register(module)?;
    module.add_class::<writer::NativeWriter>()?;
    module.add_function(wrap_pyfunction!(encode_compressed_video, module)?)?;
    module.add_function(wrap_pyfunction!(encode_joint_state, module)?)?;
    module.add_class::<CompressedVideo>()?;
    module.add_class::<CompressedVideoCodec>()?;
    module.add_class::<H264Picture>()?;
    module.add("COMPRESSED_VIDEO_SCHEMA_NAME", messages::VIDEO_SCHEMA_NAME)?;
    module.add(
        "ROS2_COMPRESSED_VIDEO_SCHEMA_NAME",
        messages::ROS2_VIDEO_SCHEMA_NAME,
    )?;
    module.add(
        "ROS2_COMPRESSED_VIDEO_SCHEMA",
        PyBytes::new(module.py(), messages::ROS2_VIDEO_SCHEMA),
    )?;
    module.add(
        "COMPRESSED_VIDEO_SCHEMA",
        PyBytes::new(module.py(), hebbian_mcap::messages::VIDEO_SCHEMA),
    )?;
    module.add(
        "JOINT_STATE_SCHEMA",
        PyBytes::new(module.py(), hebbian_mcap::messages::joint_state::SCHEMA),
    )?;
    Ok(())
}
