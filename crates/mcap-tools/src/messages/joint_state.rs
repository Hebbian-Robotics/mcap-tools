//! `sensor_msgs/msg/JointState` as ROS 2 CDR, so Foxglove's 3D and plot panels and
//! Rerun read an arm's joints from the recording without any setup.

use super::{
    MessageError,
    cdr::{CdrReader, CdrWriter},
    ros2msg::MessageDefinitions,
};

/// The standard `ros2msg` definition, including the nested header and timestamp.
pub const SCHEMA: &[u8] = SCHEMA_TEXT.as_bytes();
const SCHEMA_TEXT: &str = "std_msgs/Header header
string[] name
float64[] position
float64[] velocity
float64[] effort
================================================================================
MSG: std_msgs/Header
builtin_interfaces/Time stamp
string frame_id
================================================================================
MSG: builtin_interfaces/Time
int32 sec
uint32 nanosec
";

/// Whether a `ros2msg` schema has the standard `JointState` layout.
/// The caller also checks that the channel uses CDR.
#[must_use]
pub fn supports_schema(name: &str, data: &[u8]) -> bool {
    if !matches!(
        name,
        "sensor_msgs/msg/JointState" | "sensor_msgs/JointState"
    ) {
        return false;
    }
    let Ok(text) = str::from_utf8(data) else {
        return false;
    };
    let Ok(layout) = MessageDefinitions::parse(name, text) else {
        return false;
    };
    MessageDefinitions::parse(name, SCHEMA_TEXT).is_ok_and(|standard| layout == standard)
}

/// A ragged list of doubles, stored as two native-endian byte buffers.
pub struct JointStateColumn {
    offsets: Vec<u8>,
    values: Vec<u8>,
}

impl Default for JointStateColumn {
    fn default() -> Self {
        Self {
            offsets: 0_i32.to_ne_bytes().to_vec(),
            values: Vec::new(),
        }
    }
}

impl JointStateColumn {
    /// Signed 32-bit offsets in elements, starting at zero and ending at the value count.
    #[must_use]
    pub fn offsets(&self) -> &[u8] {
        &self.offsets
    }

    /// Contiguous IEEE 754 double values, including their original NaN payloads.
    #[must_use]
    pub fn values(&self) -> &[u8] {
        &self.values
    }

    fn reserve_row(&mut self, bytes: &[u8]) -> Result<i32, MessageError> {
        let end = self
            .values
            .len()
            .checked_add(bytes.len())
            .and_then(|length| i32::try_from(length / size_of::<f64>()).ok())
            .ok_or(MessageError::OutOfRange(
                "JointState column exceeds the i32 offset range",
            ))?;
        let allocation_error = |_| MessageError::OutOfRange("cannot allocate JointState column");
        self.values
            .try_reserve(bytes.len())
            .map_err(allocation_error)?;
        self.offsets
            .try_reserve(size_of::<i32>())
            .map_err(allocation_error)?;
        Ok(end)
    }

    fn append_row(&mut self, bytes: &[u8], end: i32, swap_bytes: bool) {
        let start = self.values.len();
        self.values.extend_from_slice(bytes);
        if swap_bytes {
            for value in self.values[start..]
                .as_chunks_mut::<{ size_of::<f64>() }>()
                .0
            {
                value.reverse();
            }
        }
        self.offsets.extend_from_slice(&end.to_ne_bytes());
    }
}

/// The three numeric arrays of successive `JointState` messages in input order.
/// Each array retains its own length, including empty rows.
#[derive(Default)]
pub struct JointStateBatch {
    position: JointStateColumn,
    velocity: JointStateColumn,
    effort: JointStateColumn,
}

impl JointStateBatch {
    #[must_use]
    pub fn position(&self) -> &JointStateColumn {
        &self.position
    }

    #[must_use]
    pub fn velocity(&self) -> &JointStateColumn {
        &self.velocity
    }

    #[must_use]
    pub fn effort(&self) -> &JointStateColumn {
        &self.effort
    }

