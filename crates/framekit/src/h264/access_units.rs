//! Lossless Annex B boundaries and single-picture delimiter repair.
use super::{PictureCodingScan, PictureCodingScanner, ScanError, nal_units};

/// `primary_pic_type` 7 permits any I, P or B picture. The final bit is the RBSP stop bit.
pub const DELIMITER: &[u8] = &[0, 0, 0, 1, 9, 0xf0];

#[derive(Debug, thiserror::Error)]
pub enum AccessUnitError {
    #[error(
        "no access-unit delimiter (AUD, NAL type 9) found; splitting requires a stream encoded with aud=1"
    )]
    MissingDelimiter,
    #[error(
        "a VCL NAL precedes the first access-unit delimiter; splitting requires a stream encoded with aud=1"
    )]
    LateDelimiter,
    #[error("cannot insert an access-unit delimiter: no VCL NAL found")]
    MissingPicture,
    #[error(
        "cannot insert an access-unit delimiter: message contains {0} pictures; exactly one is required"
    )]
    PictureCount(usize),
    #[error("message contains {0} access units; exactly one is required")]
    MultipleDelimiters(usize),
    #[error("expected one H.264 picture without B-frames per message")]
    UnsupportedRemux,
    #[error("H.264 stream is missing its SPS or PPS")]
    MissingConfiguration,
    #[error("H.264 recording must start with a configured keyframe")]
    MissingKeyframe,
    #[error(transparent)]
    InvalidSlice(#[from] ScanError),
}

#[derive(Debug, Default)]
pub struct AccessUnit<'a> {
    pub data: &'a [u8],
    pub is_keyframe: bool,
    pub sequence_parameters: Option<&'a [u8]>,
    pub picture_parameters: Option<&'a [u8]>,
}

impl<'a> AccessUnit<'a> {
    fn observe(&mut self, kind: u8, nal: &'a [u8]) {
        match kind {
            5 => self.is_keyframe = true,
            7 => self.sequence_parameters = Some(nal),
            8 => self.picture_parameters = Some(nal),
            _ => {}
        }
    }
}

/// Track SPS and PPS independently because either can change between pictures.
#[derive(Default)]
pub struct RemuxState {
    sequence: Vec<u8>,
    picture: Vec<u8>,
}

impl RemuxState {
    /// Return the complete decoder configuration only when dimensions need rechecking.
    pub fn update(
        &mut self,
        picture: &InspectedPicture<'_>,
    ) -> Result<Option<Vec<u8>>, AccessUnitError> {
        picture.validate_for_remux()?;
        let sequence = picture.unit.sequence_parameters.unwrap_or(&self.sequence);
        let parameters = picture.unit.picture_parameters.unwrap_or(&self.picture);
        if sequence.is_empty() || parameters.is_empty() {
            return Err(AccessUnitError::MissingConfiguration);
        }
        if self.sequence.is_empty() && !picture.unit.is_keyframe {
            return Err(AccessUnitError::MissingKeyframe);
        }
        if sequence == self.sequence && parameters == self.picture {
            return Ok(None);
        }
        let configuration = [sequence, parameters].concat();
        if let Some(sequence) = picture.unit.sequence_parameters {
            self.sequence = sequence.to_vec();
        }
        if let Some(parameters) = picture.unit.picture_parameters {
            self.picture = parameters.to_vec();
        }
        Ok(Some(configuration))
    }
}

/// Split on AUDs, preserving leading non-VCL headers in the first unit.
pub fn split(stream: &[u8]) -> Result<Vec<AccessUnit<'_>>, AccessUnitError> {
    let mut result = Vec::new();
    let mut current = AccessUnit::default();
    let mut unit_start = 0;
    let mut found_delimiter = false;
    let mut leading_picture = false;
    for nal in nal_units(stream) {
        let kind = nal.kind;
        if kind == 9 {
            if leading_picture {
                return Err(AccessUnitError::LateDelimiter);
            }
            if found_delimiter {
                current.data = &stream[unit_start..nal.start];
                result.push(current);
                current = AccessUnit::default();
                unit_start = nal.start;
            }
            found_delimiter = true;
        } else if !found_delimiter && matches!(kind, 1..=5) {
            leading_picture = true;
        }
        current.observe(kind, nal.data);
    }
    if !found_delimiter {
        return Err(AccessUnitError::MissingDelimiter);
    }
    current.data = &stream[unit_start..];
    result.push(current);
    Ok(result)
}

