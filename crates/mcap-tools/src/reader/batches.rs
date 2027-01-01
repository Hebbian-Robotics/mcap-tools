//! Streaming per-channel batches from a seekable MCAP chunk index.
use super::{Position, ReadError, ReadState, Recording, Result};
use mcap::records::{ChunkIndex, MessageHeader};
use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashMap, HashSet, VecDeque, binary_heap::PeekMut, hash_map::Entry},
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
    fn resolve(self, summary: &mcap::Summary) -> BatchPlan {
        let channel_ids = match self.channel_ids {
            Some(mut ids) => {
                ids.retain(|id| {
                    summary.channels.get(id).is_some_and(|channel| {
                        self.topics
                            .as_ref()
                            .is_none_or(|topics| topics.contains(&channel.topic))
                    })
                });
                Some(ids)
            }
            None => self.topics.map(|topics| {
                summary
                    .channels
                    .iter()
                    .filter_map(|(&id, channel)| topics.contains(&channel.topic).then_some(id))
                    .collect()
            }),
        };
        BatchPlan {
            channel_ids,
            start_ns: self.start_ns,
            end_ns: self.end_ns,
            max_messages: self.max_messages,
            max_bytes: self.max_bytes,
            validate_crcs: self.validate_crcs,
        }
    }
}

struct BatchPlan {
    channel_ids: Option<HashSet<u16>>,
    start_ns: u64,
    end_ns: Option<u64>,
    max_messages: usize,
    max_bytes: usize,
    validate_crcs: bool,
}

impl BatchPlan {
    fn includes_time(&self, time: u64) -> bool {
        self.start_ns <= time && self.end_ns.is_none_or(|end| time < end)
    }

    fn includes_message(&self, header: &MessageHeader) -> bool {
        self.includes_time(header.log_time)
            && self
                .channel_ids
                .as_ref()
                .is_none_or(|ids| ids.contains(&header.channel_id))
    }

    fn includes_chunk(&self, index: &ChunkIndex, prune_channels: bool) -> bool {
        self.includes_time(index.message_start_time.max(self.start_ns))
            && index.message_end_time >= self.start_ns
            && self.channel_ids.as_ref().is_none_or(|ids| {
                !prune_channels
                    || index.message_index_offsets.is_empty()
                    || index
                        .message_index_offsets
                        .keys()
                        .any(|id| ids.contains(id))
            })
    }
}

/// Choose the final storage for payloads before the chunk buffer is reused.
/// The callback runs once per chunk so bindings can attach to a runtime once.
pub trait PayloadStorage {
    type Bytes: AsRef<[u8]>;
    fn with_copier<T>(visit: impl FnOnce(&dyn Fn(&[u8]) -> Self::Bytes) -> T) -> T;
}

pub struct OwnedBytes;

impl PayloadStorage for OwnedBytes {
    type Bytes = Vec<u8>;

    fn with_copier<T>(visit: impl FnOnce(&dyn Fn(&[u8]) -> Self::Bytes) -> T) -> T {
        visit(&<[u8]>::to_vec)
    }
}

/// The default Rust batch owns one byte vector per message.
pub type MessageBatch = ChannelBatch<Vec<u8>>;

#[derive(Default)]
pub struct ChannelBatch<Payload> {
    pub channel_id: u16,
    pub topic: String,
    pub log_times: Vec<u64>,
    pub publish_times: Vec<u64>,
    pub payloads: Vec<Payload>,
    payload_bytes: usize,
}

pub struct BatchReader<Storage: PayloadStorage = OwnedBytes>(ReadState<Box<BatchCursor<Storage>>>);

// Only each active chunk's first remaining message competes for the next
// output slot. A stable sort preserves file order within a chunk.
struct ChunkMessages<Payload> {
    offset: u64,
    head: (MessageHeader, Payload),
    rest: std::vec::IntoIter<(MessageHeader, Payload)>,
}

impl<Payload> ChunkMessages<Payload> {
    fn order(&self) -> (u64, u64) {
        (self.head.0.log_time, self.offset)
    }

    fn take_head(mut chunk: PeekMut<'_, Reverse<Self>>) -> (MessageHeader, Payload) {
        match chunk.0.rest.next() {
            Some(next) => std::mem::replace(&mut chunk.0.head, next),
            None => PeekMut::pop(chunk).0.head,
        }
    }
}

impl<Payload> PartialEq for ChunkMessages<Payload> {
    fn eq(&self, other: &Self) -> bool {
        self.order() == other.order()
    }
}

impl<Payload> Eq for ChunkMessages<Payload> {}

impl<Payload> PartialOrd for ChunkMessages<Payload> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<Payload> Ord for ChunkMessages<Payload> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order().cmp(&other.order())
    }
}

