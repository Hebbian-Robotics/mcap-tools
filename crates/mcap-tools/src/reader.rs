//! Seekable MCAP reads and chunk integrity checks.
pub mod batches;
pub mod camera;
mod chunk;
pub mod integrity;
mod joint_state;
mod timestamps;
pub use joint_state::JointStateChannel;
pub use timestamps::TimestampIndex;
#[cfg(test)]
mod tests;
use mcap::{
    Summary,
    records::{ChunkIndex, MessageHeader, Record, op},
    sans_io::summary_reader::{SummaryReadEvent, SummaryReader, SummaryReaderOptions},
};
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    ops::RangeInclusive,
    path::Path,
};

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("reader cannot resume after failure")]
    Failed,
    #[error("Unsupported MCAP layout: {0}")]
    Unsupported(&'static str),
    #[error("Invalid MCAP recording: {0}")]
    Invalid(&'static str),
    #[error("{0}")]
    BufferLimit(&'static str),
    #[error("Invalid MCAP recording: {0}")]
    Format(#[from] mcap::McapError),
    #[error("Invalid MCAP recording: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Timing(#[from] crate::video_timing::TimingError),
    #[error(transparent)]
    Image(#[from] framekit::image::ImageError),
    #[error(transparent)]
    Video(#[from] framekit::h264::access_units::AccessUnitError),
    #[error(transparent)]
    Message(#[from] crate::messages::MessageError),
    #[error("{0}")]
    Camera(&'static str),
}
type Result<T> = std::result::Result<T, ReadError>;

enum ReadState<T> {
    Reading(T),
    Exhausted,
    Failed,
}

pub struct Recording {
    file: BufReader<File>,
    length: u64,
    limit: usize,
    summary: Summary,
}

fn summary(file: &mut BufReader<File>, length: u64, limit: usize) -> Result<Summary> {
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    if magic != mcap::MAGIC {
        return Err(ReadError::Invalid("missing MCAP magic"));
    }
    let mut reader = SummaryReader::new_with_options(
        SummaryReaderOptions::default()
            .with_file_size(length)
            .with_record_length_limit(limit),
    );
    while let Some(event) = reader.next_event() {
        match event? {
            SummaryReadEvent::SeekRequest(to) => reader.notify_seeked(file.seek(to)?),
            SummaryReadEvent::ReadRequest(needed) => {
                let count = file.read(reader.insert(needed.min(65536)))?;
                if count == 0 {
                    return Err(ReadError::Invalid("truncated summary"));
                }
                reader.notify_read(count);
            }
        }
    }
    reader.finish().ok_or(ReadError::Unsupported(
        "channel reads require an indexed MCAP file",
    ))
}

// Validate the record envelope before allocating. MCAP parses the body itself.
fn envelope(source: &mut impl Read, remaining: u64, limit: usize) -> Result<(u8, usize)> {
    let mut opcode = [0];
    let mut length = [0; 8];
    source.read_exact(&mut opcode)?;
    source.read_exact(&mut length)?;
    let size = u64::from_le_bytes(length);
    if size > limit as u64 {
        return Err(ReadError::BufferLimit(
            "MCAP record exceeds the chunk byte limit",
        ));
    }
    if size > remaining.saturating_sub(9) {
        return Err(ReadError::Invalid("truncated record"));
    }
    Ok((
        opcode[0],
        usize::try_from(size).map_err(|_| ReadError::Invalid("record too large"))?,
    ))
}

fn visit_chunk_records(
    unpacked: &[u8],
    limit: usize,
    mut visit: impl FnMut(usize, u8, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut records = unpacked;
    while !records.is_empty() {
        let record_offset = unpacked.len() - records.len();
        let remaining = records.len() as u64;
        let (opcode, size) = envelope(&mut records, remaining, limit)?;
        let (body, rest) = records.split_at(size);
        visit(record_offset, opcode, body)?;
        records = rest;
    }
    Ok(())
}

// Reuse both allocations across independent chunks, including in a pure
// integrity scan where no payload outlives its chunk.
#[derive(Default)]
struct ChunkBuffers {
    record: Vec<u8>,
    unpacked: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Position {
    offset: u64,
    start: u64,
    end: u64,
}

impl From<&ChunkIndex> for Position {
    fn from(index: &ChunkIndex) -> Self {
        Self {
            offset: index.chunk_start_offset,
            start: index.message_start_time,
            end: index.message_end_time,
        }
    }
}

impl Position {
    fn order(self) -> (u64, u64) {
        (self.start, self.offset)
    }

    fn check_time(self, time: u64) -> Result<()> {
        if !(self.start..=self.end).contains(&time) {
            return Err(ReadError::Invalid(
                "message disagrees with chunk time bounds",
            ));
        }
        Ok(())
    }
}

impl Recording {
    pub fn open(path: impl AsRef<Path>, maximum_chunk_bytes: usize) -> Result<Self> {
        let mut file = BufReader::new(File::open(path)?);
        let length = file.get_ref().metadata()?.len();
        let summary = summary(&mut file, length, maximum_chunk_bytes)?;
        Ok(Self {
            file,
            length,
            limit: maximum_chunk_bytes,
            summary,
        })
    }
    #[must_use]
    pub fn summary(&self) -> &Summary {
        &self.summary
    }

    // Check summary counts and physical extents once before trusting a chunk
    // selection. Time ranges may overlap, file locations may not.
    fn validate_chunk_indexes(&mut self) -> Option<()> {
        let summary = &mut self.summary;
        let stats = summary.stats.as_ref()?;
        if summary.chunk_indexes.is_empty()
            || summary.chunk_indexes.len() != stats.chunk_count as usize
            || summary.channels.len() != stats.channel_count as usize
            || summary.schemas.len() != usize::from(stats.schema_count)
            || stats
                .channel_message_counts
                .keys()
                .any(|id| !summary.channels.contains_key(id))
            || stats
                .channel_message_counts
                .values()
                .copied()
                .try_fold(0_u64, u64::checked_add)?
                != stats.message_count
        {
            return None;
        }
        let chunks = &mut summary.chunk_indexes;
        chunks.sort_unstable_by_key(|index| index.chunk_start_offset);
        let mut previous_end = mcap::MAGIC.len() as u64;
        for index in chunks {
            let start = index.chunk_start_offset;
            let end = start.checked_add(index.chunk_length)?;
            if start < previous_end
                || end > self.length
                || index
                    .compressed_data_offset()
                    .ok()?
                    .checked_add(index.compressed_size)?
                    != end
                || index.message_start_time > index.message_end_time
                || index
                    .message_index_offsets
                    .keys()
                    .any(|id| !summary.channels.contains_key(id))
            {
                return None;
            }
            previous_end = end.checked_add(index.message_index_length)?;
            if previous_end > self.length {
                return None;
            }
        }
        Some(())
    }

    // Each channel in a chunk index has at least one message there. If the
    // summary contradicts that bound, keep time pruning and filter by the
    // actual message headers instead. An unindexed chunk can hide any ID.
    fn can_prune_channels(&self) -> bool {
        let Some(stats) = &self.summary.stats else {
            return true;
        };
        let mut indexed_chunks = BTreeMap::<u16, u64>::new();
        let mut fully_indexed = true;
        for chunk in &self.summary.chunk_indexes {
            fully_indexed &= !chunk.message_index_offsets.is_empty();
            for &channel in chunk.message_index_offsets.keys() {
                let count = indexed_chunks.entry(channel).or_default();
                *count += 1;
                if *count
                    > stats
                        .channel_message_counts
                        .get(&channel)
                        .copied()
                        .unwrap_or(0)
                {
                    return false;
                }
            }
        }
        !fully_indexed
            || stats
                .channel_message_counts
                .iter()
                .all(|(channel, &messages)| messages == 0 || indexed_chunks.contains_key(channel))
    }

    fn record(
        &mut self,
        offset: u64,
        checksum: Option<&mut crc32fast::Hasher>,
        body: &mut Vec<u8>,
    ) -> Result<u8> {
        if offset >= self.length {
            return Err(ReadError::Invalid("record outside file"));
        }
        let (opcode, size) = envelope(&mut self.file, self.length - offset, self.limit)?;
        body.resize(size, 0);
        self.file.read_exact(body)?;
        if opcode != op::DATA_END
            && let Some(checksum) = checksum
        {
            checksum.update(&[opcode]);
            checksum.update(&(size as u64).to_le_bytes());
            checksum.update(body);
        }
        Ok(opcode)
    }

    // Seek by index, but read the original chunk header. The index does not
    // contain the CRC and cannot establish the size or codec of the payload.
    fn read_chunk<'a>(
        &mut self,
        offset: u64,
        validate_crcs: bool,
        buffers: &'a mut ChunkBuffers,
    ) -> Result<&'a [u8]> {
        if offset >= self.length {
            return Err(ReadError::Invalid("chunk outside file"));
        }
        self.file.seek(SeekFrom::Start(offset))?;
        let opcode = self.record(offset, None, &mut buffers.record)?;
        if opcode != op::CHUNK {
            return Err(mcap::McapError::BadIndex.into());
        }
        let Record::Chunk { mut header, data } = mcap::parse_record(opcode, &buffers.record)?
        else {
            return Err(mcap::McapError::BadIndex.into());
        };
        match header.compression.as_str() {
            "zstd" => {
                // Streaming decoders concatenate frames, while single-frame
                // readers may validate a different set of uncompressed bytes.
                let compressed_size = zstd::zstd_safe::find_frame_compressed_size(&data)
                    .map_err(|_| ReadError::Invalid("invalid zstd chunk"))?;
                if compressed_size != data.len()
                    || !data.starts_with(&zstd::zstd_safe::MAGICNUMBER.to_le_bytes())
                {
                    return Err(ReadError::Unsupported("expected a single zstd frame"));
                }
            }
            "" | "lz4" => {}
            _ => return Err(ReadError::Unsupported("unknown chunk compression")),
        }
        if !validate_crcs {
            header.uncompressed_crc = 0;
        }
        chunk::unpack(&header, data, self.limit, &mut buffers.unpacked).map_err(|error| {
            match error {
                // The codecs implement Read over in-memory bytes. These errors
                // describe malformed data, never an I/O failure on the recording.
                ReadError::Io(_) => ReadError::Invalid("chunk decompression failed"),
                other => other,
            }
        })
    }

    fn sequential(&mut self, channel: u16, window: &RangeInclusive<u64>) -> Result<Vec<Position>> {
        let mut checksum = crc32fast::Hasher::new();
        checksum.update(mcap::MAGIC);
        let mut offset = self.file.seek(SeekFrom::Start(mcap::MAGIC.len() as u64))?;
        let mut positions = Vec::new();
        let mut body = Vec::new();
        loop {
            let opcode = self.record(offset, Some(&mut checksum), &mut body)?;
            if matches!(opcode, op::CHUNK | op::MESSAGE | op::DATA_END) {
                match mcap::parse_record(opcode, &body)? {
                    Record::DataEnd(end) => {
                        if end.data_section_crc != 0 && end.data_section_crc != checksum.finalize()
                        {
                            return Err(ReadError::Invalid("MCAP data section CRC mismatch"));
                        }
                        return Ok(positions);
                    }
                    Record::Chunk { header, .. }
                        if header.message_start_time <= *window.end()
                            && header.message_end_time >= *window.start() =>
                    {
                        positions.push(Position {
                            offset,
                            start: header.message_start_time,
                            end: header.message_end_time,
                        });
                    }
                    Record::Message { header, .. }
                        if header.channel_id == channel && window.contains(&header.log_time) =>
                    {
                        positions.push(Position {
                            offset,
                            start: header.log_time,
                            end: header.log_time,
                        });
                    }
                    _ => {}
                }
            }
            offset += 9 + body.len() as u64;
        }
    }

    /// Read an inclusive time range. Equal timestamps retain record arrival order.
    pub fn channel(mut self, channel: u16, window: RangeInclusive<u64>) -> Result<ChannelReader> {
        let mut positions = if self.summary.chunk_indexes.is_empty() {
            self.sequential(channel, &window)?
        } else {
            let prune_channels = self.can_prune_channels();
            let mut seen = HashSet::new();
            let mut positions = Vec::new();
            for index in &self.summary.chunk_indexes {
                if prune_channels
                    && !index.message_index_offsets.is_empty()
                    && !index.message_index_offsets.contains_key(&channel)
                {
                    continue;
                }
                if !seen.insert(index.chunk_start_offset) {
                    return Err(ReadError::Invalid(
                        "MCAP chunk index lists a chunk more than once",
                    ));
                }
                if index.message_start_time <= *window.end()
                    && index.message_end_time >= *window.start()
                {
                    positions.push(Position::from(index));
                }
            }
            positions
        };
        positions.sort_unstable_by_key(|position| position.order());
        self.summary = Summary::default();
        let cursor = ChannelCursor {
            recording: self,
            channel,
            window,
            positions: positions.into_iter(),
            pending: BTreeMap::new(),
            buffered_bytes: 0,
        };
        Ok(ChannelReader(ReadState::Reading(Box::new(cursor))))
    }
}

pub struct ChannelReader(ReadState<Box<ChannelCursor>>);

impl ChannelReader {
    /// Return the next message, or `None` at the end of the selected range.
    /// An error may leave a partially read chunk. Discard it and fail every retry.
    pub fn next_message(&mut self) -> Result<Option<(MessageHeader, Vec<u8>)>> {
        let result = match &mut self.0 {
            ReadState::Reading(cursor) => cursor.read_next(),
            ReadState::Exhausted => return Ok(None),
            ReadState::Failed => return Err(ReadError::Failed),
        };
        match &result {
            Ok(Some(_)) => {}
            Ok(None) => self.0 = ReadState::Exhausted,
            Err(_) => self.0 = ReadState::Failed,
        }
        result
    }
}

// Chunks load in minimum-time order, which can differ from file order.
// Break ties by file offset, then by record position within the chunk.
type MessageOrder = (u64, u64, usize);
type BufferedMessage = (MessageHeader, Vec<u8>);

// Charge each entry's ordering key and message fields, even for empty payloads.
// This bounds the entry count without depending on the tree's node layout.
fn buffered_message_bytes(payload: &[u8]) -> usize {
    size_of::<(MessageOrder, BufferedMessage)>() + payload.len()
}

struct ChannelCursor {
    recording: Recording,
    channel: u16,
    window: RangeInclusive<u64>,
    positions: std::vec::IntoIter<Position>,
    pending: BTreeMap<MessageOrder, BufferedMessage>,
    buffered_bytes: usize,
}

impl ChannelCursor {
    fn enqueue(
        &mut self,
        position: Position,
        record_offset: usize,
        header: MessageHeader,
        data: &[u8],
    ) -> Result<()> {
        position.check_time(header.log_time)?;
        if header.channel_id == self.channel && self.window.contains(&header.log_time) {
            let bytes = buffered_message_bytes(data);
            if bytes > self.recording.limit - self.buffered_bytes {
                return Err(ReadError::BufferLimit(
                    "overlapping chunks exceed the chunk byte limit",
                ));
            }
            self.buffered_bytes += bytes;
            self.pending.insert(
                (header.log_time, position.offset, record_offset),
                (header, data.to_vec()),
            );
        }
        Ok(())
    }

    fn load(&mut self, position: Position) -> Result<()> {
        let offset = position.offset;
        self.recording.file.seek(SeekFrom::Start(offset))?;
        let mut body = Vec::new();
        let opcode = self.recording.record(offset, None, &mut body)?;
        if !matches!(opcode, op::MESSAGE | op::CHUNK) {
            return Err(ReadError::Invalid("expected a chunk or message"));
        }
        match mcap::parse_record(opcode, &body)? {
            Record::Message { header, data } => self.enqueue(position, 0, header, &data)?,
            Record::Chunk { header, data } => {
                let mut unpacked = Vec::new();
                let records = chunk::unpack(&header, data, self.recording.limit, &mut unpacked)?;
                visit_chunk_records(
                    records,
                    self.recording.limit,
                    |record_offset, opcode, body| {
                        if opcode == op::MESSAGE
                            && let Record::Message { header, data } =
                                mcap::parse_record(opcode, body)?
                        {
                            self.enqueue(position, record_offset, header, &data)?;
                        }
                        Ok(())
                    },
                )?;
            }
            _ => return Err(ReadError::Invalid("expected a chunk or message")),
        }
        Ok(())
    }

    /// Hold overlapping chunks only until no unread chunk can precede the next message.
    fn read_next(&mut self) -> Result<Option<BufferedMessage>> {
        while let Some(&position) = self.positions.as_slice().first() {
            if self
                .pending
                .first_key_value()
                .is_some_and(|(&(time, offset, _), _)| (time, offset) < position.order())
            {
                break;
            }
            self.positions.next();
            self.load(position)?;
        }
        Ok(self.pending.pop_first().map(|(_, message)| {
            self.buffered_bytes -= buffered_message_bytes(&message.1);
            message
        }))
    }
}
