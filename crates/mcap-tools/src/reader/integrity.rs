//! Integrity of the message stream visible through an MCAP chunk index.

use super::{ReadError, Recording, Result, visit_chunk_records};
use mcap::{
    McapError, Summary,
    records::{Record, op},
};
use std::path::Path;

/// Decompress each indexed chunk, check any stored chunk CRC, and parse the
/// message stream without decoding payloads. Channels and their schemas must
/// resolve from the summary, even if definitions also appear inside chunks.
///
/// This does not check unindexed data, attachments, or section CRCs.
pub fn verify_integrity(path: impl AsRef<Path>, maximum_chunk_bytes: usize) -> Result<()> {
    let mut recording = Recording::open(path, maximum_chunk_bytes)?;
    if recording.summary.chunk_indexes.is_empty() {
        return Err(ReadError::Unsupported(
            "integrity check requires indexed chunks",
        ));
    }
    let mut buffers = super::ChunkBuffers::default();
    for index in std::mem::take(&mut recording.summary.chunk_indexes) {
        let unpacked = recording.read_chunk(index.chunk_start_offset, true, &mut buffers)?;
        visit_chunk_records(unpacked, recording.limit, |_, opcode, body| {
            check_record(&recording.summary, opcode, body)
        })?;
    }
    Ok(())
}

fn check_record(summary: &Summary, opcode: u8, body: &[u8]) -> Result<()> {
    if !matches!(opcode, op::MESSAGE | op::CHANNEL | op::SCHEMA) {
        return Ok(());
    }
    match mcap::parse_record(opcode, body)? {
        Record::Message { header, .. } if !summary.channels.contains_key(&header.channel_id) => {
            Err(McapError::UnknownChannel(header.sequence, header.channel_id).into())
        }
        Record::Channel(channel)
            if channel.schema_id != 0 && !summary.schemas.contains_key(&channel.schema_id) =>
        {
            Err(McapError::UnknownSchema(channel.topic, channel.schema_id).into())
        }
        _ => Ok(()),
    }
}
