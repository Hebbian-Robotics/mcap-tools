//! Plain ROS 2 CDR: a 4-byte encapsulation header, then fields aligned to their
//! size counted from the byte after it.
use super::MessageError;

const LITTLE_ENDIAN_HEADER: [u8; 4] = [0, 1, 0, 0];
const TRAILING_PADDING_MASK: u8 = 0b11;
const TRUNCATED: MessageError = MessageError::Cdr("field extends past the end of the message");
const LENGTH_OUT_OF_RANGE: MessageError =
    MessageError::OutOfRange("field exceeds CDR length range");

pub(crate) struct CdrWriter {
    bytes: Vec<u8>,
    big_endian: bool,
}

impl CdrWriter {
    pub(crate) fn new() -> Self {
        Self {
            bytes: LITTLE_ENDIAN_HEADER.to_vec(),
            big_endian: false,
        }
    }

    pub(crate) fn matching(reader: &CdrReader<'_>) -> Self {
        Self {
            bytes: reader.header.to_vec(),
            big_endian: reader.big_endian,
        }
    }

    pub(crate) fn into_bytes(mut self) -> Vec<u8> {
        if self.bytes[3] & TRAILING_PADDING_MASK != 0 {
            let padding = self.align(4);
            self.bytes[3] = (self.bytes[3] & !TRAILING_PADDING_MASK) | padding;
        }
        self.bytes
    }

    fn align(&mut self, size: usize) -> u8 {
        let mut padding = 0;
        while !(self.bytes.len() - 4).is_multiple_of(size) {
            self.bytes.push(0);
            padding += 1;
        }
        padding
    }

    /// Append bytes already in this writer's byte order.
    pub(crate) fn write_raw(&mut self, alignment: usize, bytes: &[u8]) {
        self.align(alignment);
        self.bytes.extend_from_slice(bytes);
    }

    pub(crate) fn write_i32(&mut self, value: i32) {
        self.write_u32(value.cast_unsigned());
    }

    pub(crate) fn write_u32(&mut self, value: u32) {
        let bytes = if self.big_endian {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        };
        self.write_raw(4, &bytes);
    }

    pub(crate) fn write_length(&mut self, length: usize) -> Result<(), MessageError> {
        self.write_u32(u32::try_from(length).map_err(|_| LENGTH_OUT_OF_RANGE)?);
        Ok(())
    }

    pub(crate) fn write_string(&mut self, value: &str) -> Result<(), MessageError> {
        if value.contains('\0') {
            return Err(MessageError::OutOfRange(
                "CDR strings cannot contain embedded NUL characters",
            ));
        }
        self.write_length(value.len().saturating_add(1))?;
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        Ok(())
    }

    pub(crate) fn write_bytes(&mut self, values: &[u8]) -> Result<(), MessageError> {
        self.write_length(values.len())?;
        self.bytes.extend_from_slice(values);
        Ok(())
    }

    pub(crate) fn write_doubles(&mut self, values: &[f64]) -> Result<(), MessageError> {
        self.write_length(values.len())?;
        for value in values {
            let bytes = if self.big_endian {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            };
            self.write_raw(8, &bytes);
        }
        Ok(())
    }
}

pub(crate) struct CdrReader<'message> {
    header: [u8; 4],
    body: &'message [u8],
    position: usize,
    big_endian: bool,
}

impl<'message> CdrReader<'message> {
    pub(crate) fn new(message: &'message [u8]) -> Result<Self, MessageError> {
        let (header, body) = message
            .split_first_chunk::<4>()
            .ok_or(MessageError::Cdr("message is shorter than its header"))?;
        let big_endian = match (header[0], header[1]) {
            (0, 0) => true,
            (0, 1) => false,
            _ => return Err(MessageError::Cdr("unsupported encapsulation")),
        };
        Ok(Self {
            header: *header,
            body,
            position: 0,
            big_endian,
        })
    }

    pub(crate) fn after_ros_header(message: &'message [u8]) -> Result<Self, MessageError> {
        let mut reader = Self::new(message)?;
        reader.take(size_of::<i32>() + size_of::<u32>())?;
        reader.read_string()?;
        Ok(reader)
    }

    pub(crate) fn remaining(&self) -> usize {
        self.body.len().saturating_sub(self.position)
    }

    pub(crate) fn needs_byte_swap(&self) -> bool {
        self.big_endian != cfg!(target_endian = "big")
    }

    pub(crate) fn finish(self) -> Result<(), MessageError> {
        if self.remaining() != usize::from(self.header[3] & TRAILING_PADDING_MASK) {
            return Err(MessageError::Cdr(
                "unexpected bytes or missing padding after the message",
            ));
        }
        Ok(())
    }

    pub(crate) fn take(&mut self, length: usize) -> Result<&'message [u8], MessageError> {
        let end = self
            .position
            .checked_add(length)
            .filter(|end| *end <= self.body.len())
            .ok_or(TRUNCATED)?;
        let bytes = &self.body[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    pub(crate) fn take_aligned(
        &mut self,
        alignment: usize,
        length: usize,
    ) -> Result<&'message [u8], MessageError> {
        self.position = self
            .position
            .checked_next_multiple_of(alignment)
            .ok_or(TRUNCATED)?;
        self.take(length)
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, MessageError> {
        let bytes = self.take_aligned(4, 4)?.try_into().map_err(|_| TRUNCATED)?;
        Ok(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    pub(crate) fn read_i32(&mut self) -> Result<i32, MessageError> {
        Ok(self.read_u32()?.cast_signed())
    }

    /// A length prefix and the bytes it counts, as stored.
    pub(crate) fn read_bytes(&mut self) -> Result<&'message [u8], MessageError> {
        let length = usize::try_from(self.read_u32()?).map_err(|_| TRUNCATED)?;
        self.take(length)
    }

    pub(crate) fn read_string(&mut self) -> Result<&'message str, MessageError> {
        borrowed_string_text(self.read_bytes()?)
    }

    /// A float64 sequence in wire byte order. Empty sequences have no alignment padding.
    pub(crate) fn read_doubles(&mut self) -> Result<&'message [u8], MessageError> {
        let count = usize::try_from(self.read_u32()?).map_err(|_| TRUNCATED)?;
        if count == 0 {
            return Ok(&[]);
        }
        let length = count.checked_mul(size_of::<f64>()).ok_or(TRUNCATED)?;
        self.take_aligned(size_of::<f64>(), length)
    }
}

/// Append whole doubles in native byte order without changing any float bits.
pub(crate) fn append_native_doubles(values: &mut Vec<u8>, bytes: &[u8], swap_bytes: bool) {
    let start = values.len();
    values.extend_from_slice(bytes);
    if swap_bytes {
        for value in values[start..].as_chunks_mut::<{ size_of::<f64>() }>().0 {
            value.reverse();
        }
    }
}

/// The text of a stored CDR string. Serializers differ on whether an empty
/// string stores its terminator.
fn borrowed_string_text(stored: &[u8]) -> Result<&str, MessageError> {
    let text = match stored {
        [] => stored,
        [text @ .., 0] if !text.contains(&0) => text,
        _ => return Err(MessageError::Cdr("string has an invalid NUL terminator")),
    };
    str::from_utf8(text).map_err(|_| MessageError::Cdr("string is not UTF-8"))
}
