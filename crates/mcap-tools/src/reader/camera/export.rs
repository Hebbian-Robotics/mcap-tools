//! Prepare camera frames independently of the codec and container backend.
use super::{
    CameraKind, CameraReader, CameraSource, MAXIMUM_FRAME_BYTES, check_payload, check_video_format,
};
use crate::reader::{ReadError, ReadState, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use framekit::{
    h264::access_units,
    image::{self, ImageCodec, PixelFormat},
    video_timing::Mp4Timing,
};
use serde_json::value::RawValue;

pub struct CameraMessage {
    data: Vec<u8>,
    format: CameraFormat,
}

enum CameraFormat {
    H264,
    Compressed(ImageCodec),
    Raw {
        format: PixelFormat,
        width: u64,
        height: u64,
        step: u64,
    },
}

impl CameraMessage {
    /// Parse the fields supplied by a schema decoder at the adapter boundary.
    pub fn from_fields(
        kind: CameraKind,
        data: Vec<u8>,
        encoding: &str,
        layout: Option<(u64, u64, u64)>,
    ) -> Result<Self> {
        check_payload(&data)?;
        let format = match kind {
            CameraKind::Video => {
                check_video_format(encoding)?;
                CameraFormat::H264
            }
            CameraKind::Compressed => CameraFormat::Compressed(encoding.parse()?),
            CameraKind::Raw => {
                let (width, height, step) = layout.ok_or(ReadError::Camera(
                    "unsupported raw image pixel format or dimensions",
                ))?;
                CameraFormat::Raw {
                    format: encoding.parse()?,
                    width,
                    height,
                    step,
                }
            }
        };
        Ok(Self { data, format })
    }

    fn kind(&self) -> CameraKind {
        match self.format {
            CameraFormat::H264 => CameraKind::Video,
            CameraFormat::Compressed(_) => CameraKind::Compressed,
            CameraFormat::Raw { .. } => CameraKind::Raw,
        }
    }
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

fn json_message(bytes: &[u8], kind: CameraKind) -> Result<CameraMessage> {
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
    let encoding = match kind {
        CameraKind::Raw => message.encoding,
        CameraKind::Video | CameraKind::Compressed => message.format,
    };
    let layout = match (message.width, message.height, message.step) {
        (Some(width), Some(height), Some(step)) => Some((width, height, step)),
        _ => None,
    };
    CameraMessage::from_fields(kind, data, encoding.as_deref().unwrap_or_default(), layout)
}

pub enum Picture {
    H264 {
        keyframe: bool,
        configuration: Option<Vec<u8>>,
    },
    Compressed {
        codec: ImageCodec,
        decoder_limit: u64,
    },
    Raw {
        format: PixelFormat,
        width: u64,
        height: u64,
    },
}

pub struct PreparedFrame {
    pub data: Vec<u8>,
    pub picture: Picture,
    pub timing: Mp4Timing,
}

pub struct CameraExport {
    reader: CameraReader,
    pictures: PictureStream,
}

struct PictureStream {
    remux: access_units::RemuxState,
    maximum_pixels: u64,
    dimensions: Option<(u64, u64)>,
}

impl PictureStream {
    fn record_dimensions(&mut self, width: u64, height: u64) -> Result<()> {
        if *self.dimensions.get_or_insert((width, height)) != (width, height) {
            return Err(ReadError::Camera("camera resolution changed during export"));
        }
        Ok(())
    }

    fn prepare(&mut self, message: CameraMessage, timing: Mp4Timing) -> Result<PreparedFrame> {
        let CameraMessage { mut data, format } = message;
        let picture = match format {
            CameraFormat::H264 => {
                let picture = access_units::inspect(&data)?;
                let configuration = self.remux.update(&picture)?;
                let keyframe = picture.unit.is_keyframe;
                let prefix = picture.repair_prefix();
                if !prefix.is_empty() {
                    data.splice(..0, prefix.iter().copied());
                }
                Picture::H264 {
                    keyframe,
                    configuration,
                }
            }
            CameraFormat::Compressed(codec) => Picture::Compressed {
                codec,
                decoder_limit: codec.decoder_limit(&data, self.maximum_pixels)?,
            },
            CameraFormat::Raw {
                format,
                width,
                height,
                step,
            } => {
                format.check_layout(width, height, step, data.len() as u64, self.maximum_pixels)?;
                self.record_dimensions(width, height)?;
                // The checked stride and height exactly span the buffer, including row padding.
                let row_bytes = width * format.channels();
                if step != row_bytes {
                    let stride = usize::try_from(step)
                        .map_err(|_| ReadError::Camera("invalid image stride"))?;
                    let row = usize::try_from(row_bytes)
                        .map_err(|_| ReadError::Camera("invalid image width"))?;
                    let rows = data.len() / stride;
                    for index in 1..rows {
                        data.copy_within(index * stride..index * stride + row, index * row);
                    }
                    data.truncate(rows * row);
                }
                Picture::Raw {
                    format,
                    width,
                    height,
                }
            }
        };
        Ok(PreparedFrame {
            data,
            picture,
            timing,
        })
    }
}

impl CameraExport {
    #[must_use]
    pub fn new(reader: CameraReader, maximum_pixels: u64) -> Self {
        Self {
            reader,
            pictures: PictureStream {
                maximum_pixels,
                remux: access_units::RemuxState::default(),
                dimensions: None,
            },
        }
    }

    /// Check the actual size from the codec before muxing or encoding the picture.
    pub fn check_size(&mut self, width: u64, height: u64) -> Result<()> {
        if matches!(self.reader.state, ReadState::Failed) {
            return Err(ReadError::Failed);
        }
        image::check_dimensions(width, height, self.pictures.maximum_pixels)
            .map_err(ReadError::from)
            .and_then(|()| self.pictures.record_dimensions(width, height))
            .inspect_err(|_| self.reader.state = ReadState::Failed)
    }

    /// Only invoke the supplied schema adapter for non-bundled binary message layouts.
    /// A failed decoder or invalid picture ends the export, even within the final batch.
    pub fn next_batch<E: From<ReadError>>(
        &mut self,
        mut decode: impl FnMut(&[u8], CameraKind) -> std::result::Result<CameraMessage, E>,
    ) -> std::result::Result<Vec<PreparedFrame>, E> {
        self.reader.map_batch(|frame, source| {
            let message = match source {
                CameraSource::Elementary(_) => CameraMessage {
                    data: frame.data,
                    format: CameraFormat::H264,
                },
                CameraSource::Json(kind) => json_message(&frame.data, *kind)?,
                CameraSource::Adapter(kind) => {
                    let message = decode(&frame.data, *kind)?;
                    if message.kind() != *kind {
                        return Err(ReadError::Camera(
                            "decoded picture does not match the camera schema",
                        )
                        .into());
                    }
                    message
                }
            };
            Ok(self.pictures.prepare(message, frame.timing)?)
        })
    }
}
