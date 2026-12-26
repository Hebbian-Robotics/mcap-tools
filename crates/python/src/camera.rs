//! Keep Python attached only for dynamic schema decoders and `PyAV` calls.
use hebbian_mcap::reader::{
    ReadError, Recording,
    camera::{
        self, CameraKind, CameraLimits, CameraReader, MAXIMUM_FRAME_BYTES,
        export::{CameraExport, CameraMessage, Picture, PreparedFrame},
    },
};
use pyo3::{
    exceptions::{PyFileExistsError, PyValueError},
    prelude::*,
    types::PyBytes,
};
use std::{fs, path::PathBuf};

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(export_camera, module)?)?;
    module.add("VIDEO_SCHEMAS", camera::VIDEO_SCHEMAS)?;
    module.add("RAW_IMAGE_SCHEMAS", camera::RAW_IMAGE_SCHEMAS)?;
    module.add("COMPRESSED_IMAGE_SCHEMAS", camera::COMPRESSED_IMAGE_SCHEMAS)?;
    module.add("MAXIMUM_FRAME_BYTES", MAXIMUM_FRAME_BYTES)
}

struct ExportError(PyErr);
impl From<ReadError> for ExportError {
    fn from(error: ReadError) -> Self {
        Self(PyValueError::new_err(error.to_string()))
    }
}
impl From<PyErr> for ExportError {
    fn from(error: PyErr) -> Self {
        Self(error)
    }
}

type Decoded<'py> = (Bound<'py, PyBytes>, String, Option<(u64, u64, u64)>);

fn decode(
    backend: &Py<PyAny>,
    data: &[u8],
    kind: CameraKind,
) -> Result<CameraMessage, ExportError> {
    Python::attach(|python| {
        let (payload, encoding, layout): Decoded<'_> = backend
            .bind(python)
            .call_method1(
                "decode_message",
                (PyBytes::new(python, data), kind == CameraKind::Raw),
            )?
            .extract()?;
        Ok(CameraMessage::from_fields(
            kind,
            payload.as_bytes().to_vec(),
            &encoding,
            layout,
        )?)
    })
}

fn write_frame(
    backend: &Bound<'_, PyAny>,
    export: &mut CameraExport,
    frame: PreparedFrame,
) -> Result<(), ExportError> {
    let python = backend.py();
    let data = PyBytes::new(python, &frame.data);
    let timing = (frame.timing.pts.0, frame.timing.duration.0);
    match frame.picture {
        Picture::H264 {
            keyframe,
            configuration,
        } => {
            let dimensions = if let Some(configuration) = configuration {
                let (width, height) = backend
                    .call_method1("probe", (PyBytes::new(python, &configuration), &data))?
                    .extract()?;
                export.check_size(width, height)?;
                Some((width, height))
            } else {
                None
            };
            backend.call_method1("remux", (data, keyframe, dimensions, timing))?;
        }
        Picture::Compressed {
            codec,
            decoder_limit,
        } => {
            let image =
                backend.call_method1("decode_image", (data, codec.ffmpeg_name(), decoder_limit))?;
            export.check_size(
                image.getattr("width")?.extract()?,
                image.getattr("height")?.extract()?,
            )?;
            backend.call_method1("encode", (image, timing))?;
        }
        Picture::Raw {
            format,
            width,
            height,
        } => {
            backend.call_method1(
                "encode_raw",
                (
                    data,
                    format.ffmpeg_name(),
                    width,
                    height,
                    format.channels(),
                    timing,
                ),
            )?;
        }
    }
    Ok(())
}

fn write_video(backend: &Bound<'_, PyAny>, mut export: CameraExport) -> Result<u64, ExportError> {
    let mut elapsed = 0;
    let adapter = backend.as_unbound();
    loop {
        let batch = backend
            .py()
            .detach(|| export.next_batch(|data, kind| decode(adapter, data, kind)))?;
        if batch.is_empty() {
            break;
        }
        for frame in batch {
            elapsed = frame.timing.elapsed.0;
            write_frame(backend, &mut export, frame)?;
        }
    }
    backend.call_method0("finish")?;
    Ok(elapsed)
}

#[pyfunction]
#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
fn export_camera(
    python: Python<'_>,
    source: PathBuf,
    output: PathBuf,
    topic: Option<String>,
    start_ns: u64,
    last_ns: u64,
    maximum_chunk_bytes: usize,
    maximum_pixels: u64,
    minimum_seconds: f64,
    maximum_seconds: f64,
    maximum_fps: f64,
    backend_factory: &Bound<'_, PyAny>,
) -> PyResult<(u64, String, u64)> {
    let metadata = source.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(PyValueError::new_err(
            "MCAP source must be a nonempty local file",
        ));
    }
    let output = std::path::absolute(output)?;
    if output.symlink_metadata().is_ok() {
        return Err(PyFileExistsError::new_err(output));
    }
    let parent = output
        .parent()
        .ok_or_else(|| PyValueError::new_err("invalid destination"))?;
    let reader = python
        .detach(|| {
            let limits = CameraLimits::from_seconds(minimum_seconds, maximum_seconds, maximum_fps)?;
            let recording = Recording::open(source, maximum_chunk_bytes)?;
            CameraReader::new(recording, topic.as_deref(), start_ns..=last_ns, limits)
        })
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let camera_topic = reader.channel().topic.clone();
    let timestamp = reader.start_timestamp().0;
    let adapter = reader.adapter_schema().map(|schema| {
        (
            &reader.channel().message_encoding,
            schema.id,
            &schema.name,
            &schema.encoding,
            PyBytes::new(python, &schema.data),
        )
    });
    fs::create_dir_all(parent)?;
    let directory = tempfile::Builder::new()
        .prefix(".camera-export-")
        .tempdir_in(parent)?;
    let staged = directory.path().join("video.mp4");
    let backend = backend_factory.call1((&staged, adapter))?;
    let result = write_video(&backend, CameraExport::new(reader, maximum_pixels));
    let closed = backend.call_method0("close");
    let elapsed = result.map_err(|error| error.0)?;
    closed?;
    // Publish without clobbering a destination created during export.
    fs::hard_link(staged, output)?;
    Ok((elapsed, camera_topic, timestamp))
}
