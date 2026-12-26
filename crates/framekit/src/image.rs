//! Validate image dimensions before handing untrusted payloads to a decoder.
#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("camera frame dimensions {0}x{1} are outside the export limits")]
    Dimensions(u64, u64),
    #[error("{0}")]
    Invalid(&'static str),
}

pub fn check_dimensions(width: u64, height: u64, maximum_pixels: u64) -> Result<(), ImageError> {
    if width == 0 || height == 0 || width > maximum_pixels / height {
        return Err(ImageError::Dimensions(width, height));
    }
    Ok(())
}

// FFmpeg tests the aligned stride against max_pixels before allocating the frame.
fn decoder_limit(width: u64, height: u64, maximum_pixels: u64) -> Result<u64, ImageError> {
    check_dimensions(width, height, maximum_pixels)?;
    Ok((width.div_ceil(64) * 64)
        .saturating_mul(height)
        .min(i32::MAX as u64))
}

fn jpeg_limit(data: &[u8], maximum_pixels: u64) -> Result<u64, ImageError> {
    let mut remaining = data.strip_prefix(&[0xff, 0xd8]).ok_or(ImageError::Invalid(
        "JPEG image must start with a start-of-image marker",
    ))?;
    let mut limit = 0;
    let malformed = || ImageError::Invalid("JPEG image has a malformed marker segment");
    while let [prefix, marker, rest @ ..] = remaining {
        if *prefix != 0xff {
            return Err(malformed());
        }
        match marker {
            0xff => {
                remaining = &remaining[1..];
                continue;
            }
            0x01 | 0xd0..=0xd8 => {
                remaining = rest;
                continue;
            }
            0xda | 0xd9 => break,
            _ => {}
        }
        let [high, low, ..] = rest else {
            return Err(malformed());
        };
        let length = usize::from(u16::from_be_bytes([*high, *low]));
        if length < 2 || length > rest.len() {
            return Err(malformed());
        }
        let (segment, next) = rest.split_at(length);
        remaining = next;
        // SOF0 through SOF15 except DHT, JPG and DAC, plus JPEG-LS SOF55.
        if matches!(marker,0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf | 0xf7) {
            if segment.len() < 8 {
                return Err(ImageError::Invalid(
                    "JPEG image has a malformed frame header",
                ));
            }
            let height = u16::from_be_bytes([segment[3], segment[4]]);
            let width = u16::from_be_bytes([segment[5], segment[6]]);
            limit = limit.max(decoder_limit(width.into(), height.into(), maximum_pixels)?);
        }
    }
    if limit == 0 {
        return Err(ImageError::Invalid(
            "JPEG image has no frame header before its scan",
        ));
    }
    Ok(limit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageCodec {
    Jpeg,
    Png,
}

impl std::str::FromStr for ImageCodec {
    type Err = ImageError;

    fn from_str(format: &str) -> Result<Self, Self::Err> {
        // ROS compressed image strings can also contain the original pixel encoding.
        let encoding = format.to_ascii_lowercase();
        if encoding.contains("jpeg") || encoding.contains("jpg") {
            Ok(Self::Jpeg)
        } else if encoding.contains("png") {
            Ok(Self::Png)
        } else {
            Err(ImageError::Invalid("unsupported compressed image format"))
        }
    }
}

impl ImageCodec {
    #[must_use]
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Jpeg => "mjpeg",
            Self::Png => "png",
        }
    }

    pub fn decoder_limit(self, data: &[u8], maximum_pixels: u64) -> Result<u64, ImageError> {
        match self {
            Self::Jpeg => jpeg_limit(data, maximum_pixels),
            Self::Png => png_limit(data, maximum_pixels),
        }
    }
}

fn png_limit(data: &[u8], maximum_pixels: u64) -> Result<u64, ImageError> {
    let Some(header) = data
        .strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        .and_then(|rest| rest.first_chunk::<8>())
    else {
        return Err(ImageError::Invalid(
            "PNG image must start with its signature and IHDR header",
        ));
    };
    let (dimensions, _) = header.as_chunks::<4>();
    decoder_limit(
        u32::from_be_bytes(dimensions[0]).into(),
        u32::from_be_bytes(dimensions[1]).into(),
        maximum_pixels,
    )
}

pub fn compressed_layout(
    data: &[u8],
    format: &str,
    maximum_pixels: u64,
) -> Result<(&'static str, u64), ImageError> {
    let codec: ImageCodec = format.parse()?;
    Ok((
        codec.ffmpeg_name(),
        codec.decoder_limit(data, maximum_pixels)?,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgb,
    Bgr,
    Rgba,
    Bgra,
    Gray,
}

impl std::str::FromStr for PixelFormat {
    type Err = ImageError;

    fn from_str(encoding: &str) -> Result<Self, Self::Err> {
        match encoding {
            "rgb8" => Ok(Self::Rgb),
            "bgr8" => Ok(Self::Bgr),
            "rgba8" => Ok(Self::Rgba),
            "bgra8" => Ok(Self::Bgra),
            "mono8" => Ok(Self::Gray),
            _ => Err(ImageError::Invalid(
                "unsupported raw image pixel format or dimensions",
            )),
        }
    }
}

impl PixelFormat {
    #[must_use]
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Rgb => "rgb24",
            Self::Bgr => "bgr24",
            Self::Rgba => "rgba",
            Self::Bgra => "bgra",
            Self::Gray => "gray",
        }
    }

    #[must_use]
    pub fn channels(self) -> u64 {
        match self {
            Self::Rgb | Self::Bgr => 3,
            Self::Rgba | Self::Bgra => 4,
            Self::Gray => 1,
        }
    }

    pub fn check_layout(
        self,
        width: u64,
        height: u64,
        step: u64,
        size: u64,
        maximum_pixels: u64,
    ) -> Result<(), ImageError> {
        check_dimensions(width, height, maximum_pixels)?;
        if width > step / self.channels() || step.checked_mul(height) != Some(size) {
            return Err(ImageError::Invalid(
                "raw image stride and dimensions do not match its payload",
            ));
        }
        Ok(())
    }
}

pub fn raw_layout(
    encoding: &str,
    width: u64,
    height: u64,
    step: u64,
    size: u64,
    maximum_pixels: u64,
) -> Result<(&'static str, u64), ImageError> {
    let format: PixelFormat = encoding.parse()?;
    format.check_layout(width, height, step, size, maximum_pixels)?;
    Ok((format.ffmpeg_name(), format.channels()))
}
