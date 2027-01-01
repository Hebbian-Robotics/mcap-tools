use hebbian_mcap::{
    mcap::McapError,
    reader::{ReadError, integrity},
};
use pyo3::{
    exceptions::{PyNotImplementedError, PyValueError},
    prelude::*,
};
use std::{io::ErrorKind, path::PathBuf};

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(verify_integrity, module)?)
}

/// Check indexed message records, decompression and any stored chunk CRCs.
#[pyfunction]
fn verify_integrity(python: Python<'_>, path: PathBuf) -> PyResult<()> {
    python
        .detach(move || integrity::verify_integrity(path, crate::INDEXED_READ_LIMIT_BYTES))
        .map_err(|error| match error {
            ReadError::Io(cause) if cause.kind() != ErrorKind::UnexpectedEof => cause.into(),
            ReadError::Unsupported(_)
            | ReadError::BufferLimit(_)
            | ReadError::Format(McapError::RecordTooLarge { .. } | McapError::ChunkTooLarge(_)) => {
                PyNotImplementedError::new_err(error.to_string())
            }
            _ => PyValueError::new_err(error.to_string()),
        })
}
