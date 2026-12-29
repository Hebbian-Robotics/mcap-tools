use super::{ReadError, Result};
use mcap::records::ChunkHeader;
use std::{borrow::Cow, io::Read};

// Check each frame's declared window and total size before decoding.
fn validate_zstd_frames(mut data: &[u8], size: u64, limit: usize) -> Result<()> {
    use zstd::zstd_safe::{
        CONTENTSIZE_UNKNOWN, FrameHeaderStatus, find_frame_compressed_size, get_frame_header,
    };
    let mut declared = Some(0u64);
    while !data.is_empty() {
        let Ok(FrameHeaderStatus::Complete(header)) = get_frame_header(data) else {
            return Err(ReadError::Invalid("invalid zstd frame header"));
        };
        if header.windowSize > limit.clamp(1024, 1 << 31) as u64 {
            return Err(ReadError::BufferLimit(
                "zstd window exceeds the chunk byte limit",
            ));
        }
        if header.frameContentSize == CONTENTSIZE_UNKNOWN {
            declared = None;
        } else if header.frameType != zstd::zstd_safe::FrameType::ZSTD_skippableFrame {
            declared = declared.map(|total| total.saturating_add(header.frameContentSize));
        }
        let length = find_frame_compressed_size(data)
            .map_err(|_| ReadError::Invalid("invalid zstd chunk"))?;
        data = &data[length..];
    }
    if declared.is_some_and(|total| total != size) {
        return Err(ReadError::Invalid(
            "zstd frame size does not match its MCAP chunk",
        ));
    }
    Ok(())
}

pub(super) fn unpack<'a>(
    header: &ChunkHeader,
    data: Cow<'a, [u8]>,
    limit: usize,
    output: &'a mut Vec<u8>,
) -> Result<&'a [u8]> {
    let size = header.uncompressed_size;
    if size > limit as u64 {
        return Err(ReadError::BufferLimit(
            "MCAP chunk exceeds the chunk byte limit",
        ));
    }
    if header.compression.is_empty() {
        let records = match data {
            Cow::Borrowed(records) => records,
            Cow::Owned(records) => {
                *output = records;
                output
            }
        };
        return checked_records(header, records);
    }
    let data = data.as_ref();
    output.clear();
    match header.compression.as_str() {
        "zstd" => {
            validate_zstd_frames(data, size, limit)?;
            let length =
                usize::try_from(size).map_err(|_| ReadError::BufferLimit("chunk too large"))?;
            output
                .try_reserve_exact(length)
                .map_err(|_| ReadError::BufferLimit("cannot allocate chunk"))?;
            let decoded = zstd::bulk::Decompressor::default()
                .decompress_to_buffer(data, output)
                .map_err(|_| {
                    ReadError::Invalid(
                        "zstd chunk expands beyond its declared size or is malformed",
                    )
                })?;
            if decoded > length {
                return Err(ReadError::Invalid(
                    "zstd chunk expands beyond its declared size",
                ));
            }
        }
        "lz4" => {
            // The LZ4 frame FLG byte marks an optional little-endian content size after BD.
            if data.get(4).is_some_and(|flags| flags & 8 != 0)
                && let Some(bytes) = data.get(6..14)
                && bytes != size.to_le_bytes()
                && bytes != [0; 8]
            {
                return Err(ReadError::Invalid(
                    "lz4 frame size does not match its MCAP chunk",
                ));
            }
            let mut decoder = lz4::Decoder::new(data)?;
            decoder
                .by_ref()
                .take(size.saturating_add(1))
                .read_to_end(output)?;
            if output.len() as u64 > size {
                return Err(ReadError::Invalid(
                    "lz4 chunk is truncated or expands beyond its declared size",
                ));
            }
            decoder.finish().1?;
        }
        _ => return Err(ReadError::Invalid("unsupported MCAP chunk compression")),
    }
    checked_records(header, output)
}

fn checked_records<'a>(header: &ChunkHeader, output: &'a [u8]) -> Result<&'a [u8]> {
    if output.len() as u64 != header.uncompressed_size {
        return Err(ReadError::Invalid(
            "MCAP chunk size does not match its records",
        ));
    }
    if header.uncompressed_crc != 0 && crc32fast::hash(output) != header.uncompressed_crc {
        return Err(ReadError::Invalid("MCAP chunk CRC mismatch"));
    }
    Ok(output)
}
