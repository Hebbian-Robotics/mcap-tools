//! Streaming per-channel batches from a seekable MCAP chunk index.
use super::{
    BufferedMessage, MessageOrder, ReadError, ReadState, Recording, Result, visit_chunk_records,
};
use mcap::records::{ChunkIndex, Record, op};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque, hash_map::Entry},
};

pub struct BatchOptions {
    pub topics: Option<HashSet<String>>,
    pub channel_ids: Option<HashSet<u16>>,
    pub start_ns: u64,
    pub end_ns: Option<u64>,
    pub max_messages: usize,
    pub max_bytes: usize,
    pub validate_crcs: bool,
}

impl BatchOptions {
    fn includes_time(&self, time: u64) -> bool {
        self.start_ns <= time && self.end_ns.is_none_or(|end| time < end)
    }

    fn includes_chunk(&self, index: &ChunkIndex) -> bool {
        self.includes_time(index.message_start_time.max(self.start_ns))
            && index.message_end_time >= self.start_ns
            && self.channel_ids.as_ref().is_none_or(|ids| {
                !ids.is_empty()
                    && (index.message_index_offsets.is_empty()
                        || index
                            .message_index_offsets
                            .keys()
                            .any(|id| ids.contains(id)))
            })
    }
}

#[derive(Default)]
pub struct MessageBatch {
    pub channel_id: u16,
    pub topic: String,
    pub log_times: Vec<u64>,
    pub publish_times: Vec<u64>,
    pub payloads: Vec<Vec<u8>>,
    payload_bytes: usize,
}

pub struct BatchReader(ReadState<Box<BatchCursor>>);

struct BatchCursor {
    recording: Recording,
    buffers: super::ChunkBuffers,
    options: BatchOptions,
    chunks: std::vec::IntoIter<ChunkIndex>,
    messages: BTreeMap<MessageOrder, BufferedMessage>,
    batches: HashMap<u16, MessageBatch>,
    pending_order: VecDeque<u16>,
}

impl Recording {
    /// Return None before streaming if the summary cannot select all messages
    /// reliably, or if a set of overlapping chunks exceeds the read limit.
    pub fn batches(mut self, mut options: BatchOptions) -> Option<BatchReader> {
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
        let mut chunks = std::mem::take(&mut summary.chunk_indexes);
        chunks.sort_unstable_by_key(|index| index.chunk_start_offset);
        let mut previous_end = mcap::MAGIC.len() as u64;
        for index in &chunks {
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
        // A chunk may have no message indexes. Resolve absent channels
        // here so an empty selection never reads unrelated chunks.
        if options.topics.is_some() || options.channel_ids.is_some() {
            let topics = options.topics.take();
            let ids = options
                .channel_ids
                .get_or_insert_with(|| summary.channels.keys().copied().collect());
            ids.retain(|id| {
                summary.channels.get(id).is_some_and(|channel| {
                    topics
                        .as_ref()
                        .is_none_or(|names| names.contains(&channel.topic))
                })
            });
        }
        chunks.retain(|index| options.includes_chunk(index));
        chunks.sort_unstable_by_key(|index| (index.message_start_time, index.chunk_start_offset));
        if !fits_window(&chunks, self.limit as u64) {
            return None;
        }
        Some(BatchReader(ReadState::Reading(Box::new(BatchCursor {
            recording: self,
            buffers: super::ChunkBuffers::default(),
            options,
            chunks: chunks.into_iter(),
            messages: BTreeMap::new(),
            batches: HashMap::new(),
            pending_order: VecDeque::new(),
        }))))
    }
}

// Charge entire uncompressed chunks, including record headers and empty messages.
// Closed time intervals overlap even when only their endpoints coincide.
fn fits_window(chunks: &[ChunkIndex], limit: u64) -> bool {
    let mut active = BinaryHeap::new();
    let mut available = limit;
    for chunk in chunks {
        while let Some(&Reverse((end, size))) = active.peek() {
            if end >= chunk.message_start_time {
                break;
            }
            available += size;
            active.pop();
        }
        if chunk.chunk_length.saturating_sub(9) > limit
            || chunk.uncompressed_size > available
            || !matches!(chunk.compression.as_str(), "" | "lz4" | "zstd")
        {
            return false;
        }
        available -= chunk.uncompressed_size;
        active.push(Reverse((chunk.message_end_time, chunk.uncompressed_size)));
    }
    true
}

impl BatchReader {
    /// Each full batch is emitted immediately. Remaining batches follow in
    /// the order of their first pending message. A read error ends the stream.
    pub fn next_batch(&mut self) -> Result<Option<MessageBatch>> {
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

impl BatchCursor {
    fn load(&mut self, index: &ChunkIndex) -> Result<()> {
        let offset = index.chunk_start_offset;
        let unpacked =
            self.recording
                .read_chunk(offset, self.options.validate_crcs, &mut self.buffers)?;
        if unpacked.len() as u64 != index.uncompressed_size {
            return Err(ReadError::Invalid("chunk size disagrees with its index"));
        }
        visit_chunk_records(unpacked, self.recording.limit, |position, opcode, body| {
            if opcode != op::MESSAGE {
                return Ok(());
            }
            let Record::Message { header, data } = mcap::parse_record(opcode, body)? else {
                return Err(ReadError::Invalid("expected a message"));
            };
            if !(index.message_start_time..=index.message_end_time).contains(&header.log_time)
                || !self
                    .recording
                    .summary
                    .channels
                    .contains_key(&header.channel_id)
            {
                return Err(ReadError::Invalid("message disagrees with the summary"));
            }
            if self.options.includes_time(header.log_time)
                && self
                    .options
                    .channel_ids
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&header.channel_id))
            {
                self.messages.insert(
                    (header.log_time, offset, position),
                    (header, data.into_owned()),
                );
            }
            Ok(())
        })
    }

    fn read_next(&mut self) -> Result<Option<MessageBatch>> {
        loop {
            // Load ties before emitting so file position decides their order.
            if let Some(next) = self.chunks.as_slice().first()
                && self
                    .messages
                    .first_key_value()
                    .is_none_or(|(&(time, ..), _)| next.message_start_time <= time)
                && let Some(chunk) = self.chunks.next()
            {
                self.load(&chunk)?;
                continue;
            }
            let Some((_, (header, payload))) = self.messages.pop_first() else {
                return Ok(self
                    .pending_order
                    .pop_front()
                    .and_then(|id| self.batches.remove(&id)));
            };
            let channel_id = header.channel_id;
            let batch = match self.batches.entry(channel_id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let channel = self
                        .recording
                        .summary
                        .channels
                        .get(&channel_id)
                        .ok_or(ReadError::Invalid("channel missing from summary"))?;
                    self.pending_order.push_back(channel_id);
                    entry.insert(MessageBatch {
                        channel_id,
                        topic: channel.topic.clone(),
                        ..MessageBatch::default()
                    })
                }
            };
            batch.log_times.push(header.log_time);
            batch.publish_times.push(header.publish_time);
            batch.payload_bytes += payload.len();
            batch.payloads.push(payload);
            if batch.payloads.len() >= self.options.max_messages
                || batch.payload_bytes >= self.options.max_bytes
            {
                self.pending_order.retain(|&id| id != channel_id);
                return Ok(self.batches.remove(&channel_id));
            }
        }
    }
}
