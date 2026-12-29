use super::{
    ReadError, Recording, Result,
    camera::{CameraLimits, CameraReader, export::CameraExport},
};
use crate::video_timing::{Milliseconds, TimingError};
use mcap::{WriteOptions, records::MessageHeader};
use std::collections::BTreeMap;

type Chunk<'a> = &'a [(u64, &'a [u8])];

fn recording_with_chunks(chunks: &[Chunk<'_>], limit: usize) -> Result<(Recording, u16)> {
    let mut file = tempfile::NamedTempFile::new()?;
    let mut writer = WriteOptions::new()
        .compression(None)
        .chunk_size(None)
        .create(file.as_file_mut())?;
    let schema = writer.add_schema("foxglove.RawImage", "jsonschema", b"{}")?;
    let channel_id = writer.add_channel(schema, "/rgb", "json", &BTreeMap::new())?;
    for chunk in chunks {
        for &(log_time, payload) in *chunk {
            let header = MessageHeader {
                channel_id,
                sequence: 0,
                log_time,
                publish_time: log_time,
            };
            writer.write_to_known_channel(&header, payload)?;
        }
        writer.flush()?;
    }
    writer.finish()?;
    drop(writer);
    Ok((Recording::open(file.path(), limit)?, channel_id))
}

#[test]
fn empty_payloads_consume_buffer_space_and_failure_is_terminal() -> Result<()> {
    // Both chunks fit separately. Once the first message is returned, the
    // remaining entries overlap and cannot all fit in the ordering buffer.
    let mut first: [(u64, &[u8]); 24] = [(8, b""); 24];
    first[0] = (1, b"first");
    let second: [(u64, &[u8]); 24] = [(3, b""); 24];
    let (recording, channel) = recording_with_chunks(&[&first, &second], 2048)?;
    let mut reader = recording.channel(channel, 1..=8)?;
    assert_eq!(
        reader.next_message()?.map(|(_, payload)| payload),
        Some(b"first".to_vec())
    );
    assert!(matches!(
        reader.next_message(),
        Err(ReadError::BufferLimit(
            "overlapping chunks exceed the chunk byte limit"
        ))
    ));
    assert!(matches!(reader.next_message(), Err(ReadError::Failed)));
    Ok(())
}

#[test]
fn equal_times_drain_in_file_order_and_exhaustion_is_terminal() -> Result<()> {
    let (recording, channel) = recording_with_chunks(
        &[
            &[(1, &[7; 700]), (1, &[8; 700])],
            &[(3, &[9; 700]), (1, &[10; 700])],
        ],
        2048,
    )?;
    let mut reader = recording.channel(channel, 1..=3)?;
    for expected in [7, 8, 10, 9] {
        assert_eq!(
            reader.next_message()?.map(|(_, payload)| payload),
            Some(vec![expected; 700])
        );
    }
    assert!(reader.next_message()?.is_none());
    assert!(reader.next_message()?.is_none());
    Ok(())
}

#[test]
fn stale_chunk_times_cannot_return_out_of_order_messages() -> Result<()> {
    let (mut recording, channel) =
        recording_with_chunks(&[&[(10, b"first")], &[(5, b"second")]], 2048)?;
    let index = &mut recording.summary.chunk_indexes[1];
    index.message_start_time = 20;
    index.message_end_time = 20;
    let mut reader = recording.channel(channel, 0..=20)?;
    assert_eq!(
        reader.next_message()?.map(|(header, _)| header.log_time),
        Some(10)
    );
    assert!(matches!(reader.next_message(), Err(ReadError::Invalid(_))));
    Ok(())
}

const GRAY_FRAME: &[u8] = br#"{"encoding":"mono8","width":1,"height":1,"step":1,"data":[42]}"#;

fn camera_reader(messages: &[(u64, &[u8])]) -> Result<CameraReader> {
    let (recording, _) = recording_with_chunks(&[messages], 1 << 20)?;
    CameraReader::new(
        recording,
        None,
        0..=u64::MAX,
        CameraLimits::from_seconds(0.001, 60.0, 240.0)?,
    )
}

#[test]
fn invalid_capture_time_cannot_be_skipped_by_retrying() -> Result<()> {
    let mut reader = camera_reader(&[
        (0, GRAY_FRAME),
        (0, GRAY_FRAME),
        (10_000_000, GRAY_FRAME),
        (20_000_000, GRAY_FRAME),
    ])?;
    assert!(matches!(
        reader.next_batch(),
        Err(ReadError::Timing(TimingError::NonIncreasing))
    ));
    assert!(matches!(reader.next_batch(), Err(ReadError::Failed)));
    Ok(())
}

#[test]
fn final_picture_failure_cannot_be_mistaken_for_end_of_stream() -> Result<()> {
    let missing_stride = br#"{"encoding":"mono8","width":1,"height":1,"data":[20]}"#;
    let reader = camera_reader(&[(0, GRAY_FRAME), (10_000_000, missing_stride)])?;
    let mut export = CameraExport::new(reader, 1);
    let read_json = |export: &mut CameraExport| {
        export.next_batch(|_, _| Err(ReadError::Camera("expected JSON")))
    };
    assert!(matches!(
        read_json(&mut export),
        Err(ReadError::Camera(
            "unsupported raw image pixel format or dimensions"
        ))
    ));
    assert!(matches!(read_json(&mut export), Err(ReadError::Failed)));
    Ok(())
}

#[test]
fn successful_camera_batches_keep_the_last_frame_and_stay_exhausted() -> Result<()> {
    let messages: Vec<_> = (0..33)
        .map(|index| (index * 10_000_000, GRAY_FRAME))
        .collect();
    let mut reader = camera_reader(&messages)?;
    let mut frames = reader.next_batch()?;
    loop {
        let batch = reader.next_batch()?;
        if batch.is_empty() {
            break;
        }
        frames.extend(batch);
    }
    assert_eq!(frames.len(), messages.len());
    assert_eq!(
        frames.last().map(|frame| frame.timing.elapsed),
        Some(Milliseconds(330))
    );
    assert!(reader.next_batch()?.is_empty());
    Ok(())
}

#[test]
fn size_rejection_after_the_last_batch_ends_the_export() -> Result<()> {
    let reader = camera_reader(&[(0, GRAY_FRAME), (10_000_000, GRAY_FRAME)])?;
    let mut export = CameraExport::new(reader, 4);
    let frames = export.next_batch(|_, _| Err(ReadError::Camera("expected JSON")))?;
    assert_eq!(frames.len(), 2);
    assert!(matches!(
        export.check_size(2, 1),
        Err(ReadError::Camera("camera resolution changed during export"))
    ));
    assert!(matches!(export.check_size(1, 1), Err(ReadError::Failed)));
    Ok(())
}

#[test]
fn equal_times_follow_file_order_even_if_the_second_chunk_starts_earlier() -> Result<()> {
    let (recording, channel) = recording_with_chunks(
        &[
            &[(5, b"first")],
            &[(1, b"earliest"), (5, b"second"), (5, b"third")],
        ],
        4096,
    )?;
    let mut reader = recording.channel(channel, 5..=5)?;
    let mut payloads = Vec::new();
    while let Some((_, payload)) = reader.next_message()? {
        payloads.push(payload);
    }
    assert_eq!(payloads, [b"first".as_slice(), b"second", b"third"]);
    Ok(())
}