struct BatchCursor<Storage: PayloadStorage> {
    recording: Recording,
    buffers: super::ChunkBuffers,
    plan: BatchPlan,
    chunks: std::vec::IntoIter<ChunkIndex>,
    pending: BinaryHeap<Reverse<ChunkMessages<Storage::Bytes>>>,
    batches: HashMap<u16, ChannelBatch<Storage::Bytes>>,
    pending_order: VecDeque<u16>,
}

impl Recording {
    /// Return None before streaming if the summary cannot select all messages
    /// reliably, or if a set of overlapping chunks exceeds the read limit.
    #[must_use]
    pub fn batches(self, options: BatchOptions) -> Option<BatchReader> {
        self.batches_with::<OwnedBytes>(options)
    }

    /// Materialize each selected payload directly into the consumer's storage.
    pub fn batches_with<Storage: PayloadStorage>(
        mut self,
        options: BatchOptions,
    ) -> Option<BatchReader<Storage>> {
        self.validate_chunk_indexes()?;
        let plan = options.resolve(&self.summary);
        if plan.channel_ids.as_ref().is_some_and(HashSet::is_empty) {
            return Some(BatchReader(ReadState::Exhausted));
        }
        let prune_channels = plan.channel_ids.is_some() && self.can_prune_channels();
        let mut chunks = std::mem::take(&mut self.summary.chunk_indexes);
        chunks.retain(|index| plan.includes_chunk(index, prune_channels));
        chunks.sort_unstable_by_key(chunk_order);
        if !fits_window(&chunks, self.limit as u64) {
            return None;
        }
        Some(BatchReader(ReadState::Reading(Box::new(BatchCursor {
            recording: self,
            buffers: super::ChunkBuffers::default(),
            plan,
            chunks: chunks.into_iter(),
            pending: BinaryHeap::new(),
            batches: HashMap::new(),
            pending_order: VecDeque::new(),
        }))))
    }
}

fn chunk_order(index: &ChunkIndex) -> (u64, u64) {
    Position::from(index).order()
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

impl<Storage: PayloadStorage> BatchReader<Storage> {
    /// Each full batch is emitted immediately. Remaining batches follow in
    /// the order of their first pending message. A read error ends the stream.
    pub fn next_batch(&mut self) -> Result<Option<ChannelBatch<Storage::Bytes>>> {
        self.0.next(BatchCursor::read_next)
    }
}

impl<Storage: PayloadStorage> BatchCursor<Storage> {
    fn load(&mut self, index: &ChunkIndex) -> Result<()> {
        let position = Position::from(index);
        let offset = position.offset;
        let unpacked =
            self.recording
                .read_chunk(offset, self.plan.validate_crcs, &mut self.buffers)?;
        if unpacked.len() as u64 != index.uncompressed_size {
            return Err(ReadError::Invalid("chunk size disagrees with its index"));
        }
        let mut messages = Vec::new();
        Storage::with_copier(|copy_payload| {
            self.recording.visit_chunk_messages(
                unpacked,
                self.plan.validate_crcs,
                |header, data| {
                    position.check_time(header.log_time)?;
                    if self.plan.includes_message(&header) {
                        messages.push((header, copy_payload(data)));
                    }
                    Ok(())
                },
            )
        })?;
        messages.sort_by_key(|(header, _)| header.log_time);
        let mut rest = messages.into_iter();
        if let Some(head) = rest.next() {
            self.pending
                .push(Reverse(ChunkMessages { offset, head, rest }));
        }
        Ok(())
    }

    fn read_next(&mut self) -> Result<Option<ChannelBatch<Storage::Bytes>>> {
        loop {
            // A later chunk at the same timestamp cannot precede this message.
            // Let callers consume the valid prefix even if that chunk is damaged.
            if let Some(next) = self.chunks.as_slice().first()
                && self
                    .pending
                    .peek()
                    .is_none_or(|Reverse(chunk)| chunk_order(next) < chunk.order())
                && let Some(chunk) = self.chunks.next()
            {
                self.load(&chunk)?;
                continue;
            }
            let Some(chunk) = self.pending.peek_mut() else {
                return Ok(self
                    .pending_order
                    .pop_front()
                    .and_then(|id| self.batches.remove(&id)));
            };
            let (header, payload) = ChunkMessages::take_head(chunk);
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
                    entry.insert(ChannelBatch {
                        channel_id,
                        topic: channel.topic.clone(),
                        log_times: Vec::new(),
                        publish_times: Vec::new(),
                        payloads: Vec::new(),
                        payload_bytes: 0,
                    })
                }
            };
            batch.log_times.push(header.log_time);
            batch.publish_times.push(header.publish_time);
            batch.payload_bytes += payload.as_ref().len();
            batch.payloads.push(payload);
            if batch.payloads.len() >= self.plan.max_messages
                || batch.payload_bytes >= self.plan.max_bytes
            {
                self.pending_order.retain(|&id| id != channel_id);
                return Ok(self.batches.remove(&channel_id));
            }
        }
    }
}
