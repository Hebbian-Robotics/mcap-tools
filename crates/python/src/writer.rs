//! Writer ownership, file publication, and caller-owned Python streams.
use hebbian_mcap::{GroupedWriter, WriterOptions, mcap};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    pybacked::PyBackedBytes,
    types::{PyBytes, PyString},
};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::File,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};
use tempfile::TempPath;

enum Output {
    Stream(Py<PyAny>),
    File(BufWriter<File>),
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let stream = match self {
            Self::File(file) => return file.write(data),
            Self::Stream(stream) => stream,
        };
        let written = Python::attach(|python| {
            stream
                .call_method1(python, "write", (PyBytes::new(python, data),))?
                .extract::<usize>(python)
        })
        .map_err(io::Error::from)?;
        if written > data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stream reported writing more bytes than it received",
            ));
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::File(file) => file.flush(),
            Self::Stream(stream) => {
                Python::attach(|python| stream.call_method0(python, "flush").map(|_| ()))
                    .map_err(io::Error::from)
            }
        }
    }
}

fn python_error(error: mcap::McapError) -> PyErr {
    match error {
        mcap::McapError::Io(error) => error.into(),
        mcap::McapError::UnknownChannel(_, channel_id) => {
            PyValueError::new_err(format!("unknown channel id {channel_id}"))
        }
        mcap::McapError::UnknownSchema(_, schema_id) => {
            PyValueError::new_err(format!("unknown schema id {schema_id}"))
        }
        mcap::McapError::AttemptedWriteAfterFailure => {
            PyRuntimeError::new_err("writer is failed or finished")
        }
        error => PyValueError::new_err(error.to_string()),
    }
}

type Archive = GroupedWriter<mcap::write::NoSeek<Output>>;

struct StagedPath {
    temporary: TempPath,
    destination: PathBuf,
}

impl StagedPath {
    fn create(path: PathBuf) -> io::Result<(Output, Self)> {
        let destination = std::path::absolute(path)?;
        let parent = destination.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "output must name a file")
        })?;
        let (file, temporary) = tempfile::Builder::new()
            .prefix(".mcap-")
            .suffix(".tmp")
            .tempfile_in(parent)?
            .into_parts();
        Ok((
            Output::File(BufWriter::new(file)),
            Self {
                temporary,
                destination,
            },
        ))
    }

    fn publish(self) -> io::Result<()> {
        self.temporary
            .persist(&self.destination)
            .map_err(|failure| {
                io::Error::new(
                    failure.error.kind(),
                    format!(
                        "cannot publish {}: {}",
                        self.destination.display(),
                        failure.error
                    ),
                )
            })
    }
}

// Field order closes the file before TempPath cleanup on abort or drop.
struct ActiveWriter {
    archive: Archive,
    staged: Option<StagedPath>,
}

impl ActiveWriter {
    fn write<T: Send>(
        &mut self,
        python: Python<'_>,
        write: impl FnOnce(&mut Archive) -> mcap::McapResult<T> + Send,
    ) -> PyResult<T> {
        let result = if self.staged.is_some() {
            let archive = &mut self.archive;
            python.detach(|| write(archive))
        } else {
            write(&mut self.archive)
        };
        result.map_err(python_error)
    }

    fn finish(mut self) -> PyResult<()> {
        self.archive.finish().map_err(python_error)?;
        if let Some(path) = self.staged {
            path.publish()?;
        }
        Ok(())
    }
}

enum State {
    Active(ActiveWriter),
    Finalizing,
    Finished,
    Failed,
    Aborted,
}

impl State {
    fn inactive(&self, operation: &str) -> PyErr {
        let status = match self {
            Self::Active(_) => "busy",
            Self::Finalizing => "finalizing",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
        };
        PyRuntimeError::new_err(format!("cannot {operation}: writer is {status}"))
    }
}

#[pyclass(module = "hebbian_mcap._native", subclass, frozen)]
pub(super) struct NativeWriter {
    state: Mutex<State>,
}

impl NativeWriter {
    // Python stream callbacks can reenter the writer. Never block while holding the GIL.
    fn state(&self) -> PyResult<MutexGuard<'_, State>> {
        self.state
            .try_lock()
            .map_err(|_| PyRuntimeError::new_err("writer is busy"))
    }

    fn with_active<T>(
        &self,
        operation: &str,
        run: impl FnOnce(&mut ActiveWriter) -> PyResult<T>,
    ) -> PyResult<T> {
        let mut state = self.state()?;
        let State::Active(active) = &mut *state else {
            return Err(state.inactive(operation));
        };
        let result = run(active);
        // Only the archive knows whether the failure occurred before writing.
        // Keep a usable writer on validation errors and discard failed staging files.
        if active.archive.is_failed() {
            *state = State::Failed;
        }
        result
    }

    fn write<T: Send>(
        &self,
        python: Python<'_>,
        operation: &str,
        write: impl FnOnce(&mut Archive) -> mcap::McapResult<T> + Send,
    ) -> PyResult<T> {
        self.with_active(operation, |active| active.write(python, write))
    }
}

