//! Seekable, bounded reads of a channel in MCAP log-time order.
pub mod camera;
mod chunk;
mod joint_state;
pub use joint_state::JointStateChannel;
#[cfg(test)]
mod tests;
use mcap::{
    Summary,
    records::{MessageHeader, Record, op},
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
    reader.finish().ok_or(ReadError::Invalid(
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

type Position = (u64, u64);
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

    fn record(
        &mut self,
        offset: u64,
        checksum: Option<&mut crc32fast::Hasher>,
    ) -> Result<(u8, Vec<u8>)> {
        if offset >= self.length {
            return Err(ReadError::Invalid("record outside file"));
        }
        let (opcode, size) = envelope(&mut self.file, self.length - offset, self.limit)?;
        let mut body = vec![0; size];
        self.file.read_exact(&mut body)?;
        if opcode != op::DATA_END
            && let Some(checksum) = checksum
        {
            checksum.update(&[opcode]);
            checksum.update(&(size as u64).to_le_bytes());
            checksum.update(&body);
        }
        Ok((opcode, body))
    }

    fn sequential(&mut self, channel: u16, window: &RangeInclusive<u64>) -> Result<Vec<Position>> {
        let mut checksum = crc32fast::Hasher::new();
        checksum.update(mcap::MAGIC);
        let mut offset = self.file.seek(SeekFrom::Start(mcap::MAGIC.len() as u64))?;
        let mut positions = Vec::new();
        loop {
            let (opcode, body) = self.record(offset, Some(&mut checksum))?;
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
                        positions.push((header.message_start_time, offset));
                    }
                    Record::Message { header, .. }
                        if header.channel_id == channel && window.contains(&header.log_time) =>
                    {
                        positions.push((header.log_time, offset));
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
            let mut seen = HashSet::new();
            let mut positions = Vec::new();
            for index in &self.summary.chunk_indexes {
                if !index.message_index_offsets.is_empty()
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
                    positions.push((index.message_start_time, index.chunk_start_offset));
                }
            }
            positions
        };
        positions.sort_unstable();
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
        offset: u64,
        record_offset: usize,
        header: MessageHeader,
        data: &[u8],
    ) -> Result<()> {
        if header.channel_id == self.channel && self.window.contains(&header.log_time) {
            let bytes = buffered_message_bytes(data);
            if bytes > self.recording.limit - self.buffered_bytes {
                return Err(ReadError::BufferLimit(
                    "overlapping chunks exceed the chunk byte limit",
                ));
            }
            self.buffered_bytes += bytes;
            self.pending.insert(
                (header.log_time, offset, record_offset),
                (header, data.to_vec()),
            );
        }
        Ok(())
    }

    fn load(&mut self, offset: u64) -> Result<()> {
        self.recording.file.seek(SeekFrom::Start(offset))?;
        let (opcode, body) = self.recording.record(offset, None)?;
        if !matches!(opcode, op::MESSAGE | op::CHUNK) {
            return Err(ReadError::Invalid("expected a chunk or message"));
        }
        match mcap::parse_record(opcode, &body)? {
            Record::Message { header, data } => self.enqueue(offset, 0, header, &data)?,
            Record::Chunk { header, data } => {
                let unpacked = chunk::unpack(&header, &data, self.recording.limit)?;
                let mut records = unpacked.as_slice();
                while !records.is_empty() {
                    let record_offset = unpacked.len() - records.len();
                    let remaining = records.len() as u64;
                    let (opcode, size) = envelope(&mut records, remaining, self.recording.limit)?;
                    let (body, rest) = records.split_at(size);
                    records = rest;
                    if opcode == op::MESSAGE
                        && let Record::Message { header, data } = mcap::parse_record(opcode, body)?
                    {
                        self.enqueue(offset, record_offset, header, &data)?;
                    }
                }
            }
            _ => return Err(ReadError::Invalid("expected a chunk or message")),
        }
        Ok(())
    }

    /// Hold overlapping chunks only until no unread chunk can precede the next message.
    fn read_next(&mut self) -> Result<Option<BufferedMessage>> {
        while let Some(&(start, offset)) = self.positions.as_slice().first() {
            if self
                .pending
                .first_key_value()
                .is_some_and(|(&(time, ..), _)| time < start)
            {
                break;
            }
            self.positions.next();
            self.load(offset)?;
        }
        Ok(self.pending.pop_first().map(|(_, message)| {
            self.buffered_bytes -= buffered_message_bytes(&message.1);
            message
        }))
    }
}
