use hebbian_mcap::reader::{
    Recording,
    camera::{self, CameraLimits, CameraReader, MAXIMUM_FRAME_BYTES},
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyBytes};
use std::path::PathBuf;

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeCameraReader>()?;
    module.add("VIDEO_SCHEMAS", camera::VIDEO_SCHEMAS)?;
    module.add("RAW_IMAGE_SCHEMAS", camera::RAW_IMAGE_SCHEMAS)?;
    module.add("COMPRESSED_IMAGE_SCHEMAS", camera::COMPRESSED_IMAGE_SCHEMAS)?;
    module.add("MAXIMUM_FRAME_BYTES", MAXIMUM_FRAME_BYTES)
}

#[pyclass(module = "hebbian_mcap._native")]
struct NativeCameraReader(CameraReader);

type Frame<'py> = (u64, u64, u64, Bound<'py, PyBytes>);
type Schema<'py> = (u16, String, String, Bound<'py, PyBytes>);

#[pymethods]
impl NativeCameraReader {
    #[new]
    #[allow(clippy::too_many_arguments)]
    fn new(
        python: Python<'_>,
        path: PathBuf,
        topic: Option<String>,
        start_ns: u64,
        last_ns: u64,
        maximum_chunk_bytes: usize,
        maximum_frames: u64,
        minimum_duration_ns: u64,
        maximum_duration_ns: u64,
        maximum_fps: f64,
    ) -> PyResult<Self> {
        python
            .detach(move || {
                let recording = Recording::open(path, maximum_chunk_bytes)?;
                CameraReader::new(
                    recording,
                    topic.as_deref(),
                    start_ns..=last_ns,
                    CameraLimits {
                        maximum_frames,
                        minimum_duration_ns,
                        maximum_duration_ns,
                        maximum_fps,
                    },
                )
            })
            .map(Self)
            .map_err(|error| PyValueError::new_err(error.to_string()))
    }

    #[getter]
    fn topic(&self) -> &str {
        &self.0.channel.topic
    }
    #[getter]
    fn start_timestamp_ns(&self) -> u64 {
        self.0.start_timestamp_ns
    }
    #[getter]
    fn elementary_video(&self) -> bool {
        self.0.elementary_video()
    }
    #[getter]
    fn message_encoding(&self) -> &str {
        &self.0.channel.message_encoding
    }
    #[getter]
    fn schema<'py>(&self, python: Python<'py>) -> PyResult<Schema<'py>> {
        let schema = self
            .0
            .channel
            .schema
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("missing schema"))?;
        Ok((
            schema.id,
            schema.name.clone(),
            schema.encoding.clone(),
            PyBytes::new(python, &schema.data),
        ))
    }
    fn next_batch<'py>(&mut self, python: Python<'py>) -> PyResult<Vec<Frame<'py>>> {
        let batch = python
            .detach(|| self.0.next_batch())
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(batch
            .into_iter()
            .map(|frame| {
                (
                    frame.pts,
                    frame.duration,
                    frame.elapsed_ms,
                    PyBytes::new(python, &frame.data),
                )
            })
            .collect())
    }
}