#[pymethods]
impl NativeWriter {
    #[new]
    fn new(
        output: &Bound<'_, PyAny>,
        chunk_size: usize,
        chunk_size_by_group: BTreeMap<String, usize>,
        compression: &str,
        library: String,
    ) -> PyResult<Self> {
        let compression = match compression {
            "zstd" => Some(mcap::Compression::Zstd),
            "none" => None,
            _ => {
                return Err(PyValueError::new_err(format!(
                    "unknown compression {compression:?}"
                )));
            }
        };
        let options = WriterOptions {
            chunk_size,
            chunk_size_by_group,
            compression,
            library,
            ..WriterOptions::default()
        };
        let (sink, staged) = if output.is_instance_of::<PyString>() {
            let (file, staged) = StagedPath::create(output.extract()?)?;
            (file, Some(staged))
        } else {
            (Output::Stream(output.clone().unbind()), None)
        };
        let archive =
            GroupedWriter::new(mcap::write::NoSeek::new(sink), options).map_err(python_error)?;
        Ok(Self {
            state: Mutex::new(State::Active(ActiveWriter { archive, staged })),
        })
    }

    fn register_schema(
        &self,
        python: Python<'_>,
        name: &str,
        encoding: &str,
        data: &[u8],
    ) -> PyResult<u16> {
        self.write(python, "register a schema", |archive| {
            archive.add_schema(name, encoding, data)
        })
    }

    #[pyo3(signature=(topic,message_encoding,schema_id,*,group,metadata=None))]
    fn register_channel(
        &self,
        python: Python<'_>,
        topic: &str,
        message_encoding: &str,
        schema_id: u16,
        group: &str,
        metadata: Option<BTreeMap<String, String>>,
    ) -> PyResult<u16> {
        self.write(python, "register a channel", |archive| {
            archive.add_channel(
                schema_id,
                topic,
                message_encoding,
                &metadata.unwrap_or_default(),
                group,
            )
        })
    }

    #[pyo3(signature=(channel_id,log_time,data,publish_time=None,sequence=0))]
    fn write_message(
        &self,
        python: Python<'_>,
        channel_id: u16,
        log_time: u64,
        data: &[u8],
        publish_time: Option<u64>,
        sequence: u32,
    ) -> PyResult<()> {
        self.write(python, "write a message", |archive| {
            archive.write_message(
                mcap::records::MessageHeader {
                    channel_id,
                    log_time,
                    publish_time: publish_time.unwrap_or(log_time),
                    sequence,
                },
                data,
            )
        })
    }

    /// Write a batch of (channel, log time, data, publish time, sequence) entries
    /// on a common clock in stable (log time, topic) order.
    fn write_merged(&self, messages: &Bound<'_, PyAny>) -> PyResult<()> {
        // Iteration can call back into Python. Reserve the writer before even
        // asking for an iterator so finish cannot publish a partial batch.
        self.with_active("merge messages", |active| {
            let mut batch = Vec::new();
            for entry in messages.try_iter()? {
                let (channel_id, log_time, data, publish_time, sequence): (
                    u16,
                    u64,
                    PyBackedBytes,
                    u64,
                    u32,
                ) = entry?.extract()?;
                batch.push((
                    mcap::records::MessageHeader {
                        channel_id,
                        log_time,
                        publish_time,
                        sequence,
                    },
                    data,
                ));
            }
            active.write(messages.py(), |archive| archive.write_merged(batch))
        })
    }

    fn add_metadata(
        &self,
        python: Python<'_>,
        name: String,
        data: BTreeMap<String, String>,
    ) -> PyResult<()> {
        self.write(python, "add metadata", |archive| {
            archive.write_metadata(&mcap::records::Metadata {
                name,
                metadata: data,
            })
        })
    }

    #[pyo3(signature=(name,media_type,data,*,log_time=0,create_time=0))]
    fn add_attachment(
        &self,
        python: Python<'_>,
        name: String,
        media_type: String,
        data: &[u8],
        log_time: u64,
        create_time: u64,
    ) -> PyResult<()> {
        self.write(python, "add an attachment", |archive| {
            archive.attach(&mcap::Attachment {
                name,
                media_type,
                data: Cow::Borrowed(data),
                log_time,
                create_time,
            })
        })
    }

    /// Finalize and atomically publish path outputs. Successful finish is idempotent.
    fn finish(&self, python: Python<'_>) -> PyResult<()> {
        let mut state = self.state()?;
        let active = match std::mem::replace(&mut *state, State::Finalizing) {
            State::Active(active) => active,
            previous => {
                *state = previous;
                return if matches!(*state, State::Finished) {
                    Ok(())
                } else {
                    Err(state.inactive("finish"))
                };
            }
        };
        drop(state);
        let result = python.detach(move || active.finish());
        let final_state = if result.is_ok() {
            State::Finished
        } else {
            State::Failed
        };
        *self
            .state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("writer lock poisoned"))? = final_state;
        result
    }

    /// Abandon the write and delete only the unpublished temporary file.
    fn abort(&self) -> PyResult<()> {
        let mut state = self.state()?;
        match *state {
            State::Finalizing => Err(state.inactive("abort")),
            State::Active(_) => {
                *state = State::Aborted;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __exit__(
        &self,
        python: Python<'_>,
        exc_type: &Bound<'_, PyAny>,
        _exc: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        if exc_type.is_none() {
            self.finish(python)
        } else {
            self.abort()
        }
    }
}
