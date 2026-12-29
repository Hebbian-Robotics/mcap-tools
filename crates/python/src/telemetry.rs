//! Schema-checked ROS 2 telemetry projections.
use hebbian_mcap::messages::telemetry::TelemetryBatch;
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyDict},
};

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(decode_telemetry, module)?)
}

/// Map ROS field paths to (width, native-endian float64 bytes) in input order.
/// Return None for schemas other than standard ROS 2 Imu and Odometry.
/// `numeric_fields` selects exact numeric paths. Missing names are omitted.
/// With `include_child_frame_id` return (columns, `child_frame_ids`). The optional
/// child frame column consists of native i32 offsets and UTF-8 values.
#[pyfunction]
#[pyo3(signature=(schema_name, schema_data, payloads, *, include_child_frame_id=false, numeric_fields=None))]
fn decode_telemetry<'py>(
    python: Python<'py>,
    schema_name: &str,
    schema_data: &[u8],
    payloads: Vec<PyBackedBytes>,
    include_child_frame_id: bool,
    numeric_fields: Option<Vec<String>>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let Some(mut batch) = TelemetryBatch::for_fields(schema_name, schema_data, move |path| {
        numeric_fields
            .as_ref()
            .is_none_or(|fields| fields.iter().any(|field| field == path))
    }) else {
        return Ok(None);
    };
    let child_frames = python.detach(|| {
        batch
            .reserve_rows(payloads.len())
            .map_err(|reason| PyValueError::new_err(reason.to_string()))?;
        let mut frames = (include_child_frame_id && batch.has_child_frame_id())
            .then(|| (0_i32.to_ne_bytes().to_vec(), Vec::new()));
        for (index, payload) in payloads.into_iter().enumerate() {
            let frame = batch.push_with_child_frame_id(&payload).map_err(|reason| {
                PyValueError::new_err(format!("{schema_name} message {index}: {reason}"))
            })?;
            if let (Some((offsets, values)), Some(frame)) = (&mut frames, frame) {
                let Ok(end) = i32::try_from(values.len().saturating_add(frame.len())) else {
                    // The Arrow string column is unavailable beyond its i32
                    // offset limit. Continue validating every numeric row.
                    frames = None;
                    continue;
                };
                values.extend_from_slice(frame.as_bytes());
                offsets.extend_from_slice(&end.to_ne_bytes());
            }
        }
        Ok::<_, PyErr>(frames)
    })?;
    let columns = PyDict::new(python);
    for column in batch.into_columns() {
        columns.set_item(
            column.path,
            (column.width, PyBytes::new(python, &column.values)),
        )?;
    }
    if include_child_frame_id {
        let buffers = child_frames.map(|(offsets, values)| {
            (
                PyBytes::new(python, &offsets),
                PyBytes::new(python, &values),
            )
        });
        return Ok(Some((columns, buffers).into_pyobject(python)?.into_any()));
    }
    Ok(Some(columns.into_any()))
}