    /// Append one standard CDR message. On error all three columns are unchanged.
    pub fn push(&mut self, payload: &[u8]) -> Result<(), MessageError> {
        let mut reader = CdrReader::new(payload)?;
        let swap_bytes = reader.needs_byte_swap();
        reader.take(8)?; // Header.stamp (int32 sec, uint32 nanosec)
        reader.read_string()?; // Header.frame_id
        let name_count = reader.read_u32()?;
        for _ in 0..name_count {
            reader.read_string()?;
        }
        let position = reader.read_doubles()?;
        let velocity = reader.read_doubles()?;
        let effort = reader.read_doubles()?;
        reader.finish()?;

        // Only reserve space after the entire payload has been bounds-checked.
        let position_end = self.position.reserve_row(position)?;
        let velocity_end = self.velocity.reserve_row(velocity)?;
        let effort_end = self.effort.reserve_row(effort)?;
        self.position.append_row(position, position_end, swap_bytes);
        self.velocity.append_row(velocity, velocity_end, swap_bytes);
        self.effort.append_row(effort, effort_end, swap_bytes);
        Ok(())
    }
}

/// One `JointState` stamped `timestamp_nanoseconds` after the Unix epoch, with
/// positions in radians. Velocities (radians per second) and efforts are each
/// either empty or one per joint.
pub fn encode(
    timestamp_nanoseconds: u64,
    frame_id: &str,
    names: &[String],
    positions: &[f64],
    velocities: &[f64],
    efforts: &[f64],
) -> std::io::Result<Vec<u8>> {
    let invalid_input = |message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message);
    let seconds = i32::try_from(timestamp_nanoseconds / 1_000_000_000)
        .map_err(|_| invalid_input("JointState timestamp exceeds ROS 2 signed seconds range"))?;
    if names.len() != positions.len() {
        return Err(invalid_input(
            "JointState names and positions must have equal lengths",
        ));
    }
    if [velocities, efforts]
        .iter()
        .any(|values| !values.is_empty() && values.len() != names.len())
    {
        return Err(invalid_input(
            "JointState velocities and efforts must be empty or have one value per joint",
        ));
    }
    let cdr_error = |error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error);
    let nanoseconds = u32::try_from(timestamp_nanoseconds % 1_000_000_000)
        .map_err(|_| invalid_input("JointState timestamp exceeds ROS 2 nanoseconds range"))?;
    let mut cdr = CdrWriter::new();
    cdr.write_i32(seconds);
    cdr.write_u32(nanoseconds);
    cdr.write_string(frame_id).map_err(cdr_error)?;
    cdr.write_length(names.len()).map_err(cdr_error)?;
    for name in names {
        cdr.write_string(name).map_err(cdr_error)?;
    }
    cdr.write_doubles(positions).map_err(cdr_error)?;
    cdr.write_doubles(velocities).map_err(cdr_error)?;
    cdr.write_doubles(efforts).map_err(cdr_error)?;
    Ok(cdr.into_bytes())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "Test assertions fail immediately on unexpected outcomes"
)]
mod tests {
    use super::{JointStateBatch, SCHEMA_TEXT, encode, supports_schema};

