//! Fixed-width numeric columns from standard ROS 2 Imu and Odometry messages.
use super::{
    MessageError,
    cdr::{CdrReader, append_native_doubles},
    ros2msg::{Arity, Field, FieldKind, MessageDefinitions},
};
use std::ops::Range;

const COMMON: &str = "
===
MSG: std_msgs/Header
builtin_interfaces/Time stamp
string frame_id
===
MSG: geometry_msgs/Quaternion
float64 x
float64 y
float64 z
float64 w
===
MSG: geometry_msgs/Vector3
float64 x
float64 y
float64 z";

const IMU: &str = "std_msgs/Header header
geometry_msgs/Quaternion orientation
float64[9] orientation_covariance
geometry_msgs/Vector3 angular_velocity
float64[9] angular_velocity_covariance
geometry_msgs/Vector3 linear_acceleration
float64[9] linear_acceleration_covariance";

const ODOMETRY: &str = "std_msgs/Header header
string child_frame_id
geometry_msgs/PoseWithCovariance pose
geometry_msgs/TwistWithCovariance twist
===
MSG: geometry_msgs/PoseWithCovariance
Pose pose
float64[36] covariance
===
MSG: geometry_msgs/Pose
Point position
Quaternion orientation
===
MSG: geometry_msgs/Point
float64 x
float64 y
float64 z
===
MSG: geometry_msgs/TwistWithCovariance
Twist twist
float64[36] covariance
===
MSG: geometry_msgs/Twist
Vector3 linear
Vector3 angular";

/// Native-endian float64 values, with `width` consecutive values per message.
pub struct TelemetryColumn {
    pub path: String,
    pub width: usize,
    pub values: Vec<u8>,
}

// Derive names and widths in wire order from the verified schema. After
// the frame IDs all leaves are doubles or fixed arrays of doubles.
fn collect_columns(
    layout: &MessageDefinitions,
    fields: &[Field],
    prefix: &str,
    columns: &mut Vec<TelemetryColumn>,
) {
    for field in fields {
        let path = format!("{prefix}{}", field.name);
        if let FieldKind::Message(nested) = &field.kind {
            collect_columns(layout, layout.fields(nested), &format!("{path}."), columns);
        } else {
            columns.push(TelemetryColumn {
                path,
                width: match field.arity {
                    Arity::Fixed(width) => width,
                    _ => 1,
                },
                values: Vec::new(),
            });
        }
    }
}

/// Numeric body of consecutive CDR messages, excluding the header and frame IDs.
pub struct TelemetryBatch {
    has_child_frame: bool,
    row_bytes: usize,
    columns: Vec<(Range<usize>, TelemetryColumn)>,
}

impl TelemetryBatch {
    /// Returns None for unknown or nonstandard `ros2msg` schemas.
    #[must_use]
    pub fn for_schema(name: &str, data: &[u8]) -> Option<Self> {
        Self::for_fields(name, data, |_| true)
    }

    /// Select numeric paths in wire order. Every CDR field is still validated.
    pub fn for_fields(name: &str, data: &[u8], include: impl Fn(&str) -> bool) -> Option<Self> {
        let (standard, has_child_frame) = match name {
            "sensor_msgs/msg/Imu" | "sensor_msgs/Imu" => (IMU, false),
            "nav_msgs/msg/Odometry" | "nav_msgs/Odometry" => (ODOMETRY, true),
            _ => return None,
        };
        let layout = MessageDefinitions::parse(name, str::from_utf8(data).ok()?).ok()?;
        if layout != MessageDefinitions::parse(name, &format!("{standard}{COMMON}")).ok()? {
            return None;
        }
        let body = &layout.root_fields()[1 + usize::from(has_child_frame)..];
        let mut columns = Vec::new();
        collect_columns(&layout, body, "", &mut columns);
        let mut row_bytes = 0;
        let columns = columns
            .into_iter()
            .filter_map(|column| {
                let start = row_bytes;
                row_bytes += column.width * size_of::<f64>();
                include(&column.path).then_some((start..row_bytes, column))
            })
            .collect();
        Some(Self {
            has_child_frame,
            row_bytes,
            columns,
        })
    }

    /// Reserve space in the selected columns for a known number of additional rows.
    pub fn reserve_rows(&mut self, additional: usize) -> Result<(), MessageError> {
        for (range, column) in &mut self.columns {
            column
                .values
                .try_reserve(additional.saturating_mul(range.len()))
                .map_err(|_| MessageError::OutOfRange("cannot allocate telemetry column"))?;
        }
        Ok(())
    }

    /// Validate one complete CDR message before appending it to all columns.
    pub fn push(&mut self, payload: &[u8]) -> Result<(), MessageError> {
        self.push_with_child_frame_id(payload).map(drop)
    }

    /// Whether this schema includes an Odometry child frame.
    #[must_use]
    pub fn has_child_frame_id(&self) -> bool {
        self.has_child_frame
    }

    /// Append one validated numeric row and borrow its child frame ID when present.
    pub fn push_with_child_frame_id<'row>(
        &mut self,
        payload: &'row [u8],
    ) -> Result<Option<&'row str>, MessageError> {
        let mut reader = CdrReader::new(payload)?;
        reader.take(8)?; // Header.stamp
        reader.read_string()?; // Header.frame_id
        let child_frame_id = self
            .has_child_frame
            .then(|| reader.read_string())
            .transpose()?;
        let swap_bytes = reader.needs_byte_swap();
        let row = reader.take_aligned(size_of::<f64>(), self.row_bytes)?;
        reader.finish()?;

        self.reserve_rows(1)?;
        for (range, column) in &mut self.columns {
            append_native_doubles(&mut column.values, &row[range.clone()], swap_bytes);
        }
        Ok(child_frame_id)
    }

    /// Consume the batch, returning its columns in wire order.
    #[must_use]
    pub fn into_columns(self) -> Vec<TelemetryColumn> {
        self.columns.into_iter().map(|(_, column)| column).collect()
    }
}
