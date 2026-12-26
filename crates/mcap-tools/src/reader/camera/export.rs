//! Prepare camera frames independently of the codec and container backend.
use super::{CameraLimits, CameraReader, MAXIMUM_FRAME_BYTES, RAW_IMAGE_SCHEMAS, VIDEO_SCHEMAS};
use crate::reader::{ReadError, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use framekit::{h264::access_units, image};
use serde_json::value::RawValue;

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
            minimum_duration_ns,
            maximum_duration_ns,
            maximum_fps,
        })
    }
}

/// Payload and fields supplied by a schema decoder. Raw images require a row stride.
pub struct CameraMessage {
    pub data: Vec<u8>,
    pub encoding: String,
    pub layout: Option<(u64, u64, u64)>,
}

#[derive(serde::Deserialize)]
struct JsonMessage<'a> {
    #[serde(borrow)]
    data: Option<&'a RawValue>,
    format: Option<String>,
    encoding: Option<String>,
    width: Option<u64>,
    height: Option<u64>,
    step: Option<u64>,
}

fn json_message(bytes: &[u8], raw: bool) -> Result<CameraMessage> {
    // Borrow the encoded field first so a byte array never becomes a tree of JSON values.
    let message: JsonMessage<'_> = serde_json::from_slice(bytes)
        .map_err(|_| ReadError::Camera("invalid JSON camera message"))?;
    let payload = message.data.map_or("", RawValue::get);
    let data = match payload.as_bytes().first() {
        Some(b'"') => {
            if payload.len() > MAXIMUM_FRAME_BYTES * 2 + 2 {
                return Err(ReadError::Camera("camera payload exceeds the byte limit"));
            }
            let encoded: String = serde_json::from_str(payload)
                .map_err(|_| ReadError::Camera("invalid base64 payload"))?;
            STANDARD
                .decode(encoded)
                .map_err(|_| ReadError::Camera("invalid base64 payload"))?
        }
        Some(b'[') => serde_json::from_str::<Vec<u8>>(payload)
            .map_err(|_| ReadError::Camera("camera payload array must contain integer bytes"))?,
        _ => return Err(ReadError::Camera("camera message has no byte payload")),
    };
    Ok(CameraMessage {
        data,
        encoding: if raw {
            message.encoding
        } else {
            message.format
        }
        .unwrap_or_default(),
        layout: match (message.width, message.height, message.step) {
            (Some(width), Some(height), Some(step)) => Some((width, height, step)),
            _ => None,
        },
    })
}

pub enum Picture {
    H264 {
        keyframe: bool,
        configuration: Option<Vec<u8>>,
    },
    Compressed {
        codec: &'static str,
        decoder_limit: u64,
    },
    Raw {
        format: &'static str,
        width: u64,
        height: u64,
        channels: u64,
    },
}

pub struct PreparedFrame {
    pub data: Vec<u8>,
    pub picture: Picture,
    pub pts: u64,
    pub duration: u64,
    pub elapsed_ms: u64,
}

enum CameraKind {
    Video,
    Raw,
    Compressed,
}

pub struct CameraExport {
    reader: CameraReader,
    remux: access_units::RemuxState,
    maximum_pixels: u64,
    dimensions: Option<(u64, u64)>,
    kind: CameraKind,
}

impl CameraExport {
    #[must_use]
    pub fn new(reader: CameraReader, maximum_pixels: u64) -> Self {
        let name = reader
            .channel
            .schema
            .as_ref()
            .map_or("", |schema| schema.name.as_str());
        let kind = if RAW_IMAGE_SCHEMAS.contains(&name) {
            CameraKind::Raw
        } else if VIDEO_SCHEMAS.contains(&name) {
            CameraKind::Video
        } else {
            CameraKind::Compressed
        };
        Self {
            reader,
            maximum_pixels,
            kind,
            remux: access_units::RemuxState::default(),
            dimensions: None,
        }
    }

    /// Accept the actual size from the codec before muxing or encoding the picture.
    pub fn check_size(&mut self, width: u64, height: u64) -> Result<()> {
        image::check_dimensions(width, height, self.maximum_pixels)?;
        if *self.dimensions.get_or_insert((width, height)) != (width, height) {
            return Err(ReadError::Camera("camera resolution changed during export"));
        }
        Ok(())
    }

    fn prepare(&mut self, message: &mut CameraMessage) -> Result<Picture> {
        let data = &mut message.data;
        if data.is_empty() || data.len() > MAXIMUM_FRAME_BYTES {
            return Err(ReadError::Camera(
                "camera payload is empty or exceeds the byte limit",
            ));
        }
        if matches!(self.kind, CameraKind::Video) {
            if message.encoding != "h264" {
                return Err(ReadError::Camera(
                    "compressed video must use the h264 format",
                ));
            }
            let picture = access_units::inspect(data)?;
            let configuration = self.remux.update(&picture)?;
            let keyframe = picture.unit.is_keyframe;
            let prefix = picture.repair_prefix();
            if !prefix.is_empty() {
                data.splice(..0, prefix.iter().copied());
            }
            return Ok(Picture::H264 {
                keyframe,
                configuration,
            });
        }
        if matches!(self.kind, CameraKind::Compressed) {
            let (codec, decoder_limit) =
                image::compressed_layout(data, &message.encoding, self.maximum_pixels)?;
            return Ok(Picture::Compressed {
                codec,
                decoder_limit,
            });
        }
        let (width, height, step) = message.layout.ok_or(ReadError::Camera(
            "unsupported raw image pixel format or dimensions",
        ))?;
        let (format, channels) = image::raw_layout(
            &message.encoding,
            width,
            height,
            step,
            data.len() as u64,
            self.maximum_pixels,
        )?;
        self.check_size(width, height)?;
        // Compact padded rows in place so the backend can borrow a contiguous RGB buffer.
        if step != width * channels {
            let stride =
                usize::try_from(step).map_err(|_| ReadError::Camera("invalid image stride"))?;
            let row = usize::try_from(width * channels)
                .map_err(|_| ReadError::Camera("invalid image width"))?;
            let rows = data.len() / stride;
            for index in 1..rows {
                data.copy_within(index * stride..index * stride + row, index * row);
            }
            data.truncate(rows * row);
        }
        Ok(Picture::Raw {
            format,
            width,
            height,
            channels,
        })
    }

    /// Only invoke the supplied schema adapter for non-bundled binary message layouts.
    pub fn next_batch<E: From<ReadError>>(
        &mut self,
        mut decode: impl FnMut(&[u8], bool) -> std::result::Result<CameraMessage, E>,
    ) -> std::result::Result<Vec<PreparedFrame>, E> {
        let raw = matches!(self.kind, CameraKind::Raw);
        let mut prepared = Vec::new();
        for frame in self.reader.next_batch()? {
            let mut message = if self.reader.elementary_video() {
                CameraMessage {
                    data: frame.data,
                    encoding: "h264".into(),
                    layout: None,
                }
            } else if self.reader.channel.message_encoding == "json" {
                json_message(&frame.data, raw)?
            } else {
                decode(&frame.data, raw)?
            };
            let picture = self.prepare(&mut message)?;
            prepared.push(PreparedFrame {
                data: message.data,
                picture,
                pts: frame.pts,
                duration: frame.duration,
                elapsed_ms: frame.elapsed_ms,
            });
        }
        Ok(prepared)
    }
}