    fn one_joint_little_endian() -> Vec<u8> {
        let mut expected = vec![0, 1, 0, 0]; // little-endian CDR
        expected.extend_from_slice(&3_i32.to_le_bytes()); // stamp.sec
        expected.extend_from_slice(&7_u32.to_le_bytes()); // stamp.nanosec
        expected.extend_from_slice(&[2, 0, 0, 0, b'x', 0, 0, 0]); // frame_id, padded to 4
        expected.extend_from_slice(&[1, 0, 0, 0]); // one name
        expected.extend_from_slice(b"\x06\0\0\0elbow\0\0\0"); // name, padded to 4
        expected.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]); // one position, padded to 8
        expected.extend_from_slice(&1.0_f64.to_le_bytes());
        expected.extend_from_slice(&[0, 0, 0, 0]); // no velocity
        expected.extend_from_slice(&[1, 0, 0, 0]); // one effort, already 8-aligned after it
        expected.extend_from_slice(&2.0_f64.to_le_bytes());
        expected
    }

    #[test]
    fn layout_follows_cdr_alignment() {
        let names = ["elbow".to_owned()];
        let bytes = encode(3_000_000_007, "x", &names, &[1.0], &[], &[2.0]).unwrap();
        assert_eq!(bytes, one_joint_little_endian());
    }

    #[test]
    fn schema_selection_checks_nested_fields_and_numeric_types() {
        let name = "sensor_msgs/msg/JointState";
        let recorder_schema = b"# Robot joint measurements
Header header
string[] name
float64[] position # radians
float64[] velocity
float64[] effort
========
MSG: std_msgs/msg/Header
builtin_interfaces/msg/Time stamp
string frame_id
";
        assert!(supports_schema(name, recorder_schema));
        assert!(supports_schema("sensor_msgs/JointState", recorder_schema));
        assert!(!supports_schema("custom_msgs/JointState", recorder_schema));
        for (original, replacement) in [
            ("float64[] position", "int64[] position"),
            ("float64[] velocity", "float64[2] velocity"),
            ("float64[] effort", "float64[] effort\nuint32 sequence"),
            ("string frame_id", "uint32 frame_id"),
            ("int32 sec", "uint32 sec"),
        ] {
            let schema = SCHEMA_TEXT.replace(original, replacement);
            assert!(!supports_schema(name, schema.as_bytes()), "{schema}");
        }
    }

    #[test]
    fn mixed_byte_orders_and_empty_lists_preserve_offsets_and_float_bits() {
        let mut batch = JointStateBatch::default();
        batch.push(&one_joint_little_endian()).unwrap();

        let nan_bits = 0x7ff8_0000_0000_0123_u64;
        let mut payload = vec![0; 12]; // big-endian header and zero stamp
        payload.extend_from_slice(b"\0\0\0\x01\0\0\0\0"); // empty frame
        payload.extend_from_slice(b"\0\0\0\x02\0\0\0\x02a\0\0\0\0\0\0\x03bc\0\0");
        payload.extend_from_slice(&2_u32.to_be_bytes());
        payload.extend_from_slice(&nan_bits.to_be_bytes());
        payload.extend_from_slice(&(-0.0_f64).to_be_bytes());
        payload.extend_from_slice(b"\0\0\0\x02\0\0\0\0"); // two velocities and padding
        payload.extend_from_slice(&3.5_f64.to_be_bytes());
        payload.extend_from_slice(&(-8.0_f64).to_be_bytes());
        payload.extend_from_slice(&0_u32.to_be_bytes()); // empty effort
        batch.push(&payload).unwrap();

        assert_eq!(
            batch.position().offsets(),
            [0, 1, 3].map(i32::to_ne_bytes).as_flattened()
        );
        assert_eq!(
            batch.velocity().offsets(),
            [0, 0, 2].map(i32::to_ne_bytes).as_flattened()
        );
        assert_eq!(
            batch.effort().offsets(),
            [0, 1, 1].map(i32::to_ne_bytes).as_flattened()
        );
        assert_eq!(
            batch.position().values(),
            [1.0_f64.to_bits(), nan_bits, (-0.0_f64).to_bits()]
                .map(u64::to_ne_bytes)
                .as_flattened()
        );
        assert_eq!(
            batch.velocity().values(),
            [3.5, -8.0].map(f64::to_ne_bytes).as_flattened()
        );
        assert_eq!(batch.effort().values(), 2.0_f64.to_ne_bytes());
    }

    #[test]
    fn malformed_rows_leave_every_column_intact() {
        let mut batch = JointStateBatch::default();
        let payload = one_joint_little_endian();
        batch.push(&payload).unwrap();
        for length in 0..payload.len() {
            assert!(batch.push(&payload[..length]).is_err(), "length {length}");
        }
        for index in [1, 17, 28] {
            // encapsulation, frame terminator, joint name UTF-8
            let mut malformed = payload.clone();
            malformed[index] = 0xff;
            assert!(batch.push(&malformed).is_err(), "byte {index}");
        }
        for index in [20, 36] {
            // impossible name and position counts
            let mut malformed = payload.clone();
            malformed[index..index + 4].fill(0xff);
            assert!(batch.push(&malformed).is_err(), "count at {index}");
        }
        let mut padded = payload;
        padded.extend_from_slice(&[0; 3]);
        assert!(batch.push(&padded).is_err());
        padded[3] = 3;
        batch.push(&padded).unwrap();
        assert_eq!(
            batch.position().values(),
            [1.0; 2].map(f64::to_ne_bytes).as_flattened()
        );
        assert_eq!(batch.velocity().offsets(), [0; 12]);
        assert_eq!(
            batch.effort().values(),
            [2.0; 2].map(f64::to_ne_bytes).as_flattened()
        );
    }
}
