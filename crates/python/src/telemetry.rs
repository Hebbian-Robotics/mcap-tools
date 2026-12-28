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
#[pyfunction]
fn decode_telemetry<'py>(
    python: Python<'py>,
    schema_name: &str,
    schema_data: &[u8],
    payloads: Vec<PyBackedBytes>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    let Some(mut batch) = TelemetryBatch::for_schema(schema_name, schema_data) else {
        return Ok(None);
    };
    python.detach(|| {
        for (index, payload) in payloads.into_iter().enumerate() {
            batch.push(&payload).map_err(|reason| {
                PyValueError::new_err(format!("{schema_name} message {index}: {reason}"))
            })?;
        }
        Ok::<_, PyErr>(())
    })?;
    let columns = PyDict::new(python);
    for column in batch.into_columns() {
        columns.set_item(
            column.path,
            (column.width, PyBytes::new(python, &column.values)),
        )?;
    }
    Ok(Some(columns))
}
