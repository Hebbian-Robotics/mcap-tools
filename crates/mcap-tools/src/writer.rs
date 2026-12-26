use mcap::{McapError, McapResult, Writer, records::MessageHeader};
use std::{
    collections::BTreeMap,
    io::{Seek, Write},
    num::NonZeroUsize,
    time::{Duration, Instant},
};

/// Buffering policy. Size counts serialized message bytes, including record headers.
#[derive(Clone)]
pub struct WriterOptions {
    pub chunk_size: usize,
    pub chunk_size_by_group: BTreeMap<String, usize>,
    /// Checked on each write. Call `flush` explicitly to persist idle groups.
    pub max_chunk_age: Option<Duration>,
    pub compression: Option<mcap::Compression>,
    pub library: String,
}

impl Default for WriterOptions {
    fn default() -> Self {
        Self {
            chunk_size: 1024 * 1024,
            chunk_size_by_group: BTreeMap::new(),
            max_chunk_age: None,
            compression: Some(mcap::Compression::Zstd),
            library: concat!("hebbian-mcap/", env!("CARGO_PKG_VERSION")).into(),
        }
    }
}

struct PendingMessage {
    header: MessageHeader,
    data: Vec<u8>,
}

struct PendingGroup {
    chunk_target: NonZeroUsize,
    chunk: Option<PendingChunk>,
}

struct PendingChunk {
    messages: Vec<PendingMessage>,
    bytes: usize,
    opened_at: Instant,
}

impl PendingChunk {
    fn is_due(&self, target: NonZeroUsize, maximum_age: Option<Duration>, now: Instant) -> bool {
        self.bytes > target.get()
            || maximum_age
                .is_some_and(|maximum_age| now.duration_since(self.opened_at) >= maximum_age)
    }
}

// Opcode, record length, channel ID, sequence, log time, and publish time.
const MESSAGE_RECORD_OVERHEAD: usize = 1 + 8 + 2 + 4 + 8 + 8;

// Buffering decisions depend only on submitted records, configuration and the
// timestamp supplied by the writer. The writer owns flushing to the archive.
struct ChunkBuffers {
    default_chunk_target: NonZeroUsize,
    chunk_targets_by_group: BTreeMap<String, NonZeroUsize>,
    max_chunk_age: Option<Duration>,
    groups: Vec<PendingGroup>,
    group_by_name: BTreeMap<String, usize>,
    group_by_channel: BTreeMap<u16, usize>,
}

impl ChunkBuffers {
    fn new(
        default_target: usize,
        targets_by_group: BTreeMap<String, usize>,
        max_chunk_age: Option<Duration>,
    ) -> McapResult<Self> {
        let parse_chunk_target = |size| {
            NonZeroUsize::new(size).ok_or_else(|| invalid_input("chunk sizes must be positive"))
        };
        let default_chunk_target = parse_chunk_target(default_target)?;
        let chunk_targets_by_group = targets_by_group
            .into_iter()
            .map(|(group, size)| Ok((group, parse_chunk_target(size)?)))
            .collect::<McapResult<_>>()?;
        Ok(Self {
            default_chunk_target,
            chunk_targets_by_group,
            max_chunk_age,
            groups: Vec::new(),
            group_by_name: BTreeMap::new(),
            group_by_channel: BTreeMap::new(),
        })
    }

    fn next_channel_id(&self) -> McapResult<u16> {
        u16::try_from(self.group_by_channel.len() + 1).map_err(|_| McapError::TooManyChannels)
    }

    fn register_channel(&mut self, channel_id: u16, group: &str) {
        let group_index = if let Some(&index) = self.group_by_name.get(group) {
            index
        } else {
            let index = self.groups.len();
            self.groups.push(PendingGroup {
                chunk_target: self
                    .chunk_targets_by_group
                    .get(group)
                    .copied()
                    .unwrap_or(self.default_chunk_target),
                chunk: None,
            });
            self.group_by_name.insert(group.to_owned(), index);
            index
        };
        self.group_by_channel.insert(channel_id, group_index);
    }

