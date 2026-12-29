//! Integrity of the message stream visible through an MCAP chunk index.

use super::{ReadError, Recording, Result, visit_chunk_records};
use mcap::{
    McapError,
    records::{MessageHeader, Record, op},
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
        recording.visit_chunk_messages(unpacked, true, |_, _| Ok(()))?;
    }
    Ok(())
}

impl Recording {
    pub(super) fn visit_chunk_messages(
        &self,
        unpacked: &[u8],
        check_definitions: bool,
        mut visit: impl FnMut(MessageHeader, &[u8]) -> Result<()>,
    ) -> Result<()> {
        visit_chunk_records(unpacked, self.limit, |_, opcode, body| {
            let definition = matches!(opcode, op::CHANNEL | op::SCHEMA);
            if opcode != op::MESSAGE && !(check_definitions && definition) {
                return Ok(());
            }
            match mcap::parse_record(opcode, body)? {
                Record::Message { header, data } => {
                    if !self.summary.channels.contains_key(&header.channel_id) {
                        return Err(
                            McapError::UnknownChannel(header.sequence, header.channel_id).into(),
                        );
                    }
                    visit(header, &data)
                }
                Record::Channel(channel)
                    if channel.schema_id != 0
                        && !self.summary.schemas.contains_key(&channel.schema_id) =>
                {
                    Err(McapError::UnknownSchema(channel.topic, channel.schema_id).into())
                }
                _ => Ok(()),
            }
        })
    }
}
