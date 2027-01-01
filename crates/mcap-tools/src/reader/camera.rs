//! Select one camera and prepare bounded, capture-timed batches for an MP4 muxer.
pub mod export;
use super::{ChannelReader, ReadError, ReadState, Recording, Result};
use crate::{
    messages::{self, CompressedVideoCodec},
    video_timing::{FrameClock, Mp4Timing, Nanoseconds},
};
use std::{ops::RangeInclusive, sync::Arc};

pub const MAXIMUM_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAXIMUM_BATCH_FRAMES: usize = 32;
const TARGET_BATCH_BYTES: usize = 1024 * 1024;

pub struct CameraLimits {
    maximum_frames: u64,
    minimum_duration: Nanoseconds,
    maximum_duration: Nanoseconds,
    maximum_fps: f64,
}

impl CameraLimits {
    /// Convert seconds once, rounding the lower duration bound up and the upper down.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Positive, saturating conversion to nanoseconds.
    pub fn from_seconds(minimum: f64, maximum: f64, maximum_fps: f64) -> Result<Self> {
        if ![minimum, maximum, maximum_fps]
            .into_iter()
            .all(|value| value.is_finite() && value > 0.0)
        {
            return Err(ReadError::Camera(
                "video limits must be finite and positive",
            ));
        }
        if minimum > maximum {
            return Err(ReadError::Camera("video duration limits are reversed"));
        }
        let minimum_duration_ns = (minimum * 1e9).ceil() as u64;
        let maximum_duration_ns = (maximum * 1e9) as u64;
        if minimum_duration_ns > maximum_duration_ns || minimum * 1e9 >= 2_f64.powi(64) {
            return Err(ReadError::Camera(
                "camera duration is outside the export limits",
            ));
        }
        Ok(Self {
            maximum_frames: (maximum * maximum_fps).ceil() as u64,
            minimum_duration: Nanoseconds(minimum_duration_ns),
            maximum_duration: Nanoseconds(maximum_duration_ns),
            maximum_fps,
        })
    }
}

pub struct CameraReader {
    channel: Arc<mcap::Channel<'static>>,
    messages: ChannelReader,
    limits: CameraLimits,
    remaining_frames: u64,
    clock: FrameClock,
    source: CameraSource,
    state: ReadState<Vec<u8>>,
}

pub struct TimedFrame {
    pub timing: Mp4Timing,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraKind {
    Video,
    Raw,
    Compressed,
}

impl CameraKind {
    fn for_channel(channel: &mcap::Channel<'_>) -> Option<Self> {
        let name = channel.schema.as_ref()?.name.as_str();
        if VIDEO_SCHEMAS.contains(&name) {
            Some(Self::Video)
        } else if RAW_IMAGE_SCHEMAS.contains(&name) {
            Some(Self::Raw)
        } else if COMPRESSED_IMAGE_SCHEMAS.contains(&name) {
            Some(Self::Compressed)
        } else {
            None
        }
    }
}

enum CameraSource {
    Elementary(CompressedVideoCodec),
    Json(CameraKind),
    Adapter(CameraKind),
}

impl CameraSource {
    fn new(channel: &mcap::Channel<'_>, kind: CameraKind) -> Result<Self> {
        let schema = channel
            .schema
            .as_ref()
            .ok_or(ReadError::Camera("missing camera schema"))?;
        match (
            channel.message_encoding.as_str(),
            schema.encoding.as_str(),
            schema.name.as_str(),
            schema.data.as_ref(),
        ) {
            ("protobuf", "protobuf", messages::VIDEO_SCHEMA_NAME, messages::VIDEO_SCHEMA)
            | ("cdr", "ros2msg", messages::ROS2_VIDEO_SCHEMA_NAME, messages::ROS2_VIDEO_SCHEMA) => {
                Ok(Self::Elementary(CompressedVideoCodec::for_channel(
                    &channel.message_encoding,
                    &schema.encoding,
                    &schema.name,
                    &schema.data,
                )?))
            }
            ("json", ..) => Ok(Self::Json(kind)),
            _ => Ok(Self::Adapter(kind)),
        }
    }
}

fn select(
    recording: &Recording,
    topic: Option<&str>,
) -> Result<(Arc<mcap::Channel<'static>>, CameraSource)> {
    let mut channels = recording.summary().channels.values().filter_map(|channel| {
        if topic.is_some_and(|topic| channel.topic != topic) {
            return None;
        }
        let kind = CameraKind::for_channel(channel);
        // An explicit topic must be unambiguous even if only one matching schema is supported.
        (topic.is_some() || kind.is_some()).then_some((channel, kind))
    });
    match (channels.next(), channels.next()) {
        (Some((channel, Some(kind))), None) => {
            Ok((Arc::clone(channel), CameraSource::new(channel, kind)?))
        }
        _ if topic.is_none() => Err(ReadError::Camera("select exactly one camera topic")),
        _ => Err(ReadError::Camera(
            "camera topic must identify exactly one supported channel",
        )),
    }
}

fn check_video_format(format: &str) -> Result<()> {
    if format != "h264" {
        return Err(ReadError::Camera(
            "compressed video must use the h264 format",
        ));
    }
    Ok(())
}

fn check_payload(data: &[u8]) -> Result<()> {
    if data.is_empty() || data.len() > MAXIMUM_FRAME_BYTES {
        return Err(ReadError::Camera(
            "camera payload is empty or exceeds the byte limit",
        ));
    }
    Ok(())
}

impl CameraReader {
    pub fn new(
        recording: Recording,
        topic: Option<&str>,
        window: RangeInclusive<u64>,
        limits: CameraLimits,
    ) -> Result<Self> {
        let (channel, source) = select(&recording, topic)?;
        let mut messages = recording.channel(channel.id, window)?;
        let (header, data) = messages
            .next_message()?
            .ok_or(ReadError::Camera("selected camera has no frames"))?;
        Ok(Self {
            channel,
            clock: FrameClock::new(Nanoseconds(header.log_time), limits.maximum_duration),
            remaining_frames: limits.maximum_frames,
            limits,
            messages,
            source,
            state: ReadState::Reading(data),
        })
    }

