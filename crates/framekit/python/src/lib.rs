#![forbid(unsafe_code)]

use framekit::{
    h264::{self, access_units},
    video_timing::{self, Nanoseconds},
};
use pyo3::{exceptions::PyValueError, prelude::*, types::PyBytes};

// Bind the type to its actual import location in standalone and embedded wheels.
fn register_class<T: pyo3::PyClass>(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<T>()?;
    module
        .py()
        .get_type::<T>()
        .setattr("__module__", module.name()?)
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(compressed_layout, module)?)?;
    module.add_function(wrap_pyfunction!(raw_layout, module)?)?;
    module.add_function(wrap_pyfunction!(check_dimensions, module)?)?;
    register_class::<PictureCodingSnapshot>(module)?;
    register_class::<NativePictureCodingScanner>(module)?;
    register_class::<NativeRemuxState>(module)?;
    module.add_function(wrap_pyfunction!(count_h264_pictures, module)?)?;
    module.add_function(wrap_pyfunction!(annex_b_nal_offsets_and_types, module)?)?;
    module.add_function(wrap_pyfunction!(split_annex_b_stream, module)?)?;
    module.add_function(wrap_pyfunction!(inspect_access_unit, module)?)?;
    register_class::<InspectedPicture>(module)?;
    register_class::<NativeFrameClock>(module)?;
    module.add_function(wrap_pyfunction!(mp4_timing, module)?)?;
    module.add("VIDEO_TICKS_PER_SECOND", video_timing::TICKS_PER_SECOND)?;
    module.add(
        "MAXIMUM_VIDEO_INTERVAL_TICKS",
        video_timing::MAXIMUM_INTERVAL_TICKS,
    )?;
    Ok(())
}

#[pyclass(frozen, module = "framekit")]
struct PictureCodingSnapshot(h264::PictureCodingSnapshot);

#[pymethods]
impl PictureCodingSnapshot {
    fn __reduce__(&self, python: Python<'_>) -> PyResult<(Py<PyAny>, ())> {
        let scanner = Py::new(python, NativePictureCodingScanner::from_snapshot(self))?;
        Ok((scanner.getattr(python, "snapshot")?, ()))
    }
}

#[pyclass(module = "framekit")]
#[derive(Default)]
struct NativePictureCodingScanner(h264::PictureCodingScanner);

#[pymethods]
impl NativePictureCodingScanner {
    #[new]
    #[pyo3(signature=(picture_count=0,b_picture_count=0,reorder_depth=0,trailing_b_pictures=0,preceding_b_run=None))]
    fn new(
        picture_count: usize,
        b_picture_count: usize,
        reorder_depth: usize,
        trailing_b_pictures: usize,
        preceding_b_run: Option<usize>,
    ) -> PyResult<Self> {
        let scan = h264::PictureCodingScan {
            picture_count,
            b_picture_count,
            reorder_depth,
            trailing_b_pictures,
        };
        match preceding_b_run {
            Some(run) => h264::PictureCodingScanner::resume(scan, run),
            None => h264::PictureCodingScanner::from_counts(scan),
        }
        .map(Self)
        .map_err(|error| PyValueError::new_err(error.to_string()))
    }

    fn snapshot(&self) -> PictureCodingSnapshot {
        PictureCodingSnapshot(self.0.snapshot())
    }

    #[staticmethod]
    fn from_snapshot(snapshot: &PictureCodingSnapshot) -> Self {
        Self(h264::PictureCodingScanner::from_snapshot(snapshot.0))
    }

    fn __getnewargs__(&self) -> (usize, usize, usize, usize, usize) {
        let scan = self.0.result();
        (
            scan.picture_count,
            scan.b_picture_count,
            scan.reorder_depth,
            scan.trailing_b_pictures,
            self.0.preceding_b_run(),
        )
    }

    fn update(&mut self, access_unit: &[u8]) -> PyResult<()> {
        self.0
            .update(access_unit)
            .map_err(|error| PyValueError::new_err(error.to_string()))
    }

    fn result(&self) -> (usize, usize, usize, usize) {
        let scan = self.0.result();
        (
            scan.picture_count,
            scan.b_picture_count,
            scan.reorder_depth,
            scan.trailing_b_pictures,
        )
    }
}

#[pyfunction]
fn count_h264_pictures(stream: &[u8]) -> PyResult<usize> {
    framekit::h264::count_picture_starts(stream)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pyfunction]
fn annex_b_nal_offsets_and_types(stream: &[u8]) -> Vec<(usize, u8)> {
    framekit::h264::nal_offsets(stream)
        .map(|(start, header)| (start, stream[header] & 0x1f))
        .collect()
}

type AccessUnitBytes<'py> = (Bound<'py, PyBytes>, bool, bool);

#[pyfunction]
fn split_annex_b_stream<'py>(
    python: Python<'py>,
    stream: &[u8],
) -> PyResult<Vec<AccessUnitBytes<'py>>> {
    let units =
        access_units::split(stream).map_err(|error| PyValueError::new_err(error.to_string()))?;
    Ok(units
        .into_iter()
        .map(|unit| {
            (
                PyBytes::new(python, unit.data),
                unit.is_keyframe,
                unit.sequence_parameters.is_some() && unit.picture_parameters.is_some(),
            )
        })
        .collect())
}

