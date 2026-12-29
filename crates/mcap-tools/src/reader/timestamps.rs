//! Read log times from complete message indexes without decoding payloads.
use super::{Recording, Result, envelope};
use mcap::{
    McapError::BadIndex,
    records::{ChunkIndex, MessageIndexEntry, op},
};
use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
};

const MAX_INDEX_BYTES: usize = 1 << 20;
const MAX_TIMESTAMPS: usize = (32 << 20) / size_of::<u64>();
const MIN_MESSAGE_BYTES: u64 = 9 + 2 + 4 + 8 + 8;

fn record_length(chunk: &ChunkIndex, offset: u64) -> Option<usize> {
    // The complete index area and all offsets were checked when opening.
    let end = chunk.chunk_start_offset + chunk.chunk_length + chunk.message_index_length;
    let next = chunk
        .message_index_offsets
        .values()
        .copied()
        .filter(|&other| other > offset)
        .min()
        .unwrap_or(end);
    let size = usize::try_from(next - offset).ok()?;
    (size <= MAX_INDEX_BYTES).then_some(size)
}

fn decode_index(
    record: &[u8],
    channel: u16,
    remaining: usize,
) -> Result<impl Iterator<Item = MessageIndexEntry> + '_> {
    let mut body = record;
    let (opcode, length) = envelope(&mut body, record.len() as u64, MAX_INDEX_BYTES)?;
    let (channel_id, data) = body.split_first_chunk::<2>().ok_or(BadIndex)?;
    let (size, entries) = data.split_first_chunk::<4>().ok_or(BadIndex)?;
    // Borrow complete (log_time, offset) pairs. The generic MCAP parser
    // allocates a second vector and accepts a partial final pair.
    let (words, partial_word) = entries.as_chunks::<8>();
    let (pairs, partial_pair) = words.as_chunks::<2>();
    if opcode != op::MESSAGE_INDEX
        || body.len() != length
        || u16::from_le_bytes(*channel_id) != channel
        || u32::from_le_bytes(*size) as usize != entries.len()
        || pairs.is_empty()
        || !partial_word.is_empty()
        || !partial_pair.is_empty()
        || pairs.len() > remaining
    {
        return Err(BadIndex.into());
    }
    Ok(pairs.iter().map(|[log_time, offset]| MessageIndexEntry {
        log_time: u64::from_le_bytes(*log_time),
        offset: u64::from_le_bytes(*offset),
    }))
}

/// Reusable, seekable access to message indexes without payload decoding.
pub struct TimestampIndex {
    file: File,
    chunks: Vec<ChunkIndex>,
    counts: BTreeMap<u16, u64>,
}

impl Recording {
    /// Return None if the summary cannot support complete timestamp queries.
    #[must_use]
    pub fn timestamp_index(mut self) -> Option<TimestampIndex> {
        self.validate_chunk_indexes()?;
        let mut offsets = HashSet::new();
        for chunk in &self.summary.chunk_indexes {
            // validate_chunk_indexes checked both sums against the file length.
            let start = chunk.chunk_start_offset + chunk.chunk_length;
            let range = start..start + chunk.message_index_length;
            offsets.clear();
            if chunk.message_index_offsets.is_empty()
                || chunk
                    .message_index_offsets
                    .values()
                    .any(|offset| !range.contains(offset) || !offsets.insert(*offset))
            {
                return None;
            }
        }
        // Index records are small and scattered. Read exactly their extents
        // without pulling in the start of each following chunk.
        Some(TimestampIndex {
            file: self.file.into_inner(),
            chunks: self.summary.chunk_indexes,
            counts: self.summary.stats?.channel_message_counts,
        })
    }
}

impl TimestampIndex {
    /// Sorted log times from message indexes only. No payload or CRC validation.
    pub fn log_times(&mut self, channel: u16) -> Result<Vec<u64>> {
        let count = *self.counts.get(&channel).ok_or(BadIndex)?;
        if !(1..=MAX_TIMESTAMPS as u64).contains(&count) {
            return Err(BadIndex.into());
        }
        let count = usize::try_from(count).map_err(|_| BadIndex)?;
        let mut times = Vec::with_capacity(count);
        let mut record = Vec::new();
        for chunk in &self.chunks {
            let Some(&offset) = chunk.message_index_offsets.get(&channel) else {
                continue;
            };
            let size = record_length(chunk, offset).ok_or(BadIndex)?;
            record.resize(size, 0);
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.read_exact(&mut record)?;
            let entries = decode_index(&record, channel, count - times.len())?;
            let chunk_start = times.len();
            let bounds = chunk.message_start_time..=chunk.message_end_time;
            let mut minimum_offset = 0;
            let maximum_offset = chunk
                .uncompressed_size
                .checked_sub(MIN_MESSAGE_BYTES)
                .ok_or(BadIndex)?;
            for entry in entries {
                if !bounds.contains(&entry.log_time)
                    || !(minimum_offset..=maximum_offset).contains(&entry.offset)
                {
                    return Err(BadIndex.into());
                }
                minimum_offset = entry.offset + MIN_MESSAGE_BYTES;
                times.push(entry.log_time);
            }
            // Only a single channel can establish both chunk extrema.
            if chunk.message_index_offsets.len() == 1
                && (!times[chunk_start..].contains(&chunk.message_start_time)
                    || !times[chunk_start..].contains(&chunk.message_end_time))
            {
                return Err(BadIndex.into());
            }
        }
        if times.len() != count {
            return Err(BadIndex.into());
        }
        times.sort_unstable();
        Ok(times)
    }
}