    fn push(
        &mut self,
        header: MessageHeader,
        data: &[u8],
        now: Instant,
    ) -> McapResult<impl Iterator<Item = PendingChunk> + '_> {
        let group_index =
            *self
                .group_by_channel
                .get(&header.channel_id)
                .ok_or(McapError::UnknownChannel(
                    header.sequence,
                    header.channel_id,
                ))?;
        let pending = self.groups[group_index]
            .chunk
            .get_or_insert_with(|| PendingChunk {
                messages: Vec::new(),
                bytes: 0,
                opened_at: now,
            });
        pending.bytes += data.len() + MESSAGE_RECORD_OVERHEAD;
        pending.messages.push(PendingMessage {
            header,
            data: data.to_vec(),
        });
        let maximum_age = self.max_chunk_age;
        let candidate_groups = if maximum_age.is_some() {
            &mut self.groups[..]
        } else {
            std::slice::from_mut(&mut self.groups[group_index])
        };
        Ok(candidate_groups.iter_mut().filter_map(move |group| {
            if group
                .chunk
                .as_ref()
                .is_some_and(|chunk| chunk.is_due(group.chunk_target, maximum_age, now))
            {
                group.chunk.take()
            } else {
                None
            }
        }))
    }

    fn take_chunks(&mut self) -> impl Iterator<Item = PendingChunk> + '_ {
        self.groups
            .iter_mut()
            .filter_map(|group| group.chunk.take())
    }
}

struct ActiveWriter<W: Write + Seek> {
    archive: Writer<W>,
    buffers: ChunkBuffers,
    topics: BTreeMap<u16, String>,
}

enum WriterState<W: Write + Seek> {
    Active(Box<ActiveWriter<W>>),
    Finished,
    Failed,
}

/// One MCAP stream with independent buffers for named channel groups.
///
/// Upstream owns all file-format serialization. The wrapper never mixes messages
/// from different groups in a chunk. Dropping abandons buffered messages: explicitly
/// call `finish` for a complete archive or `flush` for durable partial data.
pub struct GroupedWriter<W: Write + Seek> {
    state: WriterState<W>,
}

fn invalid_input(message: impl Into<String>) -> McapError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into()).into()
}

impl<W: Write + Seek> GroupedWriter<W> {
    pub fn new(output: W, options: WriterOptions) -> McapResult<Self> {
        let buffers = ChunkBuffers::new(
            options.chunk_size,
            options.chunk_size_by_group,
            options.max_chunk_age,
        )?;
        let writer = mcap::WriteOptions::new()
            .compression(options.compression)
            .library(&options.library)
            // Group buffers, rather than upstream, decide chunk boundaries.
            .chunk_size(None)
            .disable_seeking(true)
            .create(output)?;
        Ok(Self {
            state: WriterState::Active(Box::new(ActiveWriter {
                archive: writer,
                topics: BTreeMap::new(),
                buffers,
            })),
        })
    }

    /// A failed archive cannot accept more writes. Input validation errors
    /// that leave the archive usable do not count as failures.
    #[must_use]
    pub fn is_failed(&self) -> bool {
        matches!(self.state, WriterState::Failed)
    }

    fn active(&mut self) -> McapResult<&mut ActiveWriter<W>> {
        match &mut self.state {
            WriterState::Active(writer) => Ok(writer),
            WriterState::Finished | WriterState::Failed => {
                Err(McapError::AttemptedWriteAfterFailure)
            }
        }
    }

    fn abandon_writer(&mut self) {
        // Upstream's Drop auto-finishes. An aborted or failed archive must
        // never get a valid footer from an implicit finish.
        if let WriterState::Active(writer) = std::mem::replace(&mut self.state, WriterState::Failed)
        {
            let _ = writer.archive.into_inner();
        }
    }

    fn write_to_archive<T>(
        &mut self,
        write: impl FnOnce(&mut ActiveWriter<W>) -> McapResult<T>,
    ) -> McapResult<T> {
        let result = write(self.active()?);
        // These validation errors are returned before upstream writes bytes.
        if let Err(error) = &result
            && !matches!(
                error,
                McapError::UnknownSchema(..)
                    | McapError::UnknownChannel(..)
                    | McapError::TooManySchemas
                    | McapError::TooManyChannels
            )
        {
            self.abandon_writer();
        }
        result
    }

    pub fn add_schema(&mut self, name: &str, encoding: &str, data: &[u8]) -> McapResult<u16> {
        self.write_to_archive(|writer| writer.archive.add_schema(name, encoding, data))
    }

    pub fn add_channel(
        &mut self,
        schema_id: u16,
        topic: &str,
        encoding: &str,
        metadata: &BTreeMap<String, String>,
        group: &str,
    ) -> McapResult<u16> {
        // Explicit IDs preserve distinct registrations even when their metadata
        // matches; identical channels may intentionally belong to different groups.
        self.write_to_archive(|writer| {
            let channel_id = writer.buffers.next_channel_id()?;
            writer
                .archive
                .add_channel_with_id(channel_id, schema_id, topic, encoding, metadata)?;
            writer.buffers.register_channel(channel_id, group);
            writer.topics.insert(channel_id, topic.to_owned());
            Ok(channel_id)
        })
    }

