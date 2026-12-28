//! Fixed-width numeric columns from standard ROS 2 Imu and Odometry messages.
use super::{
    MessageError,
    cdr::{CdrReader, append_native_doubles},
    ros2msg::{Arity, Field, FieldKind, MessageDefinitions},
};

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
    columns: Vec<TelemetryColumn>,
}

impl TelemetryBatch {
    /// Returns None for unknown or nonstandard `ros2msg` schemas.
    #[must_use]
    pub fn for_schema(name: &str, data: &[u8]) -> Option<Self> {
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
        let row_bytes = columns
            .iter()
            .map(|column| column.width * size_of::<f64>())
            .sum();
        Some(Self {
            has_child_frame,
            row_bytes,
            columns,
        })
    }

    /// Validate one complete CDR message before appending it to all columns.
    pub fn push(&mut self, payload: &[u8]) -> Result<(), MessageError> {
        let mut reader = CdrReader::new(payload)?;
        reader.take(8)?; // Header.stamp
        reader.read_string()?; // Header.frame_id
        if self.has_child_frame {
            reader.read_string()?;
        }
        let swap_bytes = reader.needs_byte_swap();
        let mut row = reader.take_aligned(size_of::<f64>(), self.row_bytes)?;
        reader.finish()?;

        for column in &mut self.columns {
            column
                .values
                .try_reserve(column.width * size_of::<f64>())
                .map_err(|_| MessageError::OutOfRange("cannot allocate telemetry column"))?;
        }
        for column in &mut self.columns {
            let (bytes, rest) = row.split_at(column.width * size_of::<f64>());
            row = rest;
            append_native_doubles(&mut column.values, bytes, swap_bytes);
        }
        Ok(())
    }

    /// Consume the batch, returning its columns in wire order.
    #[must_use]
    pub fn into_columns(self) -> Vec<TelemetryColumn> {
        self.columns
    }
}