#[pyclass(frozen, get_all, module = "framekit")]
struct InspectedPicture {
    data: Py<PyBytes>,
    coding: (usize, usize, usize, usize),
    is_keyframe: bool,
    sequence_parameters: Option<Py<PyBytes>>,
    picture_parameters: Option<Py<PyBytes>>,
}

#[pyfunction(signature = (access_unit, *, for_remux = false))]
fn inspect_access_unit(
    access_unit: &Bound<'_, PyBytes>,
    for_remux: bool,
) -> PyResult<InspectedPicture> {
    let python = access_unit.py();
    let picture = access_units::inspect(access_unit.as_bytes())
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    if for_remux {
        picture
            .validate_for_remux()
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
    }
    let data = repaired_payload(access_unit, picture.repair_prefix())?;
    let parameter_bytes = |bytes: &[u8]| PyBytes::new(python, bytes).unbind();
    let scan = picture.coding;
    Ok(InspectedPicture {
        data: data.unbind(),
        coding: (
            scan.picture_count,
            scan.b_picture_count,
            scan.reorder_depth,
            scan.trailing_b_pictures,
        ),
        is_keyframe: picture.unit.is_keyframe,
        sequence_parameters: picture.unit.sequence_parameters.map(parameter_bytes),
        picture_parameters: picture.unit.picture_parameters.map(parameter_bytes),
    })
}

#[pyclass(module = "framekit")]
struct NativeFrameClock(video_timing::FrameClock);

fn frame_interval(
    interval: Result<video_timing::FrameInterval, video_timing::TimingError>,
) -> PyResult<(u64, u64)> {
    interval
        .map(|frame| (frame.timestamp.0, frame.duration.0))
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pymethods]
impl NativeFrameClock {
    #[new]
    fn new(start_ns: u64, maximum_duration_ns: u64) -> Self {
        Self(video_timing::FrameClock::new(
            Nanoseconds(start_ns),
            Nanoseconds(maximum_duration_ns),
        ))
    }

    fn advance(&mut self, timestamp_ns: u64) -> PyResult<(u64, u64)> {
        frame_interval(self.0.advance(Nanoseconds(timestamp_ns)))
    }

    fn finish(&self, minimum_duration_ns: u64, maximum_fps: f64) -> PyResult<(u64, u64)> {
        frame_interval(self.0.finish(Nanoseconds(minimum_duration_ns), maximum_fps))
    }
}

#[pyfunction]
fn mp4_timing(timestamp_ns: u64, duration_ns: u64) -> PyResult<(u64, u64, u64)> {
    video_timing::FrameInterval {
        timestamp: Nanoseconds(timestamp_ns),
        duration: Nanoseconds(duration_ns),
    }
    .mp4_timing()
    .map(|timing| (timing.pts.0, timing.duration.0, timing.elapsed.0))
    .map_err(|error| PyValueError::new_err(error.to_string()))
}

/// Standalone wheel. Embedders can also register the same bindings directly.
#[pymodule(name = "framekit")]
fn framekit_module(module: &Bound<'_, PyModule>) -> PyResult<()> {
    register(module)
}

#[pyfunction]
fn compressed_layout(
    data: &[u8],
    format: &str,
    maximum_pixels: u64,
) -> PyResult<(&'static str, u64)> {
    framekit::image::compressed_layout(data, format, maximum_pixels)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}
#[pyfunction]
fn raw_layout(
    encoding: &str,
    width: u64,
    height: u64,
    step: u64,
    size: u64,
    maximum_pixels: u64,
) -> PyResult<(&'static str, u64)> {
    framekit::image::raw_layout(encoding, width, height, step, size, maximum_pixels)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}
#[pyfunction]
fn check_dimensions(width: u64, height: u64, maximum_pixels: u64) -> PyResult<()> {
    framekit::image::check_dimensions(width, height, maximum_pixels)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

fn repaired_payload<'py>(
    access_unit: &Bound<'py, PyBytes>,
    prefix: &[u8],
) -> PyResult<Bound<'py, PyBytes>> {
    let python = access_unit.py();
    let data = if prefix.is_empty() {
        access_unit.clone()
    } else {
        PyBytes::new_with(
            python,
            prefix.len() + access_unit.as_bytes().len(),
            |output| {
                output[..prefix.len()].copy_from_slice(prefix);
                output[prefix.len()..].copy_from_slice(access_unit.as_bytes());
                Ok(())
            },
        )?
    };
    Ok(data)
}

#[pyclass]
#[derive(Default)]
struct NativeRemuxState(access_units::RemuxState);

type RemuxPacket<'py> = (Bound<'py, PyBytes>, bool, Option<Bound<'py, PyBytes>>);

#[pymethods]
impl NativeRemuxState {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn prepare<'py>(&mut self, access_unit: &Bound<'py, PyBytes>) -> PyResult<RemuxPacket<'py>> {
        let picture = access_units::inspect(access_unit.as_bytes())
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        let configuration = self
            .0
            .update(&picture)
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok((
            repaired_payload(access_unit, picture.repair_prefix())?,
            picture.unit.is_keyframe,
            configuration.map(|bytes| PyBytes::new(access_unit.py(), &bytes)),
        ))
    }
}