#[derive(Debug)]
pub struct InspectedPicture<'a> {
    pub unit: AccessUnit<'a>,
    pub coding: PictureCodingScan,
    delimiter_count: usize,
    late_delimiter: bool,
}

impl InspectedPicture<'_> {
    /// An absent delimiter can be repaired, but a late or repeated one is ambiguous.
    pub fn validate_delimiters(&self) -> Result<(), AccessUnitError> {
        if self.late_delimiter {
            return Err(AccessUnitError::LateDelimiter);
        }
        if self.delimiter_count > 1 {
            return Err(AccessUnitError::MultipleDelimiters(self.delimiter_count));
        }
        Ok(())
    }

    /// Direct remuxing requires one access unit in presentation order.
    pub fn validate_for_remux(&self) -> Result<(), AccessUnitError> {
        self.validate_delimiters()?;
        if self.coding.b_picture_count != 0 {
            return Err(AccessUnitError::UnsupportedRemux);
        }
        Ok(())
    }

    /// Prefix to prepend without copying the original bytes into a Rust buffer.
    #[must_use]
    pub fn repair_prefix(&self) -> &'static [u8] {
        if self.delimiter_count == 0 {
            DELIMITER
        } else {
            &[]
        }
    }
}

/// Inspect a caller-delimited picture. Keep delimiter order checks separate
/// from inspection so callers can diagnose malformed framing via `split()`.
pub fn inspect(stream: &[u8]) -> Result<InspectedPicture<'_>, AccessUnitError> {
    let mut unit = AccessUnit {
        data: stream,
        ..Default::default()
    };
    let mut delimiter_count = 0;
    let mut has_vcl = false;
    let mut late_delimiter = false;
    let mut scanner = PictureCodingScanner::default();
    for nal in nal_units(stream) {
        scanner.observe(&nal)?;
        let kind = nal.kind;
        has_vcl |= matches!(kind, 1..=5);
        late_delimiter |= kind == 9 && delimiter_count == 0 && has_vcl;
        delimiter_count += usize::from(kind == 9);
        unit.observe(kind, nal.data);
    }
    if !has_vcl {
        return Err(AccessUnitError::MissingPicture);
    }
    let coding = scanner.result();
    if coding.picture_count != 1 {
        return Err(AccessUnitError::PictureCount(coding.picture_count));
    }
    Ok(InspectedPicture {
        unit,
        coding,
        delimiter_count,
        late_delimiter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_parameters_belong_only_to_first_picture() -> Result<(), AccessUnitError> {
        let first =
            b"\x00\x00\x01\x67sps\x00\x00\x01\x68pps\x00\x00\x01\x09\xf0\x00\x00\x01\x65\xb0";
        let second = b"\x00\x00\x00\x01\x09\xf0\x00\x00\x01\x41\xc0";
        let stream = [first.as_slice(), second.as_slice()].concat();
        let units = split(&stream)?;
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].data, first);
        assert!(units[0].is_keyframe);
        assert_eq!(units[0].sequence_parameters, Some(&first[..7]));
        assert_eq!(units[0].picture_parameters, Some(&first[7..14]));
        assert_eq!(units[1].data, second);
        assert!(units[1].sequence_parameters.is_none());
        assert!(units[1].picture_parameters.is_none());
        Ok(())
    }

    #[test]
    fn remux_rejects_extra_or_misplaced_delimiters() -> Result<(), AccessUnitError> {
        let picture = b"\x00\x00\x01\x41\xc0";
        let late = [picture.as_slice(), DELIMITER].concat();
        let duplicate = [DELIMITER, DELIMITER, picture].concat();
        assert!(matches!(
            inspect(&late)?.validate_for_remux(),
            Err(AccessUnitError::LateDelimiter)
        ));
        assert!(matches!(
            inspect(&duplicate)?.validate_for_remux(),
            Err(AccessUnitError::MultipleDelimiters(2))
        ));
        Ok(())
    }
}
