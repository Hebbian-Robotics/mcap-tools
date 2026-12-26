//! Select one camera and prepare bounded, capture-timed batches for an MP4 muxer.
pub mod export;
use super::{ChannelReader, ReadError, Recording, Result};
use crate::{
    messages::{self, CompressedVideoCodec},
    video_timing::FrameClock,
};
use std::{ops::RangeInclusive, sync::Arc};

pub const MAXIMUM_FRAME_BYTES: usize = 32 * 1024 * 1024;

pub struct CameraLimits {
    pub maximum_frames: u64,
    pub minimum_duration_ns: u64,
    pub maximum_duration_ns: u64,
    pub maximum_fps: f64,
}

pub struct CameraReader {
    pub channel: Arc<mcap::Channel<'static>>,
    pub start_timestamp_ns: u64,
    messages: ChannelReader,
    limits: CameraLimits,
    clock: FrameClock,
    codec: Option<CompressedVideoCodec>,
    current: Option<Vec<u8>>,
}

pub struct TimedFrame {
    pub pts: u64,
    pub duration: u64,
    pub elapsed_ms: u64,
    /// Elementary H.264 for canonical video, otherwise the original message for a schema adapter.
    pub data: Vec<u8>,
}

pub const VIDEO_SCHEMAS: [&str; 2] = [
    messages::VIDEO_SCHEMA_NAME,
    messages::ROS2_VIDEO_SCHEMA_NAME,
];
pub const RAW_IMAGE_SCHEMAS: [&str; 2] = ["foxglove.RawImage", "sensor_msgs/msg/Image"];
pub const COMPRESSED_IMAGE_SCHEMAS: [&str; 2] = [
    "foxglove.CompressedImage",
    "sensor_msgs/msg/CompressedImage",
];

fn supported(channel: &mcap::Channel<'_>) -> bool {
    channel.schema.as_ref().is_some_and(|schema| {
        let name = schema.name.as_str();
        VIDEO_SCHEMAS.contains(&name)
            || RAW_IMAGE_SCHEMAS.contains(&name)
            || COMPRESSED_IMAGE_SCHEMAS.contains(&name)
    })
}

fn select(recording: &Recording, topic: Option<&str>) -> Result<Arc<mcap::Channel<'static>>> {
    let mut channels = recording
        .summary()
        .channels
        .values()
        .filter(|channel| match topic {
            None => supported(channel),
            Some(topic) => channel.topic == topic,
        });
    match (channels.next(), channels.next()) {
        (Some(channel), None) if supported(channel) => Ok(Arc::clone(channel)),
        _ if topic.is_none() => Err(ReadError::Camera("select exactly one camera topic")),
        _ => Err(ReadError::Camera(
            "camera topic must identify exactly one supported channel",
        )),
    }
}

impl CameraReader {
    pub fn new(
        recording: Recording,
        topic: Option<&str>,
        window: RangeInclusive<u64>,
        limits: CameraLimits,
    ) -> Result<Self> {
        let channel = select(&recording, topic)?;
        let schema = channel
            .schema
            .as_ref()
            .ok_or(ReadError::Camera("missing camera schema"))?;
        let codec = match (
            channel.message_encoding.as_str(),
            schema.encoding.as_str(),
            schema.name.as_str(),
            schema.data.as_ref(),
        ) {
            ("protobuf", "protobuf", messages::VIDEO_SCHEMA_NAME, messages::VIDEO_SCHEMA)
            | ("cdr", "ros2msg", messages::ROS2_VIDEO_SCHEMA_NAME, messages::ROS2_VIDEO_SCHEMA) => {
                Some(CompressedVideoCodec::for_channel(
                    &channel.message_encoding,
                    &schema.encoding,
                    &schema.name,
                    &schema.data,
                )?)
            }
            _ => None,
        };
        let mut messages = recording.channel(channel.id, window)?;
        let (header, data) = messages
            .next_message()?
            .ok_or(ReadError::Camera("selected camera has no frames"))?;
        Ok(Self {
            channel,
            start_timestamp_ns: header.log_time,
            clock: FrameClock::new(header.log_time, limits.maximum_duration_ns),
            limits,
            messages,
            codec,
            current: Some(data),
        })
    }

    #[must_use]
    pub fn elementary_video(&self) -> bool {
        self.codec.is_some()
    }

    pub fn next_batch(&mut self) -> Result<Vec<TimedFrame>> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        // Keep the handoff small even for high-rate cameras. A large frame can travel alone.
        while batch.len() < 32 && bytes < 1024 * 1024 {
            let Some(mut data) = self.current.take() else {
                break;
            };
            self.limits.maximum_frames = self
                .limits
                .maximum_frames
                .checked_sub(1)
                .ok_or(ReadError::Camera("camera frame count exceeds export limit"))?;
            let interval = if let Some((header, next)) = self.messages.next_message()? {
                self.current = Some(next);
                self.clock.advance(header.log_time)?
            } else {
                self.clock
                    .finish(self.limits.minimum_duration_ns, self.limits.maximum_fps)?
            };
            let (pts, duration, elapsed_ms) = interval.mp4_timing()?;
            if let Some(codec) = &self.codec {
                let video = codec.decode(&data)?;
                if video.format != "h264" {
                    return Err(ReadError::Camera(
                        "compressed video must use the h264 format",
                    ));
                }
                if video.data.is_empty() || video.data.len() > MAXIMUM_FRAME_BYTES {
                    return Err(ReadError::Camera(
                        "camera payload is empty or exceeds the byte limit",
                    ));
                }
                data = video.data;
            }
            bytes += data.len();
            batch.push(TimedFrame {
                pts,
                duration,
                elapsed_ms,
                data,
            });
        }
        Ok(batch)
    }
}