    pub fn write_message(&mut self, header: MessageHeader, data: &[u8]) -> McapResult<()> {
        let now = Instant::now();
        self.write_to_archive(|writer| {
            for chunk in writer.buffers.push(header, data, now)? {
                Self::write_chunk(&mut writer.archive, chunk)?;
            }
            Ok(())
        })
    }

    /// Merge a complete batch by log time and topic, keeping input order on ties.
    /// The caller owns clock alignment and maps sources to registered output channels.
    pub fn write_merged<T: AsRef<[u8]>>(
        &mut self,
        mut messages: Vec<(MessageHeader, T)>,
    ) -> McapResult<()> {
        let topics = &self.active()?.topics;
        for (header, _) in &messages {
            if !topics.contains_key(&header.channel_id) {
                return Err(McapError::UnknownChannel(
                    header.sequence,
                    header.channel_id,
                ));
            }
        }
        messages.sort_by(|(left, _), (right, _)| {
            left.log_time
                .cmp(&right.log_time)
                .then_with(|| topics[&left.channel_id].cmp(&topics[&right.channel_id]))
        });
        for (header, payload) in messages {
            self.write_message(header, payload.as_ref())?;
        }
        Ok(())
    }

    fn write_chunk(archive: &mut Writer<W>, chunk: PendingChunk) -> McapResult<()> {
        for message in chunk.messages {
            archive.write_to_known_channel(&message.header, &message.data)?;
        }
        archive.flush()
    }

    pub fn write_metadata(&mut self, metadata: &mcap::records::Metadata) -> McapResult<()> {
        // Keep records after all messages submitted before them, and let pending
        // messages share the definitions chunk rather than emitting a metadata-only flush.
        self.flush()?;
        self.write_to_archive(|writer| writer.archive.write_metadata(metadata))
    }

    pub fn attach(&mut self, attachment: &mcap::Attachment<'_>) -> McapResult<()> {
        self.flush()?;
        self.write_to_archive(|writer| writer.archive.attach(attachment))
    }

    /// Flush waiting messages from every group, including groups below their target.
    pub fn flush(&mut self) -> McapResult<()> {
        self.write_to_archive(|writer| {
            for chunk in writer.buffers.take_chunks() {
                Self::write_chunk(&mut writer.archive, chunk)?;
            }
            writer.archive.flush()
        })
    }

    pub fn finish(&mut self) -> McapResult<()> {
        if matches!(self.state, WriterState::Finished) {
            return Ok(());
        }
        self.flush()?;
        let WriterState::Active(mut writer) =
            std::mem::replace(&mut self.state, WriterState::Failed)
        else {
            return Err(McapError::AttemptedWriteAfterFailure);
        };
        let finish_result = writer.archive.finish();
        // Upstream finish flushes the footer. Release the stream in both outcomes.
        let _ = writer.archive.into_inner();
        finish_result?;
        self.state = WriterState::Finished;
        Ok(())
    }
}

impl<W: Write + Seek> Drop for GroupedWriter<W> {
    fn drop(&mut self) {
        self.abandon_writer();
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "Unexpected writer or reader errors fail the test"
)]
mod tests {
    use super::*;
    use mcap::{
        read::{ChunkFlattener, Options},
        records::Record,
    };
    use std::io::Cursor;

    #[test]
    fn a_write_flushes_expired_chunks_from_other_groups() {
        let maximum_age = Duration::from_millis(20);
        let mut output = Cursor::new(Vec::new());
        let options = WriterOptions {
            max_chunk_age: Some(maximum_age),
            ..WriterOptions::default()
        };
        let mut writer = GroupedWriter::new(&mut output, options).unwrap();
        let [camera, telemetry] = ["camera", "telemetry"].map(|group| {
            writer
                .add_channel(0, group, "binary", &BTreeMap::new(), group)
                .unwrap()
        });
        let header = |channel_id| MessageHeader {
            channel_id,
            sequence: 0,
            log_time: 0,
            publish_time: 0,
        };
        writer.write_message(header(camera), b"frame").unwrap();
        std::thread::sleep(maximum_age);
        writer.write_message(header(telemetry), b"pose").unwrap();
        // Dropping abandons buffered messages, so the output holds only what age flushed.
        drop(writer);

        let messages: Vec<_> =
            ChunkFlattener::new_with_options(output.get_ref(), Options::IgnoreEndMagic.into())
                .unwrap()
                .filter_map(|record| match record.unwrap() {
                    Record::Message { header, data } => {
                        Some((header.channel_id, data.into_owned()))
                    }
                    _ => None,
                })
                .collect();
        assert_eq!(messages, [(camera, b"frame".to_vec())]);
    }
}