    #[must_use]
    pub fn channel(&self) -> &mcap::Channel<'static> {
        &self.channel
    }

    #[must_use]
    pub fn start_timestamp(&self) -> Nanoseconds {
        self.clock.start()
    }

    #[must_use]
    pub fn elementary_video(&self) -> bool {
        matches!(self.source, CameraSource::Elementary(_))
    }

    #[must_use]
    pub fn adapter_schema(&self) -> Option<&mcap::Schema<'static>> {
        match self.source {
            CameraSource::Adapter(_) => self.channel.schema.as_deref(),
            CameraSource::Elementary(_) | CameraSource::Json(_) => None,
        }
    }

    /// An empty batch means the camera is exhausted. After an error, reopen the recording.
    pub fn next_batch(&mut self) -> Result<Vec<TimedFrame>> {
        self.map_batch(|frame, _| Ok(frame))
    }

    fn map_batch<T, E: From<ReadError>>(
        &mut self,
        mut prepare: impl FnMut(TimedFrame, &CameraSource) -> std::result::Result<T, E>,
    ) -> std::result::Result<Vec<T>, E> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        while batch.len() < MAXIMUM_BATCH_FRAMES && bytes < TARGET_BATCH_BYTES {
            // Reading consumes the lookahead. Only commit the next cursor once the
            // entire frame, including a caller-supplied decoder, has succeeded.
            let data = match std::mem::replace(&mut self.state, ReadState::Failed) {
                ReadState::Reading(data) => data,
                ReadState::Exhausted => {
                    self.state = ReadState::Exhausted;
                    break;
                }
                ReadState::Failed => return Err(ReadError::Failed.into()),
            };
            let (frame, next_state) = self.read_frame(data)?;
            bytes += frame.data.len();
            batch.push(prepare(frame, &self.source)?);
            self.state = next_state;
        }
        Ok(batch)
    }

    fn read_frame(&mut self, mut data: Vec<u8>) -> Result<(TimedFrame, ReadState<Vec<u8>>)> {
        self.remaining_frames = self
            .remaining_frames
            .checked_sub(1)
            .ok_or(ReadError::Camera("camera frame count exceeds export limit"))?;
        let (interval, next_state) = match self.messages.next_message()? {
            Some((header, next)) => (
                self.clock.advance(Nanoseconds(header.log_time))?,
                ReadState::Reading(next),
            ),
            None => (
                self.clock
                    .finish(self.limits.minimum_duration, self.limits.maximum_fps)?,
                ReadState::Exhausted,
            ),
        };
        let timing = interval.mp4_timing()?;
        if let CameraSource::Elementary(codec) = &self.source {
            let video = codec.decode(&data)?;
            check_video_format(&video.format)?;
            check_payload(&video.data)?;
            data = video.data;
        }
        Ok((TimedFrame { timing, data }, next_state))
    }
}
